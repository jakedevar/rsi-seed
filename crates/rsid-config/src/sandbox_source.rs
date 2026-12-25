//! Store-free Git source selection. The caller owns bounded command execution
//! and private-ref lifetime; this module never reads a store or starts a process.

use crate::error::{DaemonError, Result};
use crate::project_profile::{PROFILE_PATH, check_integration_branch};
use std::path::{Path, PathBuf};
use std::process::Output;

fn unavailable(origin: &Path, reference: &str) -> DaemonError {
    let code = rsi_common::harness_manager_v2::MANAGER_SANDBOX_SOURCE_REF_UNAVAILABLE;
    DaemonError::InvalidParam(format!(
        "{code}: origin ref {reference} in repository {}; \
         restore the published ref and remote access or select an explicit commit",
        origin.display()
    ))
}

#[must_use]
pub fn valid_object_id(value: &str) -> bool {
    matches!(value.len(), 40 | 64)
        && value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

/// Decode the bounded textual output of a Git observation.
pub fn decode_git_text(bytes: &[u8], label: &str) -> Result<String> {
    std::str::from_utf8(bytes)
        .map(str::trim)
        .map(ToOwned::to_owned)
        .map_err(|_| DaemonError::Process(format!("Git {label} returned non-UTF-8 output")))
}

/// Worktree porcelain fields are nonempty, untrimmed UTF-8 text.
pub fn decode_worktree_field(bytes: &[u8], field: &str) -> Result<String> {
    if bytes.is_empty() {
        return Err(DaemonError::Process(format!(
            "Git worktree list returned an empty {field} field"
        )));
    }
    std::str::from_utf8(bytes)
        .map(ToOwned::to_owned)
        .map_err(|_| DaemonError::Process(format!("Git worktree list {field} was not UTF-8")))
}

/// Compare resolved repository paths when available, retaining lexical
/// equality for registrations whose paths no longer exist.
#[must_use]
pub fn same_path(left: &Path, right: &Path) -> bool {
    match (std::fs::canonicalize(left), std::fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => left == right,
    }
}

fn fetch_published_ref(
    origin: &Path,
    private_ref: &str,
    reference: &str,
    run: &mut impl FnMut(&[&str], &str) -> Result<Output>,
) -> Result<String> {
    let output = run(
        &[
            "fetch",
            "--no-tags",
            "--no-write-fetch-head",
            "--no-recurse-submodules",
            "--refmap=",
            "origin",
            &format!("+{reference}:{private_ref}"),
        ],
        "fetch published sandbox base",
    )
    .map_err(|_| unavailable(origin, reference))?;
    if !output.status.success() {
        return Err(unavailable(origin, reference));
    }
    let output = run(
        &[
            "rev-parse",
            "--verify",
            &format!("{private_ref}^{{commit}}"),
        ],
        "resolve published sandbox base",
    )
    .map_err(|_| unavailable(origin, reference))?;
    let commit = std::str::from_utf8(&output.stdout)
        .unwrap_or_default()
        .trim();
    if !output.status.success() || !valid_object_id(commit) {
        return Err(unavailable(origin, reference));
    }
    Ok(commit.into())
}

pub const CACHED_PUBLISHED_REF_MAX_AGE_SECS: i64 = 30 * 60;
const CACHED_PUBLISHED_REF_CLOCK_SKEW_SECS: i64 = 60;
const DEFAULT_INTEGRATION_BRANCH: &str = "rolling";
const ROLLING: &str = "refs/heads/rolling";
const ORIGIN_DEFAULT_HEAD: &str = "refs/remotes/origin/HEAD";

fn parse_declared_integration_branch(text: &str) -> std::result::Result<Option<String>, String> {
    let profile = crate::project_profile::parse(text).map_err(|error| {
        let detail = error.to_string();
        if detail.contains(PROFILE_PATH) {
            detail
        } else {
            format!("{PROFILE_PATH}: {detail}")
        }
    })?;
    Ok(profile.integration.map(|integration| integration.branch))
}

fn has_local_commit(tip: &str, run: &mut impl FnMut(&[&str], &str) -> Result<Output>) -> bool {
    run(
        &["cat-file", "-e", &format!("{tip}^{{commit}}")],
        "check sandbox commit locally",
    )
    .is_ok_and(|output| output.status.success())
}

fn declared_branch_at_commit(
    origin: &Path,
    default_branch: &str,
    tip: &str,
    run: &mut impl FnMut(&[&str], &str) -> Result<Output>,
) -> Result<Option<String>> {
    let invalid = |why: &str| unavailable(origin, &format!("{PROFILE_PATH} at {tip}: {why}"));
    let output = run(
        &["--literal-pathspecs", "ls-tree", tip, "--", PROFILE_PATH],
        "inspect default branch project profile",
    )
    .map_err(|_| invalid("cannot list profile"))?;
    if !output.status.success() {
        return Err(invalid("cannot list profile"));
    }
    let listing =
        std::str::from_utf8(&output.stdout).map_err(|_| invalid("non-UTF-8 ls-tree output"))?;
    let Some(line) = listing.lines().next() else {
        return Ok(None);
    };
    let mut fields = line.split_whitespace();
    let (Some("100644" | "100755"), Some("blob"), Some(blob)) =
        (fields.next(), fields.next(), fields.next())
    else {
        return Err(invalid("not a regular file"));
    };
    let output = run(
        &["cat-file", "blob", blob],
        "read default branch project profile",
    )
    .map_err(|_| invalid("cannot read profile"))?;
    if !output.status.success() {
        return Err(invalid("cannot read profile"));
    }
    let text = std::str::from_utf8(&output.stdout).map_err(|_| invalid("not valid UTF-8"))?;
    let branch =
        parse_declared_integration_branch(text).map_err(|why| unavailable(origin, &why))?;
    if let Some(branch) = &branch {
        check_integration_branch(branch, Some(default_branch)).map_err(|why| invalid(&why))?;
    }
    Ok(branch)
}

// #9171: read-only; the declaration of the cached default branch, for a launch whose network reads failed and for a seat notice.
/// # Errors
/// The cached default branch holds a profile that cannot be used.
pub fn declared_branch_from_cached_head(
    origin: &Path,
    run: &mut impl FnMut(&[&str], &str) -> Result<Output>,
) -> Result<Option<String>> {
    let Some(tracking) = git_stdout(
        run,
        &["symbolic-ref", "--quiet", ORIGIN_DEFAULT_HEAD],
        "read cached default sandbox branch",
    ) else {
        return Ok(None);
    };
    let Some(default_branch) = tracking.strip_prefix("refs/remotes/origin/") else {
        return Ok(None);
    };
    declared_branch_from_cached_branch(origin, default_branch, run)
}

// #9211: the cached tracking ref of a named default branch, as the ledger reads it, not whatever origin/HEAD points at.
fn declared_branch_from_cached_branch(
    origin: &Path,
    default_branch: &str,
    run: &mut impl FnMut(&[&str], &str) -> Result<Output>,
) -> Result<Option<String>> {
    let Some(tip) = git_stdout(
        run,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/remotes/origin/{default_branch}^{{commit}}"),
        ],
        "resolve cached default sandbox tip",
    )
    .filter(|commit| valid_object_id(commit)) else {
        return Ok(None);
    };
    declared_branch_at_commit(origin, default_branch, &tip, run)
}

