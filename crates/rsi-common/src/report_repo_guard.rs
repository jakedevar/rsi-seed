//! #6168: an agent shell never publishes to the external report repository
//! ([`crate::external_report::default_repo`]) except through `rsi report-issue`.
//! #7098: the same guard covers the public code-export repository
//! ([`crate::external_report::code_repo`]); no agent publishes there directly.
//! #9527: redirecting transfer aliases derived from the owner and repository
//! names of `default_repo()` (`O1/R1`) and `code_repo()` (`O2/R2`) — plus any
//! extra aliases configured via `SEED_REPORT_REPO_ALIASES` and
//! `SEED_CODE_REPO_ALIASES` — are matched case-insensitively.
//!
//! Scope of the two slug sets (#7098 review, #9527): the private report
//! repository is RSI's own development origin, so `git push` targets and
//! push-remote checks consult only the public code-export set (`{O2/R2, O1/R2}`
//! plus `SEED_CODE_REPO_ALIASES`, never `{O1/R1, O2/R1}`). A hub sandbox's
//! `git push origin HEAD:refs/heads/<branch>` (the worker contract) and a bare
//! `git push` stay allowed. Explicit writes (`gh ... --repo`, `GH_REPO`, a
//! `gh api` or HTTP client URL, `gh alias`) and implicit `gh` writes whose
//! checkout remotes name a protected repository are refused for the full report
//! slug set (`{O1/R1, O2/R1, O2/R2, O1/R2}` plus configured report/code
//! aliases).
//!
//! `rsi report-issue` renders the fixed template and redacts secrets, personal
//! data, every registered project identifier and ticket keys before `gh` sees
//! the text. A direct `gh issue create --repo <report repo>` skipped all of
//! that, and agents on another install filed unredacted Issues that way. The
//! Claude/Codex `PreToolUse` hook and the Harness `shell` and `exec_command`
//! tools refuse such a command before it runs, in the style of the stash and
//! force-push refusals ([`crate::custody_scan`]).
//!
//! What is refused, when it targets the report repository:
//!
//! - every `gh issue`, `gh pr`, `gh release`, `gh label` and `gh repo`
//!   subcommand except the read-only ones (`list`, `view`, `status`, ...), and
//!   any `gh` command this guard does not know (an alias or an extension);
//! - `gh api` with a write method (`-X POST|PATCH|PUT|DELETE`, or a field or
//!   `--input`, which make gh POST);
//! - `curl`, `wget` and HTTPie posts to a URL naming the repository;
//! - `gh alias set|import` whose expansion names the repository;
//! - #6180: `git push` to a URL naming the repository, to a remote whose `url`
//!   or `pushurl` names it, or (with no repository operand) from a directory
//!   with any such remote. A push to a computed remote or from a computed
//!   directory refuses only when the scanned text names the repository. A
//!   push to a remote the scanned text points at it (`git remote add|set-url`,
//!   `git config remote.NAME.url|pushurl`), and any bare push after such a
//!   command, refuses on the host and in a container.
//!
//! #6180: a shell script file the command runs directly (`bash FILE`,
//! `source FILE`, or a program named by a path whose `#!` line names a shell)
//! is read, up to 256 KiB (a larger one refuses), and scanned like the command.
//! The scripts a script file runs in turn are not followed. Inside a Harness
//! task container ([`report_repo_refusal_in_container`]) only explicit targets
//! in the text are checked: the host's remotes and files are not the
//! container's.
//!
//! The target is the explicit `--repo`/`-R`, a `GH_REPO` assignment or
//! environment value, or a URL or `OWNER/REPO` word naming the repository.
//! With none of those, gh uses the current directory's repository: the guard
//! reads the remotes of the starting directory and of each literal `cd`
//! target, and refuses when one names the report repository. It fails closed
//! where the target cannot be known: an unreadable remote list, a `cd` to a
//! computed directory, a `gh api repositories/<id>` write and any `gh api
//! graphql` mutation (a GraphQL mutation names its repository by opaque id).
//!
//! Like the other shell guards it is a guard rail for cooperative agents, not a
//! security boundary: it reads command text with the shared lexer
//! ([`crate::kill_guard`]) and does not follow functions, variables or aliases
//! defined earlier, scripts on `PATH`, `make`/`just` recipes or scripts a
//! script runs.
//!
//! #1151: a level it reads (inline or a script file) that the lexer cannot read refuses [`UNREADABLE_REFUSAL`] last.

use crate::external_report::{code_repo, default_repo};
use crate::kill_guard::{Scoped, UNREADABLE_REFUSAL, command_word, is_unreadable, scoped_commands};
use std::path::{Path, PathBuf};

/// Nested `bash -c '... eval "..."'` levels followed.
const MAX_DEPTH: usize = 4;
const SHELLS: &[&str] = &["sh", "bash", "dash", "zsh", "ksh", "fish"];

/// `gh` command groups whose writes publish text to a repository, with the
/// subcommands that only read.
const GUARDED_GROUPS: &[(&str, &[&str])] = &[
    ("issue", &["list", "view", "status"]),
    ("pr", &["list", "view", "status", "diff", "checks"]),
    (
        "release",
        &["list", "view", "download", "verify", "verify-asset"],
    ),
    ("label", &["list"]),
    ("repo", &["view", "list", "clone"]),
    ("discussion", &["list", "view"]),
];

/// `gh` commands that publish nothing to a repository's Issues, pull requests
/// or releases. Any other top-level command (an alias, an extension) is
/// treated as a write.
const SAFE_COMMANDS: &[&str] = &[
    "auth",
    "browse",
    "cache",
    "codespace",
    "completion",
    "config",
    "extension",
    "gist",
    "gpg-key",
    "help",
    "org",
    "project",
    "run",
    "search",
    "secret",
    "ssh-key",
    "status",
    "variable",
    "version",
    "workflow",
    "ruleset",
    "attestation",
];

/// #9527: optional comma- or whitespace-separated extra redirecting `OWNER/REPO`
/// aliases (or GitHub HTTPS/SSH URLs) for the report repository.
pub const ENV_REPORT_REPO_ALIASES: &str = "SEED_REPORT_REPO_ALIASES";

/// #9527: optional comma- or whitespace-separated extra redirecting `OWNER/REPO`
/// aliases (or GitHub HTTPS/SSH URLs) for the public code-export repository.
pub const ENV_CODE_REPO_ALIASES: &str = "SEED_CODE_REPO_ALIASES";