fn listed_ref_tip<'a>(
    origin: &Path,
    listing: &'a str,
    target_ref: &str,
) -> Result<Option<&'a str>> {
    let mut tip = None;
    for line in listing.lines() {
        let (value, name) = line
            .split_once('\t')
            .ok_or_else(|| unavailable(origin, target_ref))?;
        if name != target_ref {
            continue;
        }
        if !valid_object_id(value) || tip.replace(value).is_some() {
            return Err(unavailable(origin, target_ref));
        }
    }
    Ok(tip)
}

fn fetch_or_cached_branch(
    origin: &Path,
    private_ref: &str,
    branch: &str,
    listed_tip: &str,
    already_fetched: Option<(&str, &str)>,
    now_unix: i64,
    run: &mut impl FnMut(&[&str], &str) -> Result<Output>,
) -> Result<PublishedBase> {
    let target_ref = format!("refs/heads/{branch}");
    if let Some((fetched_ref, fetched_commit)) = already_fetched
        && fetched_ref == target_ref
    {
        return Ok(PublishedBase {
            commit: fetched_commit.to_owned(),
            reference: target_ref,
            kind: PublishedBaseKind::IntegrationBranch,
            cached_proof: None,
        });
    }
    if let Ok(commit) = fetch_published_ref(origin, private_ref, &target_ref, run) {
        return Ok(PublishedBase {
            commit,
            reference: target_ref,
            kind: PublishedBaseKind::IntegrationBranch,
            cached_proof: None,
        });
    }
    cached_branch(origin, private_ref, branch, Some(listed_tip), now_unix, run)
}