// #9614: public `*-rsi-seed` repos guarded against unredacted `gh`/API writes while keeping `git push` allowed.
const PUBLIC_SEED_REPOS: &[&str] = &[
    "rsi-seed",
    "protocol-rsi-seed",
    "terminal-rsi-seed",
    "ipad-rsi-seed",
    "desktop-rsi-seed",
];

// #9527: lowercased, deduplicated slug sets active for one guard evaluation.
struct GuardedSlugs {
    report: Vec<String>,
    code: Vec<String>,
}

fn push_unique(slugs: &mut Vec<String>, slug: String) {
    if !slugs.contains(&slug) {
        slugs.push(slug);
    }
}

// #9527: split `default_repo()` (`O1/R1`) and `code_repo()` (`O2/R2`) into
// lowercased `(owner, repo)` pairs without adding new personal identifiers.
fn builtin_slug_parts() -> (Option<(String, String)>, Option<(String, String)>) {
    let split = |repo: &str| {
        let lower = repo.to_ascii_lowercase();
        let (owner, name) = lower.split_once('/')?;
        (!owner.is_empty() && !name.is_empty()).then(|| (owner.to_owned(), name.to_owned()))
    };
    (split(default_repo()), split(code_repo()))
}

// #9527: development-origin slugs (`O1/R1`, `O2/R1`) that stay pushable per #7098.
fn dev_origin_slugs() -> Vec<String> {
    let mut slugs = Vec::new();
    push_unique(&mut slugs, default_repo().to_ascii_lowercase());
    if let (Some((_, r1)), Some((o2, _))) = builtin_slug_parts() {
        push_unique(&mut slugs, format!("{o2}/{r1}"));
    }
    slugs
}

// #9527: built-in report/explicit slugs include all four `owner x repo` transfer
// combinations `{O1/R1, O2/R1, O2/R2, O1/R2}`, lowercased and deduplicated.
// #9614: also include `{o2}/{repo}` and `{o1}/{repo}` for `PUBLIC_SEED_REPOS` in the report set only (never `builtin_code_slugs()`).
fn builtin_report_slugs() -> Vec<String> {
    let mut slugs = Vec::new();
    push_unique(&mut slugs, default_repo().to_ascii_lowercase());
    let (default_parts, code_parts) = builtin_slug_parts();
    match (&default_parts, &code_parts) {
        (Some((o1, r1)), Some((o2, r2))) => {
            push_unique(&mut slugs, format!("{o2}/{r1}"));
            push_unique(&mut slugs, format!("{o2}/{r2}"));
            push_unique(&mut slugs, format!("{o1}/{r2}"));
        }
        _ => {
            push_unique(&mut slugs, code_repo().to_ascii_lowercase());
        }
    }
    // #9614: derive owner strings dynamically from `builtin_slug_parts()` with zero hardcoded usernames.
    for owner in [
        code_parts.as_ref().map(|(o2, _)| o2.as_str()),
        default_parts.as_ref().map(|(o1, _)| o1.as_str()),
    ]
    .into_iter()
    .flatten()
    {
        for repo in PUBLIC_SEED_REPOS {
            push_unique(&mut slugs, format!("{owner}/{repo}"));
        }
    }
    slugs
}

// #9527: built-in code-export push slugs include `{O2/R2, O1/R2}` only, never `{O1/R1, O2/R1}`.
fn builtin_code_slugs() -> Vec<String> {
    let dev_origins = dev_origin_slugs();
    let mut slugs = Vec::new();
    let code = code_repo().to_ascii_lowercase();
    if !dev_origins.contains(&code) {
        push_unique(&mut slugs, code);
    }
    if let (Some((o1, _)), Some((_, r2))) = builtin_slug_parts() {
        let transferred = format!("{o1}/{r2}");
        if !dev_origins.contains(&transferred) {
            push_unique(&mut slugs, transferred);
        }
    }
    slugs
}

// #9527: normalize an `OWNER/REPO` slug or GitHub HTTPS/SSH URL into lowercase `owner/repo`.
fn normalize_alias_slug(raw: &str) -> Option<String> {
    let lower = raw.trim().to_ascii_lowercase();
    let stripped = lower
        .strip_prefix("https://github.com/")
        .or_else(|| lower.strip_prefix("http://github.com/"))
        .or_else(|| lower.strip_prefix("ssh://git@github.com/"))
        .or_else(|| lower.strip_prefix("git@github.com:"))
        .or_else(|| lower.strip_prefix("github.com/"))
        .unwrap_or(lower.as_str());
    let stripped = stripped.trim_end_matches('/');
    let stripped = stripped.strip_suffix(".git").unwrap_or(stripped);
    let stripped = stripped.trim_end_matches('/');
    let (owner, repo) = stripped.split_once('/')?;
    if owner.is_empty() || repo.is_empty() || repo.contains('/') {
        return None;
    }
    let is_slug_char = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.');
    let valid_part = |part: &str| {
        !matches!(part, "." | "..")
            && part.chars().all(is_slug_char)
            && part.chars().any(|c| c.is_ascii_alphanumeric())
    };
    if !valid_part(owner) || !valid_part(repo) {
        return None;
    }
    Some(format!("{owner}/{repo}"))
}

// #9527: split comma- or whitespace-separated alias lists into deduplicated slugs.
fn parse_alias_list(raw: &str) -> Vec<String> {
    let mut slugs = Vec::new();
    for entry in raw.split(|c: char| c == ',' || c.is_whitespace()) {
        if let Some(slug) = normalize_alias_slug(entry) {
            push_unique(&mut slugs, slug);
        }
    }
    slugs
}

// #9527: read configured aliases only via `crate::identity::env_var` (`SEED_*`).
fn env_aliases(name: &str) -> Vec<String> {
    crate::identity::env_var(name)
        .map(|value| parse_alias_list(&value))
        .unwrap_or_default()
}

impl GuardedSlugs {
    // #9527: build active protected slug sets from built-in transfer aliases plus explicit slices.
    fn with_aliases(extra_report_aliases: &[&str], extra_code_aliases: &[&str]) -> Self {
        let dev_origins = dev_origin_slugs();
        let mut report = builtin_report_slugs();
        let mut code = builtin_code_slugs();
        for raw in extra_report_aliases {
            for slug in parse_alias_list(raw) {
                push_unique(&mut report, slug);
            }
        }
        for raw in extra_code_aliases {
            for slug in parse_alias_list(raw) {
                push_unique(&mut report, slug.clone());
                if !dev_origins.contains(&slug) {
                    push_unique(&mut code, slug);
                }
            }
        }
        Self { report, code }
    }

    fn from_env() -> Self {
        let extra_report = env_aliases(ENV_REPORT_REPO_ALIASES);
        let extra_code = env_aliases(ENV_CODE_REPO_ALIASES);
        let report_refs: Vec<&str> = extra_report.iter().map(String::as_str).collect();
        let code_refs: Vec<&str> = extra_code.iter().map(String::as_str).collect();
        Self::with_aliases(&report_refs, &code_refs)
    }

    fn names_report(&self, text: &str) -> bool {
        let lower = text.to_ascii_lowercase();
        self.report.iter().any(|slug| names_slug(&lower, slug))
    }

    fn names_code(&self, text: &str) -> bool {
        let lower = text.to_ascii_lowercase();
        self.code.iter().any(|slug| names_slug(&lower, slug))
    }
}

fn refusal(detail: &str) -> String {
    format!(
        "rsi refused this command (#6168): agents never publish to the external report \
repository `{repo}` (or the public code export `{code}`) directly: {detail}. File a harness defect with `rsi report-issue --title \
TEXT --failure TEXT [--steps TEXT] [--evidence-file PATH]` (`--dry-run` prints the redacted \
report first); it redacts secrets, personal data, registered project identifiers and ticket \
keys before anything leaves this machine. Nothing was run.",
        repo = default_repo(),
        code = code_repo()
    )
}

/// Whether `text` names the report repository, the public code-export
/// repository (#7098), a built-in owner/repo transfer alias, or a configured
/// `SEED_REPORT_REPO_ALIASES` / `SEED_CODE_REPO_ALIASES` entry (#9527): an
/// `OWNER/REPO` slug (in a URL, an SSH remote or bare), case-insensitively,
/// not as part of a longer owner or repository name. `<repo>.wiki` and
/// `<repo>.git` count.
#[must_use]
pub fn names_report_repo(text: &str) -> bool {
    GuardedSlugs::from_env().names_report(text)
}

/// Whether `text` names the public code-export repository (#7098), its
/// built-in owner-transfer alias, or a configured `SEED_CODE_REPO_ALIASES`
/// entry (#9527): the slugs whose `git push` targets and push remotes are
/// guarded. The report repository and its owner-transfer alias stay pushable
/// development origins.
#[must_use]
pub fn names_code_repo(text: &str) -> bool {
    GuardedSlugs::from_env().names_code(text)
}

fn names_slug(lower: &str, slug: &str) -> bool {
    let word = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.');
    let mut from = 0;
    while let Some(found) = lower[from..].find(slug) {
        let start = from + found;
        let end = start + slug.len();
        let before = lower[..start].chars().next_back();
        let after = lower[end..].chars().next();
        if !before.is_some_and(word) && !after.is_some_and(|c| c != '.' && word(c)) {
            return true;
        }
        from = start + 1;
        while !lower.is_char_boundary(from) {
            from += 1;
        }
    }
    false
}

/// Where a command will run, as far as the text says.
#[derive(Clone)]
enum Dir {
    Known(PathBuf),
    /// A `cd` to a computed directory (or `pushd`/`popd`, `env -C`).
    Unknown,
}

/// The remote a `git push` sends to, as far as the text says (#6180).
enum PushRemote {
    /// No repository operand: the branch's push remote, `remote.pushDefault`
    /// or `origin`. Any remote of the directory naming the report repository
    /// refuses.
    Default,
    /// A remote name, read from the directory's `url` and `pushurl`.
    Named(String),
    /// A computed operand (`"$REMOTE"`).
    Computed,
}

/// One `git push` whose target is resolved after the scan (#6180).
struct Push {
    /// The directories it may run in (every directory the text entered, like
    /// an implicit gh write).
    dirs: Vec<Dir>,
    remote: PushRemote,
}

struct Scan {
    // #9527: active report/code slug sets for this scan (built-in + extra aliases).
    slugs: GuardedSlugs,
    refusal: Option<String>,
    /// `GH_REPO` set by an earlier `export GH_REPO=...` (or the environment).
    gh_repo: Option<String>,
    /// Directories whose repository a write without an explicit target uses.
    implicit: Vec<PathBuf>,
    /// A write without an explicit target ran after a `cd` the text cannot
    /// resolve.
    implicit_unknown: bool,
    /// #6180: on the host, remotes and script files are read; inside a task
    /// container (`false`) only the text is checked.
    host: bool,
    /// #6180: some scanned text (the command, or a script file it runs) names
    /// the code-export repository, so a `git push` the guard cannot resolve
    /// refuses.
    names_report: bool,
    /// #6180: `git push` invocations whose target needs the remotes.
    pushes: Vec<Push>,
    /// #6180: remotes this command points at the code-export repository
    /// (`git remote add|set-url`, `git config remote.NAME.url`).
    report_remotes: Vec<String>,
    /// #6180: scanning a script file; the scripts it runs are not followed.
    in_file: bool,
    /// #1151: a level read, inline or a script file, holds a `$(..)` the lexer cannot read.
    unreadable: bool,
}

impl Scan {
    fn new(slugs: GuardedSlugs, host: bool, gh_repo: Option<String>, command: &str) -> Self {
        let names_report = slugs.names_code(command);
        Self {
            slugs,
            refusal: None,
            gh_repo,
            implicit: Vec::new(),
            implicit_unknown: false,
            host,
            names_report,
            pushes: Vec::new(),
            report_remotes: Vec::new(),
            in_file: false,
            unreadable: false,
        }
    }
}

// #9527: fast-path scan gate parameterized by active guarded slugs so extra
// aliases passed via slices or `SEED_*` env vars are never skipped.
fn needs_scan_for(command: &str, slugs: &GuardedSlugs) -> bool {
    command.contains("gh")
        || command.contains("push")
        || command.contains("sh")
        || command.contains('/')
        || command.contains("source")
        || command.contains(". ")
        || slugs.names_report(command)
}

/// Whether `command` can reach this guard at all: a gh, git push, script or
/// repository word. Everything else is passed without lexing.
#[must_use]
pub fn needs_scan(command: &str) -> bool {
    let slugs = GuardedSlugs::from_env();
    needs_scan_for(command, &slugs)
}