fn fetch_default_fallback(
    origin: &Path,
    url: &str,
    private_ref: &str,
    expected_ref: &str,
    default_ref: &str,
    already_fetched: Option<(&str, &str)>,
    run: &mut impl FnMut(&[&str], &str) -> Result<Output>,
) -> Result<PublishedBase> {
    require_bare_origin(origin, url, expected_ref, run)?;
    let valid = run(
        &["check-ref-format", default_ref],
        "validate default sandbox branch",
    )
    .map_err(|_| unavailable(origin, default_ref))?;
    if !valid.status.success() {
        return Err(unavailable(origin, "HEAD (invalid default branch)"));
    }
    let commit = if let Some((fetched_ref, fetched_commit)) = already_fetched
        && fetched_ref == default_ref
    {
        fetched_commit.to_owned()
    } else {
        fetch_published_ref(origin, private_ref, default_ref, run)?
    };
    Ok(PublishedBase {
        commit,
        reference: default_ref.into(),
        kind: PublishedBaseKind::DefaultBranchFallback,
        cached_proof: None,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublishedBaseKind {
    IntegrationBranch,
    DefaultBranchFallback,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishedBase {
    pub commit: String,
    pub reference: String,
    pub kind: PublishedBaseKind,
    pub cached_proof: Option<String>,
}

struct PublishedContext<'a> {
    origin: &'a Path,
    url: &'a str,
    private_ref: &'a str,
    now_unix: i64,
}

fn resolve_declared_published_base(
    ctx: &PublishedContext<'_>,
    branch: &str,
    parsed: &PublishedListing<'_>,
    fetched_ref: Option<(&str, &str)>,
    run: &mut impl FnMut(&[&str], &str) -> Result<Output>,
) -> Result<PublishedBase> {
    let target_ref = format!("refs/heads/{branch}");
    if target_ref == ROLLING {
        if let Some(tip) = parsed.rolling {
            return fetch_or_cached_branch(
                ctx.origin,
                ctx.private_ref,
                branch,
                tip,
                fetched_ref,
                ctx.now_unix,
                run,
            );
        }
    } else {
        if let Ok(commit) = fetch_published_ref(ctx.origin, ctx.private_ref, &target_ref, run) {
            return Ok(PublishedBase {
                commit,
                reference: target_ref,
                kind: PublishedBaseKind::IntegrationBranch,
                cached_proof: None,
            });
        }
        let Some(declared_listing) = git_stdout(
            run,
            &["ls-remote", "origin", &target_ref],
            "discover declared sandbox branch",
        ) else {
            return cached_branch(ctx.origin, ctx.private_ref, branch, None, ctx.now_unix, run);
        };
        if let Some(tip) = listed_ref_tip(ctx.origin, &declared_listing, &target_ref)? {
            return cached_branch(
                ctx.origin,
                ctx.private_ref,
                branch,
                Some(tip),
                ctx.now_unix,
                run,
            );
        }
        let Some((default_ref, _)) = parsed.default else {
            return Err(unavailable(ctx.origin, &target_ref));
        };
        // #8736: a declared branch not yet on origin bootstraps from the default branch.
        return fetch_default_fallback(
            ctx.origin,
            ctx.url,
            ctx.private_ref,
            &target_ref,
            default_ref,
            fetched_ref,
            run,
        );
    }
    let Some((default_ref, _)) = parsed.default else {
        return Err(unavailable(ctx.origin, &target_ref));
    };
    fetch_default_fallback(
        ctx.origin,
        ctx.url,
        ctx.private_ref,
        &target_ref,
        default_ref,
        fetched_ref,
        run,
    )
}

// #8736: published source order and cache proofs are documented in docs/agents/rsid-rpc-contracts.md.
pub fn resolve_published_base(
    origin: &Path,
    private_ref: &str,
    now_unix: i64,
    run: &mut impl FnMut(&[&str], &str) -> Result<Output>,
) -> Result<PublishedBase> {
    let url = git_stdout(
        run,
        &["remote", "get-url", "origin"],
        "read sandbox source remote",
    )
    .filter(|url| !url.is_empty())
    .ok_or_else(|| unavailable(origin, "refs/heads/rolling (no origin remote configured)"))?;
    let listing = git_stdout(
        run,
        &["ls-remote", "--symref", "origin", "HEAD", ROLLING],
        "discover published sandbox branch",
    );
    let Some(listing) = listing else {
        // #9171: an unreadable listing is a network reason; the fetch runs as before #8736, ahead of any cache.
        let declared = if origin_head_is_published_default(origin, &url, run) {
            declared_branch_from_cached_head(origin, run)?
        } else {
            None
        };
        let branch = declared.unwrap_or_else(|| DEFAULT_INTEGRATION_BRANCH.into());
        let target_ref = format!("refs/heads/{branch}");
        if let Ok(commit) = fetch_published_ref(origin, private_ref, &target_ref, run) {
            return Ok(PublishedBase {
                commit,
                reference: target_ref,
                kind: PublishedBaseKind::IntegrationBranch,
                cached_proof: None,
            });
        }
        return cached_branch(origin, private_ref, &branch, None, now_unix, run);
    };
    let parsed = parse_published_listing(origin, &listing)?;
    let mut already_fetched: Option<(String, String)> = None;
    let declared = if let Some((default_ref, default_tip)) = parsed.default
        && origin_head_is_published_default(origin, &url, run)
    {
        let valid = run(
            &["check-ref-format", default_ref],
            "validate default sandbox branch",
        )
        .map_err(|_| unavailable(origin, default_ref))?;
        if !valid.status.success() {
            return Err(unavailable(origin, "HEAD (invalid default branch)"));
        }
        let default_branch = default_ref
            .strip_prefix("refs/heads/")
            .unwrap_or(default_ref);
        if has_local_commit(default_tip, run) {
            declared_branch_at_commit(origin, default_branch, default_tip, run)?
        } else if let Ok(fetched) = fetch_published_ref(origin, private_ref, default_ref, run) {
            let tip = if has_local_commit(default_tip, run) {
                default_tip.to_owned()
            } else {
                fetched.clone()
            };
            already_fetched = Some((default_ref.to_owned(), fetched));
            declared_branch_at_commit(origin, default_branch, &tip, run)?
        } else {
            // #9171: the profile cannot be fetched; the cached declaration decides, else rolling as before #8736.
            declared_branch_from_cached_branch(origin, default_branch, run)?
        }
    } else {
        None
    };
    let fetched_ref = already_fetched
        .as_ref()
        .map(|(reference, commit)| (reference.as_str(), commit.as_str()));
    if let Some(branch) = declared {
        let ctx = PublishedContext {
            origin,
            url: &url,
            private_ref,
            now_unix,
        };
        return resolve_declared_published_base(&ctx, &branch, &parsed, fetched_ref, run);
    }
    if let Some(tip) = parsed.rolling {
        return fetch_or_cached_branch(
            origin,
            private_ref,
            DEFAULT_INTEGRATION_BRANCH,
            tip,
            fetched_ref,
            now_unix,
            run,
        );
    }
    let Some((default_ref, _)) = parsed.default else {
        return Err(unavailable(
            origin,
            "refs/heads/rolling (default HEAD unresolved)",
        ));
    };
    fetch_default_fallback(
        origin,
        &url,
        private_ref,
        ROLLING,
        default_ref,
        fetched_ref,
        run,
    )
}

/// [`resolve_published_base`] at the current wall-clock time (#6119).
pub fn resolve_published_base_now(
    origin: &Path,
    private_ref: &str,
    run: &mut impl FnMut(&[&str], &str) -> Result<Output>,
) -> Result<PublishedBase> {
    let now_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX)
        });
    resolve_published_base(origin, private_ref, now_unix, run)
}