/// `Some(reason)` when `command`, started in `cwd`, publishes to the report
/// repository by any path but `rsi report-issue`. Reads this process's
/// `GH_REPO`, `SEED_REPORT_REPO_ALIASES`, and `SEED_CODE_REPO_ALIASES`.
#[must_use]
pub fn report_repo_refusal(command: &str, cwd: &Path) -> Option<String> {
    let env_repo = crate::identity::env_var("GH_REPO")
        .ok()
        .filter(|repo| !repo.is_empty());
    report_repo_refusal_with(command, cwd, env_repo.as_deref())
}

/// #6180 (c): the check for a command that runs inside a task container. The
/// host's remotes, files and environment are not the container's, so only an
/// explicit target in the text is refused: a `--repo`/`GH_REPO`/URL naming the
/// report repository or a guarded alias on a gh, HTTP client or `git push` write.
#[must_use]
pub fn report_repo_refusal_in_container(command: &str) -> Option<String> {
    // #9527: delegate to the deterministic alias-taking entry point using `SEED_*` env vars.
    let extra_report = env_aliases(ENV_REPORT_REPO_ALIASES);
    let extra_code = env_aliases(ENV_CODE_REPO_ALIASES);
    let report_refs: Vec<&str> = extra_report.iter().map(String::as_str).collect();
    let code_refs: Vec<&str> = extra_code.iter().map(String::as_str).collect();
    report_repo_refusal_in_container_with_aliases(command, &report_refs, &code_refs)
}

/// #9527: [`report_repo_refusal_in_container`] with explicit extra redirecting
/// report and code-export aliases instead of reading alias env vars.
#[must_use]
pub fn report_repo_refusal_in_container_with_aliases(
    command: &str,
    extra_report_aliases: &[&str],
    extra_code_aliases: &[&str],
) -> Option<String> {
    let slugs = GuardedSlugs::with_aliases(extra_report_aliases, extra_code_aliases);
    if !needs_scan_for(command, &slugs) {
        return None;
    }
    let mut scan = Scan::new(slugs, false, None, command);
    let mut dirs = vec![Dir::Unknown];
    scan_script(command, 0, &mut dirs, &mut scan);
    let unreadable = unreadable_refusal(&scan);
    scan.refusal.or(unreadable)
}

fn unreadable_refusal(scan: &Scan) -> Option<String> {
    scan.unreadable.then(|| UNREADABLE_REFUSAL.to_owned())
}

/// [`report_repo_refusal`] with an explicit inherited `GH_REPO`.
#[must_use]
pub fn report_repo_refusal_with(
    command: &str,
    cwd: &Path,
    env_gh_repo: Option<&str>,
) -> Option<String> {
    // #9527: delegate to the deterministic alias-taking entry point using `SEED_*` env vars.
    let extra_report = env_aliases(ENV_REPORT_REPO_ALIASES);
    let extra_code = env_aliases(ENV_CODE_REPO_ALIASES);
    let report_refs: Vec<&str> = extra_report.iter().map(String::as_str).collect();
    let code_refs: Vec<&str> = extra_code.iter().map(String::as_str).collect();
    report_repo_refusal_with_aliases(command, cwd, env_gh_repo, &report_refs, &code_refs)
}

/// #9527: [`report_repo_refusal_with`] with explicit extra redirecting report
/// and code-export aliases instead of reading alias env vars.
#[must_use]
pub fn report_repo_refusal_with_aliases(
    command: &str,
    cwd: &Path,
    env_gh_repo: Option<&str>,
    extra_report_aliases: &[&str],
    extra_code_aliases: &[&str],
) -> Option<String> {
    let slugs = GuardedSlugs::with_aliases(extra_report_aliases, extra_code_aliases);
    if !needs_scan_for(command, &slugs) {
        return None;
    }
    let gh_repo = env_gh_repo
        .filter(|repo| !repo.is_empty())
        .map(str::to_owned);
    let mut scan = Scan::new(slugs, true, gh_repo, command);
    let mut dirs = vec![Dir::Known(cwd.to_path_buf())];
    scan_script(command, 0, &mut dirs, &mut scan);
    if let Some(reason) = scan.refusal {
        return Some(reason);
    }
    if let Some(reason) = push_refusal(&scan) {
        return Some(reason);
    }
    if scan.implicit_unknown {
        return Some(refusal(
            "this command changes to a directory the guard cannot resolve before a gh write \
without an explicit target; pass `--repo OWNER/REPO` to name the repository you mean",
        ));
    }
    let unreadable = unreadable_refusal(&scan);
    let mut probed: Vec<PathBuf> = Vec::new();
    for dir in &scan.implicit {
        if probed.contains(dir) {
            continue;
        }
        probed.push(dir.clone());
        match remotes_name_report_repo(dir, &scan.slugs) {
            Ok(false) => {}
            Ok(true) => {
                return Some(refusal(&format!(
                    "this gh write names no repository, so gh uses the repository of `{}`, \
whose remotes include the report repository",
                    dir.display()
                )));
            }
            Err(why) => {
                return Some(refusal(&format!(
                    "this gh write names no repository and the remotes of `{}` could not be \
read ({why}); pass `--repo OWNER/REPO` to name the repository you mean",
                    dir.display()
                )));
            }
        }
    }
    unreadable
}

/// #9527: whether any remote URL of `dir` matches the report/explicit slug set
/// (built-in transfer aliases + configured report/code aliases). Called only
/// for implicit `gh` writes without `-R`/`--repo`/`GH_REPO`, never for `git push`.
fn remotes_name_report_repo(dir: &Path, slugs: &GuardedSlugs) -> Result<bool, String> {
    if !dir.is_dir() {
        // The `cd` fails; the command runs in the directory before it, which
        // is probed too.
        return Ok(false);
    }
    Ok(git_remote_urls(dir)?
        .iter()
        .any(|(_, url)| slugs.names_report(url)))
}

/// #6180 (a): the first `git push` whose target resolves to the code-export
/// repository (or a code-export alias, #9527). A push the text cannot resolve
/// (a computed directory or remote) refuses only when some scanned text names
/// a code-export slug: an unrelated script pushing to `"$REMOTE"` keeps working.
fn push_refusal(scan: &Scan) -> Option<String> {
    let unresolved = || {
        refusal(
            "this `git push` goes to a remote or from a directory the guard cannot resolve, in \
a command that names the report repository; push to a literal remote of another repository",
        )
    };
    for push in &scan.pushes {
        if matches!(push.remote, PushRemote::Computed) {
            if scan.names_report {
                return Some(unresolved());
            }
            continue;
        }
        for dir in &push.dirs {
            let path = match dir {
                Dir::Known(path) => path,
                Dir::Unknown if scan.names_report => return Some(unresolved()),
                Dir::Unknown => continue,
            };
            if !path.is_dir() {
                continue;
            }
            let remotes = match git_remote_urls(path) {
                Ok(remotes) => remotes,
                Err(why) => {
                    return Some(refusal(&format!(
                        "the remotes of `{}` could not be read for this `git push` ({why})",
                        path.display()
                    )));
                }
            };
            let hit = remotes.iter().any(|(name, url)| {
                scan.slugs.names_code(url)
                    && match &push.remote {
                        PushRemote::Named(remote) => remote == name,
                        _ => true,
                    }
            });
            if hit {
                let remote = match &push.remote {
                    PushRemote::Named(remote) => format!("`{remote}`"),
                    _ => "the default remote".to_owned(),
                };
                return Some(refusal(&format!(
                    "this `git push` to {remote} from `{}` publishes to it (a remote URL of that \
repository names it); push to another repository's remote",
                    path.display()
                )));
            }
        }
    }
    None
}

/// The `(remote name, URL)` pairs (`url` and `pushurl`) of the repository at
/// `dir`; empty when `dir` is no repository or has no remotes. Bounded in time.
/// Exit 1 (no such key, also outside a repository) is empty; any other exit,
/// including 128 (`fatal: bad config line` on a corrupt `.git/config`, #6907),
/// is an error, so the callers refuse rather than see no remotes.
pub fn git_remote_urls(dir: &Path) -> Result<Vec<(String, String)>, String> {
    let args: Vec<String> = ["config", "--get-regexp", r"^remote\..*\.(url|pushurl)$"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    match crate::custody_scan::probe_git(&args, dir)? {
        (Some(1), _) => Ok(Vec::new()),
        (Some(0), stdout) => Ok(stdout
            .lines()
            .filter_map(|line| {
                let (key, url) = line.split_once(' ')?;
                let name = key
                    .strip_prefix("remote.")?
                    .rsplit_once('.')
                    .map(|(name, _)| name)?;
                Some((name.to_owned(), url.trim().to_owned()))
            })
            .collect()),
        (code, _) => Err(format!("`git config` exited with {}", code.unwrap_or(-1))),
    }
}

fn scan_script(script: &str, depth: usize, dirs: &mut Vec<Dir>, scan: &mut Scan) {
    if depth > MAX_DEPTH {
        scan.refusal = Some(refusal("the command nests shells too deeply to be read"));
        return;
    }
    // A subshell or substitution forgets its `cd` when it ends; keeping the
    // directories it named only probes more, never fewer.
    for item in scoped_commands(script) {
        let Scoped::Command(words) = item else {
            continue;
        };
        if is_unreadable(&words) {
            scan.unreadable = true;
            continue;
        }
        scan_command(&words, depth, dirs, scan);
        if scan.refusal.is_some() {
            return;
        }
    }
}

fn assignment_value<'a>(word: &'a str, name: &str) -> Option<&'a str> {
    word.strip_prefix(name)?.strip_prefix('=')
}

fn scan_command(words: &[String], depth: usize, dirs: &mut Vec<Dir>, scan: &mut Scan) {
    let Some((program, args)) = command_word(words) else {
        // Assignments alone persist in this shell.
        for word in words {
            if let Some(value) = assignment_value(word, "GH_REPO") {
                // #9527: empty `GH_REPO=` unsets the explicit repo just like `gh` does.
                scan.gh_repo = (!value.is_empty()).then(|| value.to_owned());
            }
        }
        return;
    };
    let prefix = &words[..words.len() - args.len() - 1];
    let program_word = words[words.len() - args.len() - 1].as_str();
    let prefix_repo = prefix
        .iter()
        .rev()
        .find_map(|word| assignment_value(word, "GH_REPO"));
    if crate::custody_scan::wrapper_changes_directory(prefix) {
        dirs.push(Dir::Unknown);
    }
    match program {
        "export" | "declare" | "typeset" | "readonly" | "local" => {
            for word in args {
                if let Some(value) = assignment_value(word, "GH_REPO") {
                    scan.gh_repo = (!value.is_empty()).then(|| value.to_owned());
                }
            }
        }
        "cd" => dirs.push(cd_target(args, dirs)),
        "pushd" | "popd" => dirs.push(Dir::Unknown),
        "gh" => {
            let repo = match prefix_repo {
                Some(value) => (!value.is_empty()).then(|| value.to_owned()),
                None => scan.gh_repo.clone(),
            };
            scan_gh(args, repo.as_deref(), dirs, scan);
        }
        "git" => scan_git(args, prefix_changes_repository(prefix), dirs, scan),
        "eval" => scan_script(&args.join(" "), depth + 1, dirs, scan),
        program if SHELLS.contains(&program) => {
            if let Some(inner) = crate::custody_scan::shell_script(program, args) {
                scan_script(inner, depth + 1, dirs, scan);
            } else if let Some(file) = shell_operand(args) {
                scan_file(file, true, false, depth, dirs, scan);
            }
        }
        "source" | "." => {
            if let Some(file) = args.first() {
                scan_file(file, true, true, depth, dirs, scan);
            }
        }
        "curl" | "wget" | "http" | "https" | "xh" | "xhs" => {
            // #9527: check active report/alias slugs (including configured aliases).
            if args.iter().any(|arg| scan.slugs.names_report(arg)) && http_writes(program, args) {
                scan.refusal = Some(refusal(&format!(
                    "`{program}` sends a write request to the repository"
                )));
            }
        }
        // A program named by a path (`./post.sh`, `scripts/x`) may be a script.
        _ if program_word.contains('/') => scan_file(program_word, false, false, depth, dirs, scan),
        _ => {}
    }
}

/// Whether an assignment before the program points git at another repository.
fn prefix_changes_repository(prefix: &[String]) -> bool {
    prefix.iter().any(|word| {
        assignment_value(word, "GIT_DIR").is_some()
            || assignment_value(word, "GIT_WORK_TREE").is_some()
    })
}

/// `git` global options that take the next word as their value.
const GIT_VALUE_OPTIONS: &[&str] = &[
    "-C",
    "-c",
    "--config-env",
    "--git-dir",
    "--work-tree",
    "--namespace",
    "--super-prefix",
    "--exec-path",
];