/// The trimmed UTF-8 stdout of a successful Git observation.
fn git_stdout(
    run: &mut impl FnMut(&[&str], &str) -> Result<Output>,
    args: &[&str],
    label: &str,
) -> Option<String> {
    let output = run(args, label)
        .ok()
        .filter(|output| output.status.success())?;
    String::from_utf8(output.stdout)
        .ok()
        .map(|text| text.trim().to_owned())
}

// #6119: use the cached tracking ref of the selected integration branch itself, only with proof it is current.
fn cached_branch(
    origin: &Path,
    private_ref: &str,
    branch: &str,
    listed: Option<&str>,
    now_unix: i64,
    run: &mut impl FnMut(&[&str], &str) -> Result<Output>,
) -> Result<PublishedBase> {
    let target_ref = format!("refs/heads/{branch}");
    let cached_ref = format!("refs/remotes/origin/{branch}");
    let cached = git_stdout(
        run,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{cached_ref}^{{commit}}"),
        ],
        "resolve cached published sandbox base",
    )
    .filter(|commit| valid_object_id(commit))
    .ok_or_else(|| {
        unavailable(
            origin,
            &format!("{target_ref} (fetch failed; no cached {cached_ref})"),
        )
    })?;
    let proof = match listed {
        Some(tip) if tip == cached => format!(
            "fetch failed; ls-remote lists {target_ref} at {tip}, equal to cached {cached_ref}"
        ),
        Some(tip) => {
            return Err(unavailable(
                origin,
                &format!(
                    "{target_ref} (fetch failed; listed tip {tip} differs from cached \
                     {cached_ref} {cached})"
                ),
            ));
        }
        None => {
            let age = cached_ref_age(&cached_ref, &cached, now_unix, run).ok_or_else(|| {
                unavailable(
                    origin,
                    &format!(
                        "{target_ref} (fetch failed; cached {cached_ref} not proven \
                         updated within {CACHED_PUBLISHED_REF_MAX_AGE_SECS}s)"
                    ),
                )
            })?;
            format!(
                "fetch and ls-remote failed; cached {cached_ref} was updated {age}s ago \
                 (bound {CACHED_PUBLISHED_REF_MAX_AGE_SECS}s)"
            )
        }
    };
    let pinned = run(
        &["update-ref", private_ref, &cached],
        "pin cached published sandbox base",
    )
    .map_err(|_| unavailable(origin, &target_ref))?;
    if !pinned.status.success() {
        return Err(unavailable(origin, &target_ref));
    }
    Ok(PublishedBase {
        commit: cached,
        reference: target_ref,
        kind: PublishedBaseKind::IntegrationBranch,
        cached_proof: Some(proof),
    })
}

fn cached_ref_age(
    cached_ref: &str,
    cached: &str,
    now_unix: i64,
    run: &mut impl FnMut(&[&str], &str) -> Result<Output>,
) -> Option<i64> {
    let entry = git_stdout(
        run,
        &[
            "log",
            "-g",
            "-n1",
            "--date=unix",
            "--format=%H%x09%gd",
            cached_ref,
            "--",
        ],
        "read cached published sandbox base reflog",
    )?;
    let (commit, selector) = entry.split_once('\t')?;
    let age = now_unix.checked_sub(reflog_unix_time(selector)?)?;
    (commit == cached
        && (-CACHED_PUBLISHED_REF_CLOCK_SKEW_SECS..=CACHED_PUBLISHED_REF_MAX_AGE_SECS)
            .contains(&age))
    .then_some(age.max(0))
}

/// `origin/rolling@{1793919816}` (a `--date=unix` selector) to Unix time.
fn reflog_unix_time(selector: &str) -> Option<i64> {
    let (_, tail) = selector.rsplit_once("@{")?;
    tail.strip_suffix('}')?.parse().ok()
}

fn local_origin_path(origin: &Path, url: &str) -> PathBuf {
    let stripped = url
        .strip_prefix("file://localhost")
        .filter(|rest| rest.starts_with('/'))
        .or_else(|| url.strip_prefix("file://"))
        .unwrap_or(url);
    origin.join(stripped)
}