/// #6180 (a): `git push` and the commands that point a remote at the report
/// repository. `args` are everything after `git`; `redirected` is a
/// `GIT_DIR`/`GIT_WORK_TREE` assignment before it.
fn scan_git(args: &[String], redirected: bool, dirs: &[Dir], scan: &mut Scan) {
    let mut index = 0;
    let mut chdirs: Vec<&str> = Vec::new();
    let mut redirected = redirected;
    while let Some(arg) = args.get(index).map(String::as_str) {
        if GIT_VALUE_OPTIONS.contains(&arg) {
            match arg {
                "-C" => chdirs.extend(args.get(index + 1).map(String::as_str)),
                "--git-dir" | "--work-tree" => redirected = true,
                _ => {}
            }
            index += 2;
        } else if arg.starts_with("--git-dir=") || arg.starts_with("--work-tree=") {
            redirected = true;
            index += 1;
        } else if arg.starts_with('-') {
            index += 1;
        } else {
            break;
        }
    }
    let Some(subcommand) = args.get(index).map(String::as_str) else {
        return;
    };
    let rest = &args[index + 1..];
    match subcommand {
        "push" => {
            // A URL, `--repo=` or `-c remote.X.pushurl=` naming a code-export slug (#9527).
            if args.iter().any(|arg| scan.slugs.names_code(arg)) {
                scan.refusal = Some(refusal("this `git push` names it as its target"));
                return;
            }
            // The text-only checks below hold in a container too; only the
            // remotes on disk are host-only.
            let remote = match push_repository(rest) {
                // A bare push uses the default remote, which this command may
                // have re-pointed (`remote set-url [--push]`, `config
                // remote.NAME.url|pushurl`, `config branch.NAME.remote`).
                None if !scan.report_remotes.is_empty() => {
                    scan.refusal = Some(refusal(
                        "this bare `git push` follows a command that points a remote at it",
                    ));
                    return;
                }
                None => PushRemote::Default,
                Some(word) if word.contains(['$', '`']) => PushRemote::Computed,
                // A URL or a path that does not name the report repository.
                Some(word) if word.contains(['/', ':']) => return,
                Some(name) if scan.report_remotes.iter().any(|remote| remote == name) => {
                    scan.refusal = Some(refusal(&format!(
                        "this `git push` goes to `{name}`, which this command points at it"
                    )));
                    return;
                }
                Some(name) => PushRemote::Named(name.to_owned()),
            };
            if !scan.host {
                return;
            }
            let dirs = dirs
                .iter()
                .map(|dir| {
                    if redirected {
                        Dir::Unknown
                    } else {
                        chdirs
                            .iter()
                            .fold(dir.clone(), |dir, chdir| git_chdir(&dir, chdir))
                    }
                })
                .collect();
            scan.pushes.push(Push { dirs, remote });
        }
        "remote" => {
            let positionals: Vec<&str> = rest
                .iter()
                .map(String::as_str)
                .filter(|arg| !arg.starts_with('-'))
                .collect();
            if let ["add" | "set-url", name, url, ..] = positionals.as_slice()
                && scan.slugs.names_code(url)
            {
                scan.report_remotes.push((*name).to_owned());
            }
        }
        "config" => {
            let positionals: Vec<&str> = rest
                .iter()
                .map(String::as_str)
                .filter(|arg| !arg.starts_with('-'))
                .collect();
            if let [key, value, ..] = positionals.as_slice()
                && scan.slugs.names_code(value)
                && let Some(name) = key.strip_prefix("remote.").and_then(|key| {
                    key.strip_suffix(".pushurl")
                        .or_else(|| key.strip_suffix(".url"))
                })
            {
                scan.report_remotes.push(name.to_owned());
            }
        }
        _ => {}
    }
}

/// The repository operand of `git push` (`--repo` or the first positional),
/// after its value-taking options.
fn push_repository(rest: &[String]) -> Option<&str> {
    let mut iter = rest.iter().map(String::as_str);
    let mut repo = None;
    while let Some(arg) = iter.next() {
        match arg {
            "--repo" => repo = iter.next(),
            "-o" | "--push-option" | "--receive-pack" | "--exec" => {
                iter.next();
            }
            "--" => return repo.or_else(|| iter.next()),
            _ if arg.starts_with("--repo=") => repo = Some(&arg["--repo=".len()..]),
            _ if crate::custody_scan::is_short_cluster(arg) => {
                // `-uo opt`: a cluster ending in `o` takes the next word.
                if arg.ends_with('o') {
                    iter.next();
                }
            }
            _ if arg.starts_with('-') => {}
            _ => return repo.or(Some(arg)),
        }
    }
    repo
}

/// The directory `git -C VALUE` runs in from `dir`.
fn git_chdir(dir: &Dir, value: &str) -> Dir {
    if value.contains(['$', '`', '*', '?', '[', '{']) || value.starts_with('~') {
        return Dir::Unknown;
    }
    let path = Path::new(value);
    if path.is_absolute() {
        return Dir::Known(path.to_path_buf());
    }
    match dir {
        Dir::Known(base) => Dir::Known(base.join(path)),
        Dir::Unknown => Dir::Unknown,
    }
}

/// Bytes of a script file read (#6180); a larger shell script refuses.
const MAX_SCRIPT_BYTES: usize = 256 * 1024;

/// The script operand of a shell started without `-c` (`bash -x FILE ARGS`),
/// after its value-taking options; `None` when it reads standard input.
fn shell_operand(args: &[String]) -> Option<&String> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-o" | "+o" | "-O" | "+O" | "--rcfile" | "--init-file" => {
                iter.next();
            }
            "--" => return iter.next(),
            "-s" => return None,
            word if word.starts_with(['-', '+']) => {}
            _ => return Some(arg),
        }
    }
    None
}

/// #6180 (b): read and scan a script file this command runs directly: the
/// operand of `bash FILE` or `source FILE` (`explicit`: read as shell whatever
/// it starts with), or a program named by a path whose `#!` line names a shell
/// (or that has none, which a shell runs as a script). Binaries and other
/// interpreters' scripts are not read. A computed or missing path, and the
/// scripts a script file runs in turn, are not followed. `sourced` keeps the
/// file's `GH_REPO` in this shell.
fn scan_file(
    file: &str,
    explicit: bool,
    sourced: bool,
    depth: usize,
    dirs: &mut Vec<Dir>,
    scan: &mut Scan,
) {
    if !scan.host || scan.in_file {
        return;
    }
    let Some(path) = script_path(file, dirs) else {
        return;
    };
    let text = match read_script(&path, explicit) {
        Ok(Some(text)) => text,
        Ok(None) => return,
        Err(why) => {
            scan.refusal = Some(refusal(&why));
            return;
        }
    };
    // #9527: use active code-export slug set (including configured aliases).
    scan.names_report |= scan.slugs.names_code(&text);
    let gh_repo = scan.gh_repo.clone();
    scan.in_file = true;
    scan_script(&text, depth + 1, dirs, scan);
    scan.in_file = false;
    if !sourced {
        scan.gh_repo = gh_repo;
    }
}