// #9171: the one rule for "this origin is a checkout, not a published default"; the ledger and the launch both ask it.
#[must_use]
pub fn local_origin_checkout(origin: &Path, url: &str) -> Option<PathBuf> {
    Some(local_origin_path(origin, url)).filter(|local| local.is_dir())
}

// #6122: a local non-bare origin's HEAD is whatever branch is checked out there, not a published default.
fn origin_head_is_published_default(
    origin: &Path,
    url: &str,
    run: &mut impl FnMut(&[&str], &str) -> Result<Output>,
) -> bool {
    let Some(local) = local_origin_checkout(origin, url) else {
        return true;
    };
    let Some(path) = local.to_str() else {
        return false;
    };
    git_stdout(
        run,
        &["-C", path, "rev-parse", "--is-bare-repository"],
        "inspect sandbox source remote",
    )
    .as_deref()
        == Some("true")
}

fn require_bare_origin(
    origin: &Path,
    url: &str,
    expected_ref: &str,
    run: &mut impl FnMut(&[&str], &str) -> Result<Output>,
) -> Result<()> {
    if origin_head_is_published_default(origin, url, run) {
        return Ok(());
    }
    Err(unavailable(
        origin,
        &format!(
            "{expected_ref} (origin is a non-bare repository; its HEAD is a checkout, \
             not a published default branch)"
        ),
    ))
}

#[derive(Debug, PartialEq, Eq)]
struct PublishedListing<'a> {
    default: Option<(&'a str, &'a str)>,
    rolling: Option<&'a str>,
}

fn parse_published_listing<'a>(origin: &Path, listing: &'a str) -> Result<PublishedListing<'a>> {
    let ambiguous = || unavailable(origin, "HEAD (ambiguous default)");
    let mut default = None;
    let mut head_commit = None;
    let mut rolling = None;
    for line in listing.lines() {
        let (value, name) = line.split_once('\t').ok_or_else(ambiguous)?;
        if name == ROLLING {
            if !valid_object_id(value) || rolling.replace(value).is_some() {
                return Err(unavailable(origin, ROLLING));
            }
        } else if name != "HEAD" {
            continue;
        } else if let Some(reference) = value.strip_prefix("ref: ") {
            if default.replace(reference).is_some() || !reference.starts_with("refs/heads/") {
                return Err(ambiguous());
            }
        } else if !valid_object_id(value) || head_commit.replace(value).is_some() {
            return Err(ambiguous());
        }
    }
    let default = default.zip(head_commit);
    if rolling.is_none() && default.is_none() {
        return Err(unavailable(
            origin,
            "refs/heads/rolling (default HEAD unresolved)",
        ));
    }
    Ok(PublishedListing { default, rolling })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RollingBaseFallbackReason {
    RemoteUnavailable,
    FetchTimedOut,
    FetchFailed,
    RemoteNotFastForward,
    LocalAhead,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RollingBasePolicy {
    RemoteTip,
    FastForwardOnly,
    // #8736: resolves via resolve_published_base (declared integration branch or bootstrap, else rolling, else bare default, or proven cached integration branch).
    PublishedTip,
}

/// Preserve the existing interactive and successor rolling policies.
pub fn select_rolling_commit(
    policy: RollingBasePolicy,
    local_source: String,
    observed: Option<String>,
    reason: Option<RollingBaseFallbackReason>,
    run: &mut impl FnMut(&[&str], &str) -> Result<Output>,
) -> (String, Option<RollingBaseFallbackReason>) {
    let reason = match (&observed, policy) {
        (Some(remote), RollingBasePolicy::FastForwardOnly) => {
            let ancestry = run(
                &["merge-base", "--is-ancestor", &local_source, remote],
                "compare successor rolling source",
            );
            match ancestry.ok().and_then(|output| output.status.code()) {
                Some(0) => None,
                Some(1) => Some(RollingBaseFallbackReason::RemoteNotFastForward),
                _ => Some(RollingBaseFallbackReason::FetchFailed),
            }
        }
        (Some(remote), RollingBasePolicy::RemoteTip) if remote != &local_source => {
            // A remote that is strictly behind local rolling must not discard
            // committed work in an interactive or unarchive allocation.
            let ancestry = run(
                &["merge-base", "--is-ancestor", remote, &local_source],
                "compare local rolling source",
            );
            match ancestry.ok().and_then(|output| output.status.code()) {
                Some(0) => Some(RollingBaseFallbackReason::LocalAhead),
                Some(1) => None,
                _ => Some(RollingBaseFallbackReason::FetchFailed),
            }
        }
        _ => reason,
    };
    let (commit, fallback_reason) = match (observed, reason) {
        (Some(remote), None) => (remote, None),
        (_, Some(reason)) => (local_source, Some(reason)),
        (None, None) => (local_source, Some(RollingBaseFallbackReason::FetchFailed)),
    };
    (commit, fallback_reason)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
    const OTHER: &str = "89abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn listing_reads_only_head_and_rolling_6122() {
        let origin = Path::new("project");
        let head = format!("ref: refs/heads/master\tHEAD\n{SHA}\tHEAD\n");
        assert_eq!(
            parse_published_listing(origin, &head).unwrap(),
            PublishedListing {
                default: Some(("refs/heads/master", SHA)),
                rolling: None,
            }
        );
        // A non-bare origin also lists tail matches such as its own
        // refs/remotes/origin/HEAD; they are ignored, not ambiguous.
        let tails = format!(
            "{head}ref: refs/remotes/origin/main\trefs/remotes/origin/HEAD\n\
             {OTHER}\trefs/remotes/origin/HEAD\n{OTHER}\trefs/remotes/origin/refs/heads/rolling\n"
        );
        assert_eq!(
            parse_published_listing(origin, &tails).unwrap(),
            PublishedListing {
                default: Some(("refs/heads/master", SHA)),
                rolling: None,
            }
        );
        // An advertised rolling is reported with its tip, never as a default.
        let rolling = format!("{head}{OTHER}\trefs/heads/rolling\n");
        assert_eq!(
            parse_published_listing(origin, &rolling).unwrap(),
            PublishedListing {
                default: Some(("refs/heads/master", SHA)),
                rolling: Some(OTHER),
            }
        );
        for listing in [
            String::new(),
            format!("{SHA}\tHEAD\n"),                // detached remote HEAD
            "ref: refs/heads/master\tHEAD\n".into(), // unborn HEAD
            format!("{head}ref: refs/heads/main\tHEAD\n"),
            format!("{head}{SHA}\tHEAD\n"),
            format!("ref: refs/tags/master\tHEAD\n{SHA}\tHEAD\n"),
            format!("ref: refs/heads/master\tHEAD\ninvalid-sha\tHEAD\n"),
            format!("{head}invalid-sha\trefs/heads/rolling\n"),
            format!("{head}{SHA}\trefs/heads/rolling\n{OTHER}\trefs/heads/rolling\n"),
            "no-tab-line\n".into(),
        ] {
            let error = parse_published_listing(origin, &listing).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("manager_sandbox_source_ref_unavailable"),
                "{error}"
            );
        }
    }

    #[test]
    fn reflog_selector_parses_unix_time_6119() {
        assert_eq!(
            reflog_unix_time("origin/rolling@{1793919816}"),
            Some(1_793_919_816)
        );
        assert_eq!(reflog_unix_time("refs/remotes/origin/rolling@{0}"), Some(0));
        for selector in [
            "origin/rolling",
            "origin/rolling@{2026-11-05 14:54:52 -0800}",
            "origin/rolling@{17939}x",
            "",
        ] {
            assert_eq!(reflog_unix_time(selector), None, "{selector}");
        }
    }

    /// Fake Git observations keyed by subcommand; unix-only because a fake
    /// `ExitStatus` needs `ExitStatusExt`. Real-Git cases live beside
    /// `fresh_rolling_base` in `rsid-store`.
    #[cfg(unix)]
    fn fake_git<'a>(
        answers: &'a [(&'static str, i32, String)],
    ) -> impl FnMut(&[&str], &str) -> Result<Output> + 'a {
        use std::os::unix::process::ExitStatusExt;
        move |args, _label| {
            let key = if args.first() == Some(&"remote") {
                "remote"
            } else {
                args[0]
            };
            let (code, stdout) = answers
                .iter()
                .find(|(name, _, _)| *name == key)
                .map_or((1, String::new()), |(_, code, out)| (*code, out.clone()));
            Ok(Output {
                status: std::process::ExitStatus::from_raw(code << 8),
                stdout: stdout.into_bytes(),
                stderr: Vec::new(),
            })
        }
    }

    #[cfg(unix)]
    #[test]
    fn failed_fetch_uses_cached_rolling_only_with_a_proof_6119() {
        let origin = Path::new("/nonexistent/project");
        let private = "refs/seed/sandbox-base/test";
        let now = 1_793_919_816;
        let cached = ("rev-parse", 0, format!("{SHA}\n"));
        let url = ("remote", 0, "git@example.invalid:project.git\n".to_string());
        let pin = ("update-ref", 0, String::new());
        let unreachable = ("ls-remote", 128, String::new());
        let reflog =
            |commit: &str, at: i64| ("log", 0, format!("{commit}\torigin/rolling@{{{at}}}\n"));

        // The remote still lists rolling at the cached tip.
        let listed = ("ls-remote", 0, format!("{SHA}\trefs/heads/rolling\n"));
        let answers = [url.clone(), listed, cached.clone(), pin.clone()];
        let base = resolve_published_base(origin, private, now, &mut fake_git(&answers)).unwrap();
        assert_eq!(base.commit, SHA);
        assert_eq!(base.reference, "refs/heads/rolling");
        assert!(base.cached_proof.unwrap().contains("ls-remote lists"));

        // Unreachable remote, cache updated within the bound.
        let answers = [
            url.clone(),
            unreachable.clone(),
            cached.clone(),
            reflog(SHA, now - 120),
            pin.clone(),
        ];
        let base = resolve_published_base(origin, private, now, &mut fake_git(&answers)).unwrap();
        assert_eq!(base.commit, SHA);
        assert_eq!(base.reference, "refs/heads/rolling");
        assert!(base.cached_proof.unwrap().contains("updated 120s ago"));

        // Every unproven cache refuses typed and names rolling.
        let refusals = [
            // Listed tip moved past the cache.
            vec![
                url.clone(),
                ("ls-remote", 0, format!("{OTHER}\trefs/heads/rolling\n")),
                cached.clone(),
                pin.clone(),
            ],
            // Older than the bound.
            vec![
                url.clone(),
                unreachable.clone(),
                cached.clone(),
                reflog(SHA, now - CACHED_PUBLISHED_REF_MAX_AGE_SECS - 1),
                pin.clone(),
            ],
            // Far in the future.
            vec![
                url.clone(),
                unreachable.clone(),
                cached.clone(),
                reflog(SHA, now + 3600),
                pin.clone(),
            ],
            // The newest reflog entry records another commit.
            vec![
                url.clone(),
                unreachable.clone(),
                cached.clone(),
                reflog(OTHER, now),
                pin.clone(),
            ],
            // No reflog at all.
            vec![
                url.clone(),
                unreachable.clone(),
                cached.clone(),
                pin.clone(),
            ],
            // No cached tracking ref.
            vec![
                url.clone(),
                unreachable.clone(),
                reflog(SHA, now),
                pin.clone(),
            ],
            // No origin remote (#6122).
            vec![cached.clone(), reflog(SHA, now), pin.clone()],
        ];
        for answers in refusals {
            let error = resolve_published_base(origin, private, now, &mut fake_git(&answers))
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("manager_sandbox_source_ref_unavailable")
                    && error.contains("refs/heads/rolling"),
                "{error}"
            );
        }
    }

    #[cfg(unix)]
    fn answer(code: i32, stdout: &str) -> Result<Output> {
        use std::os::unix::process::ExitStatusExt;
        Ok(Output {
            status: std::process::ExitStatus::from_raw(code << 8),
            stdout: stdout.as_bytes().to_vec(),
            stderr: Vec::new(),
        })
    }

    #[cfg(unix)]
    #[test]
    fn an_undeclared_project_fetches_rolling_when_ls_remote_fails_9171() {
        let origin = Path::new("/nonexistent/project");
        let private = "refs/seed/sandbox-base/test";
        let mut calls = Vec::new();
        let mut run = |args: &[&str], _label: &str| {
            calls.push(args.join(" "));
            match args[0] {
                "remote" => answer(0, "git@example.invalid:project.git\n"),
                "ls-remote" => answer(128, ""),
                "fetch" => answer(0, ""),
                "rev-parse" if args.iter().any(|arg| arg.contains(private)) => {
                    answer(0, &format!("{SHA}\n"))
                }
                _ => answer(1, ""),
            }
        };
        let base = resolve_published_base(origin, private, 0, &mut run).unwrap();
        assert_eq!(base.commit, SHA);
        assert_eq!(base.reference, "refs/heads/rolling");
        assert_eq!(base.kind, PublishedBaseKind::IntegrationBranch);
        assert_eq!(base.cached_proof, None);
        assert!(
            calls
                .iter()
                .any(|call| call.contains("fetch") && call.contains("+refs/heads/rolling:")),
            "{calls:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_unfetchable_default_tip_falls_back_to_rolling_when_it_is_published_9171() {
        let origin = Path::new("/nonexistent/project");
        let private = "refs/seed/sandbox-base/test";
        let mut run = |args: &[&str], _label: &str| match args[0] {
            "remote" => answer(0, "git@example.invalid:project.git\n"),
            "ls-remote" => answer(
                0,
                &format!("ref: refs/heads/main\tHEAD\n{OTHER}\tHEAD\n{SHA}\trefs/heads/rolling\n"),
            ),
            "check-ref-format" => answer(0, ""),
            "fetch" if args.iter().any(|arg| arg.contains("+refs/heads/rolling:")) => answer(0, ""),
            "rev-parse" if args.iter().any(|arg| arg.contains(private)) => {
                answer(0, &format!("{SHA}\n"))
            }
            _ => answer(1, ""),
        };
        let base = resolve_published_base(origin, private, 0, &mut run).unwrap();
        assert_eq!(base.commit, SHA);
        assert_eq!(base.reference, "refs/heads/rolling");
        assert_eq!(base.kind, PublishedBaseKind::IntegrationBranch);
    }

    #[cfg(unix)]
    #[test]
    fn an_unfetchable_default_tip_reads_the_cached_default_branch_not_origin_head_9211() {
        let origin = Path::new("/nonexistent/project");
        let private = "refs/seed/sandbox-base/test";
        let mut calls = Vec::new();
        let mut run = |args: &[&str], _label: &str| {
            calls.push(args.join(" "));
            match args[0] {
                "remote" => answer(0, "git@example.invalid:project.git\n"),
                "ls-remote" => answer(
                    0,
                    &format!(
                        "ref: refs/heads/main\tHEAD\n{OTHER}\tHEAD\n{SHA}\trefs/heads/rolling\n"
                    ),
                ),
                "check-ref-format" => answer(0, ""),
                "fetch" if args.iter().any(|arg| arg.contains("+refs/heads/develop:")) => {
                    answer(0, "")
                }
                "rev-parse" if args.iter().any(|arg| arg.contains(private)) => {
                    answer(0, &format!("{SHA}\n"))
                }
                "rev-parse"
                    if args
                        .iter()
                        .any(|arg| *arg == "refs/remotes/origin/main^{commit}") =>
                {
                    answer(0, &format!("{OTHER}\n"))
                }
                "--literal-pathspecs" => answer(0, "100644 blob 5555\t.rsi/project.toml\n"),
                "cat-file" if args.get(1) == Some(&"blob") => answer(
                    0,
                    "version = 1\n[integration]\nbranch = \"develop\"\nmode = \"queue\"\n",
                ),
                _ => answer(1, ""),
            }
        };
        let base = resolve_published_base(origin, private, 0, &mut run).unwrap();
        assert_eq!(base.reference, "refs/heads/develop", "{calls:?}");
        assert_eq!(base.commit, SHA);
        assert_eq!(base.kind, PublishedBaseKind::IntegrationBranch);
    }

    #[test]
    fn parse_declared_integration_branch_validates_profile_8736() {
        assert_eq!(parse_declared_integration_branch("version = 1\n"), Ok(None));
        assert_eq!(
            parse_declared_integration_branch(
                "version = 1\n[integration]\nbranch = \"develop\"\nmode = \"queue\"\n"
            ),
            Ok(Some("develop".into()))
        );
        assert_eq!(
            parse_declared_integration_branch(
                "version = 1\n[integration]\nbranch = \"ci/integ\"\nmode = \"fast_forward\"\n"
            ),
            Ok(Some("ci/integ".into()))
        );
        for invalid in [
            "version = 2\n[integration]\nbranch = \"develop\"\nmode = \"queue\"\n",
            "version = 1\nunknown_top = true\n[integration]\nbranch = \"develop\"\nmode = \"queue\"\n",
            "version = 1\n[integration]\nbranch = \"develop\"\n",
            "version = 1\n[integration]\nbranch = \"develop\"\nmode = \"queue\"\nextra = 1\n",
            "version = 1\n[integration]\nbranch = \"feat.lock\"\nmode = \"queue\"\n",
            "version = 1\n[integration]\nbranch = \"feat.LOCK\"\nmode = \"queue\"\n",
            "version = 1\n[integration]\nbranch = \"../bad\"\nmode = \"queue\"\n",
            "version = 1\n[integration]\nbranch = \"HEAD\"\nmode = \"queue\"\n",
            "version = 1\n[integration]\nbranch = \"-bad\"\nmode = \"queue\"\n",
            "version = 1\n[integration]\nbranch = \"refs/heads/x\"\nmode = \"queue\"\n",
            "not = [valid toml",
        ] {
            let error = parse_declared_integration_branch(invalid).unwrap_err();
            assert!(error.contains(PROFILE_PATH), "{invalid}: {error}");
            assert!(crate::project_profile::parse(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn non_bare_origin_checkout_profile_never_selects_or_redirects_8736() {
        fn git(dir: &Path, args: &[&str]) -> String {
            let output = std::process::Command::new("git")
                .args([
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.invalid",
                ])
                .args(args)
                .current_dir(dir)
                .output()
                .expect("run git");
            assert!(
                output.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        }

        let temp = tempfile::tempdir().expect("tempdir");
        let remote = temp.path().join("remote");
        let checkout = temp.path().join("checkout");
        std::fs::create_dir(&remote).expect("remote dir");
        git(&remote, &["init", "-q", "-b", "rolling"]);
        std::fs::write(remote.join("tracked"), "base\n").expect("tracked");
        git(&remote, &["add", "tracked"]);
        git(&remote, &["commit", "-qm", "base"]);
        let rolling_tip = git(&remote, &["rev-parse", "HEAD"]);
        git(
            temp.path(),
            &[
                "clone",
                "-q",
                remote.to_str().expect("remote path"),
                checkout.to_str().expect("checkout path"),
            ],
        );

        git(&remote, &["checkout", "-q", "-b", "feat"]);
        std::fs::create_dir_all(remote.join(".rsi")).expect("profile dir");
        std::fs::write(
            remote.join(".rsi/project.toml"),
            "version = 1\n[integration]\nbranch = \"feat\"\nmode = \"queue\"\n",
        )
        .expect("feat profile");
        git(&remote, &["add", ".rsi/project.toml"]);
        git(&remote, &["commit", "-qm", "declare feat on checkout"]);
        let feat_tip = git(&remote, &["rev-parse", "HEAD"]);
        assert_ne!(feat_tip, rolling_tip);

        let mut run = |args: &[&str], _label: &str| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(&checkout)
                .output()
                .map_err(|error| DaemonError::Process(error.to_string()))
        };
        let private = "refs/seed/sandbox-base/non-bare-8736";
        let preserved = resolve_published_base(&checkout, private, 0, &mut run)
            .expect("non-bare origin with rolling preserves rolling");
        assert_eq!(preserved.commit, rolling_tip);
        assert_eq!(preserved.reference, "refs/heads/rolling");
        assert_eq!(preserved.kind, PublishedBaseKind::IntegrationBranch);
        git(&checkout, &["update-ref", "-d", private]);

        git(&remote, &["branch", "-D", "rolling"]);
        git(
            &checkout,
            &["update-ref", "-d", "refs/remotes/origin/rolling"],
        );
        let error = resolve_published_base(&checkout, private, 0, &mut run)
            .expect_err("non-bare origin without rolling must refuse")
            .to_string();
        assert!(
            error.contains("manager_sandbox_source_ref_unavailable")
                && error.contains("origin is a non-bare repository"),
            "{error}"
        );
        assert!(!error.contains(&feat_tip), "{error}");
    }
}