/// Where a literal script path points from the current directory.
fn script_path(file: &str, dirs: &[Dir]) -> Option<PathBuf> {
    if file.contains(['$', '`', '*', '?', '[', '{']) {
        return None;
    }
    if let Some(rest) = file.strip_prefix("~/") {
        return dirs::home_dir().map(|home| home.join(rest));
    }
    let path = Path::new(file);
    if path.is_absolute() {
        return Some(path.to_path_buf());
    }
    match dirs.last() {
        Some(Dir::Known(base)) if !file.starts_with('~') => Some(base.join(path)),
        _ => None,
    }
}

/// The text of the shell script at `path`; `None` when it is missing, not a
/// regular file, a binary or another interpreter's script. A shell script
/// larger than [`MAX_SCRIPT_BYTES`] refuses.
fn read_script(path: &Path, explicit: bool) -> Result<Option<String>, String> {
    use std::io::Read;
    let Ok(file) = std::fs::File::open(path) else {
        return Ok(None);
    };
    if !file.metadata().is_ok_and(|meta| meta.is_file()) {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    if file
        .take(MAX_SCRIPT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return Ok(None);
    }
    if bytes[..bytes.len().min(1024)].contains(&0) {
        return Ok(None);
    }
    if !explicit && bytes.starts_with(b"#!") && !shebang_names_shell(&bytes) {
        return Ok(None);
    }
    if bytes.len() > MAX_SCRIPT_BYTES {
        return Err(format!(
            "the script file `{}` is too large to read (over {} KiB), so its commands cannot be \
checked",
            path.display(),
            MAX_SCRIPT_BYTES / 1024
        ));
    }
    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
}

/// Whether a `#!` line starts a shell, directly or through `env`.
fn shebang_names_shell(bytes: &[u8]) -> bool {
    let line = bytes[2..]
        .split(|byte| *byte == b'\n')
        .next()
        .unwrap_or_default();
    let line = String::from_utf8_lossy(line);
    let mut words = line.split_whitespace();
    let base = |word: &str| word.rsplit('/').next().unwrap_or(word).to_owned();
    let Some(first) = words.next().map(base) else {
        return false;
    };
    let interpreter = if first == "env" {
        words
            .find(|word| !word.starts_with('-') && !word.contains('='))
            .map(base)
    } else {
        Some(first)
    };
    interpreter.is_some_and(|name| SHELLS.contains(&name.as_str()))
}

/// The directory a `cd` enters: one literal operand (absolute, `~/...`, or
/// relative to the last known directory); anything computed is unknown.
fn cd_target(args: &[String], stack: &[Dir]) -> Dir {
    let operands: Vec<&String> = args
        .iter()
        .filter(|arg| !matches!(arg.as_str(), "-L" | "-P" | "-e" | "-@" | "--"))
        .collect();
    let target = match operands.as_slice() {
        [] => return dirs::home_dir().map_or(Dir::Unknown, Dir::Known),
        [one] => one.as_str(),
        _ => return Dir::Unknown,
    };
    if target == "-" || target.contains(['$', '`', '*', '?', '[', '{']) {
        return Dir::Unknown;
    }
    if let Some(rest) = target.strip_prefix("~/") {
        return dirs::home_dir().map_or(Dir::Unknown, |home| Dir::Known(home.join(rest)));
    }
    if target.starts_with('~') {
        return Dir::Unknown;
    }
    let path = Path::new(target);
    if path.is_absolute() {
        return Dir::Known(path.to_path_buf());
    }
    match stack.last() {
        Some(Dir::Known(base)) => Dir::Known(base.join(path)),
        _ => Dir::Unknown,
    }
}

/// gh's own target: `-R`/`--repo` values, and the remaining positional words.
struct GhWords<'a> {
    repo: Option<&'a str>,
    positionals: Vec<&'a str>,
}

fn gh_words(args: &[String]) -> GhWords<'_> {
    let mut repo = None;
    let mut positionals = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let arg = arg.as_str();
        if arg == "-R" || arg == "--repo" {
            repo = iter.next().map(String::as_str);
        } else if let Some(value) = arg.strip_prefix("--repo=") {
            repo = Some(value);
        } else if let Some(value) = arg.strip_prefix("-R").filter(|value| !value.is_empty()) {
            repo = Some(value.strip_prefix('=').unwrap_or(value));
        } else if arg == "--" {
            positionals.extend(iter.by_ref().map(String::as_str));
        } else if !arg.starts_with('-') {
            positionals.push(arg);
        }
    }
    GhWords { repo, positionals }
}

fn scan_gh(args: &[String], gh_repo: Option<&str>, dirs: &[Dir], scan: &mut Scan) {
    let words = gh_words(args);
    // #9527: empty `--repo`/`GH_REPO` falls back to checkout remotes in `gh`.
    let explicit_repo = words.repo.filter(|repo| !repo.is_empty());
    let gh_repo = gh_repo.filter(|repo| !repo.is_empty());
    let mentions_report = args.iter().any(|arg| scan.slugs.names_report(arg))
        || explicit_repo.is_some_and(|repo| scan.slugs.names_report(repo))
        || gh_repo.is_some_and(|repo| scan.slugs.names_report(repo));
    let Some(&command) = words.positionals.first() else {
        return;
    };
    let subcommand = words.positionals.get(1).copied();
    if command == "api" {
        let after = args
            .iter()
            .position(|arg| arg == "api")
            .map_or(args.len(), |at| at + 1);
        scan_gh_api(&args[after..], mentions_report, gh_repo, dirs, scan);
        return;
    }
    if command == "alias" {
        if mentions_report {
            scan.refusal = Some(refusal(
                "a gh alias naming the repository would bypass this guard",
            ));
        }
        return;
    }
    if SAFE_COMMANDS.contains(&command) {
        return;
    }
    if let Some((_, reads)) = GUARDED_GROUPS.iter().find(|(group, _)| *group == command)
        && subcommand.is_none_or(|sub| reads.contains(&sub))
    {
        return;
    }
    // A write (or a command this guard does not know).
    if mentions_report {
        scan.refusal = Some(refusal(&format!(
            "`gh {command}{}` writes to it",
            subcommand.map(|sub| format!(" {sub}")).unwrap_or_default()
        )));
        return;
    }
    // `gh repo edit OWNER/REPO` names its repository positionally.
    let positional_repo = command == "repo" && words.positionals.len() > 2;
    if explicit_repo.is_some() || gh_repo.is_some() || positional_repo {
        return;
    }
    note_implicit(dirs, scan);
}

fn note_implicit(dirs: &[Dir], scan: &mut Scan) {
    for dir in dirs {
        match dir {
            Dir::Known(path) => scan.implicit.push(path.clone()),
            Dir::Unknown => scan.implicit_unknown = true,
        }
    }
}

/// Value-taking flags of `gh api`.
const API_VALUE_FLAGS: &[&str] = &[
    "-X",
    "--method",
    "-H",
    "--header",
    "-f",
    "--raw-field",
    "-F",
    "--field",
    "--input",
    "-q",
    "--jq",
    "-t",
    "--template",
    "--hostname",
    "-p",
    "--preview",
    "--cache",
];

fn scan_gh_api(
    args: &[String],
    mentions_report: bool,
    gh_repo: Option<&str>,
    dirs: &[Dir],
    scan: &mut Scan,
) {
    let mut method: Option<String> = None;
    let mut fields: Vec<&str> = Vec::new();
    let mut input = false;
    let mut endpoint: Option<&str> = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let arg = arg.as_str();
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => (flag, Some(value)),
            _ => (arg, None),
        };
        let short_inline = (arg.len() > 2 && !arg.starts_with("--") && arg.starts_with('-'))
            .then(|| (&arg[..2], &arg[2..]));
        let (flag, value) = if API_VALUE_FLAGS.contains(&flag) {
            (flag, inline.or_else(|| iter.next().map(String::as_str)))
        } else if let Some((short, rest)) =
            short_inline.filter(|(short, _)| API_VALUE_FLAGS.contains(short))
        {
            (short, Some(rest))
        } else {
            if !arg.starts_with('-') && endpoint.is_none() {
                endpoint = Some(arg);
            }
            continue;
        };
        let value = value.unwrap_or_default();
        match flag {
            "-X" | "--method" => method = Some(value.to_ascii_uppercase()),
            "-f" | "--raw-field" | "-F" | "--field" => fields.push(value),
            "--input" => input = true,
            _ => {}
        }
    }
    let Some(endpoint) = endpoint else {
        return;
    };
    let path = endpoint
        .trim_start_matches("https://api.github.com")
        .trim_start_matches('/');
    if path == "graphql" {
        let mutation = input
            || fields.iter().any(|field| {
                let lower = field.to_ascii_lowercase();
                lower.contains("mutation") || lower.starts_with("query=@")
            });
        if mutation {
            scan.refusal = Some(refusal(
                "a `gh api graphql` mutation names its repository by an opaque id, so the guard \
refuses every one; use a REST endpoint naming the repository you mean, or \
`rsi resolve-review-thread --repo OWNER/REPO --pr N --thread ID` to resolve a review thread (#7297)",
            ));
        }
        return;
    }
    let method = method.unwrap_or_else(|| {
        if fields.is_empty() && !input {
            "GET".to_owned()
        } else {
            "POST".to_owned()
        }
    });
    if matches!(method.as_str(), "GET" | "HEAD") {
        return;
    }
    if mentions_report {
        scan.refusal = Some(refusal(&format!("`gh api -X {method}` writes to it")));
        return;
    }
    if path.starts_with("repositories/") {
        scan.refusal = Some(refusal(
            "a `gh api repositories/<id>` write names its repository by an opaque id; use \
`repos/OWNER/REPO/...`",
        ));
        return;
    }
    let placeholder = ["{owner}", "{repo}", ":owner", ":repo"]
        .iter()
        .any(|placeholder| path.contains(placeholder));
    if placeholder && gh_repo.is_none() {
        note_implicit(dirs, scan);
    }
}

/// Whether an HTTP client invocation sends a body or a write method.
fn http_writes(program: &str, args: &[String]) -> bool {
    match program {
        "curl" => {
            let mut iter = args.iter();
            while let Some(arg) = iter.next() {
                let arg = arg.as_str();
                if arg == "-X" || arg == "--request" {
                    let method = iter.next().map(|m| m.to_ascii_uppercase());
                    if !matches!(method.as_deref(), Some("GET" | "HEAD")) {
                        return true;
                    }
                } else if let Some(method) = arg.strip_prefix("--request=") {
                    if !method.eq_ignore_ascii_case("GET") && !method.eq_ignore_ascii_case("HEAD") {
                        return true;
                    }
                } else if arg.starts_with("--data")
                    || arg.starts_with("--json")
                    || arg.starts_with("--form")
                    || arg.starts_with("--upload-file")
                    || (arg.starts_with('-')
                        && !arg.starts_with("--")
                        && arg[1..].contains(['d', 'F', 'T', 'X']))
                {
                    return true;
                }
            }
            false
        }
        "wget" => args.iter().any(|arg| {
            [
                "--post-data",
                "--post-file",
                "--method",
                "--body-data",
                "--body-file",
            ]
            .iter()
            .any(|flag| arg.starts_with(flag))
        }),
        // HTTPie and xh: a method word other than GET/HEAD, a request item
        // (`key=value`, `key:=json`, `field@file`, `Header:value`) or a form flag.
        _ => {
            let mut positionals = args.iter().filter(|arg| !arg.starts_with('-'));
            let first = positionals.next();
            let method_word = first.filter(|word| word.chars().all(|c| c.is_ascii_uppercase()));
            if method_word.is_some_and(|method| !matches!(method.as_str(), "GET" | "HEAD")) {
                return true;
            }
            let rest = if method_word.is_some() {
                positionals.count()
            } else {
                positionals.count() + 1
            };
            rest > 1
                || args
                    .iter()
                    .any(|arg| matches!(arg.as_str(), "-f" | "--form" | "--raw" | "--multipart"))
        }
    }
}

#[cfg(test)]
#[path = "report_repo_guard_tests.rs"]
mod tests;
