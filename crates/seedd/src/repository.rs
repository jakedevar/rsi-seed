//! #9521 (reviews 6d777bc2 and b1ee156d): where a launch's directory really
//! keeps its repository, and whether this daemon understands it.
//!
//! The directory a launch names can be outside the old harness's property
//! while its repository is inside it: a linked worktree of the old checkout
//! placed elsewhere, a `.git` that is a gitfile or a link, a `refs`,
//! `reftable` or `objects` directory linked away, `alternates` that borrow
//! the old checkout's objects, a hooks path or a local `origin` there. The
//! allocator reads the repository to snapshot its objects and refs.
//!
//! Two reviews each found a shape a list of "what git may follow" had
//! missed, so this module does not try to know every shape. It knows ONE
//! kind of repository, stated in [`ADMITTED`], and refuses everything else
//! (`repository_shape_refused`): a repository is admitted only when
//! everything that decides where git reads and writes is of a kind the walk
//! below was written for. What it then resolves is asked of
//! `identity::check_not_old_harness` (`working_dir_is_old_harness_property`).
//!
//! The first pass inspects the filesystem and asks Git to list the config as
//! data in a single-file read domain. Only after admission may Git discover
//! the checkout and apply its configuration, inside the phase's kernel domain.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

use rsi_common::identity;
use rsi_common::rpc::INVALID_PARAMS;
use rsid_core::error::{DaemonError, Result};
use rsid_store::sandbox::git_worktree;
use serde_json::json;

/// The one kind of repository this daemon launches in. Anything a repository
/// has beyond this is a refusal, not a pass.
mod admitted {
    /// `core.repositoryformatversion`.
    pub const FORMAT_VERSIONS: [&str; 2] = ["0", "1"];
    /// `extensions.<key>` and the values taken: references as loose files
    /// and `packed-refs`, objects by either hash. Every other extension
    /// (`worktreeConfig`, `partialClone`, `preciousObjects`, a reference
    /// storage other than `files`, one git gains later) is refused.
    pub const EXTENSIONS: [(&str, &[&str]); 2] = [
        ("refstorage", &["files"]),
        ("objectformat", &["sha1", "sha256"]),
    ];
    /// Entries of a git directory whose presence alone is refused: the
    /// reftable store, per-worktree config and truncated history.
    pub const ABSENT: [&str; 3] = ["reftable", "config.worktree", "shallow"];
    /// Sections of the repository's configuration that are refused:
    /// configuration read from elsewhere.
    pub const NO_SECTIONS: [&str; 2] = ["include", "includeif"];
    /// What git reads or writes below the common directory when the
    /// allocator snapshots the donor (including older pinned layouts). Each must be a real file or directory, or absent: a link
    /// here is refused wherever it leads.
    pub const PLAIN: [&str; 19] = [
        "HEAD",
        "config",
        "packed-refs",
        "refs",
        "refs/heads",
        "refs/heads/seed",
        "refs/seed",
        "refs/seed/sources",
        "logs",
        "logs/refs",
        "logs/refs/heads",
        "logs/refs/heads/seed",
        "logs/refs/seed",
        "logs/refs/seed/sources",
        "worktrees",
        "objects",
        "objects/info",
        "objects/info/alternates",
        "objects/pack",
    ];
    pub const FILE_BYTES: u64 = 1024 * 1024;
    /// How far a chain of `alternates` is followed (git itself stops at 5).
    pub const ALTERNATES_DEPTH: usize = 5;
    pub const ALTERNATES_PER_FILE: usize = 32;
}

/// The allowed set, for a reader: see [`admitted`].
pub const ADMITTED: &str = "a working tree with a `.git` directory, a gitfile or a link to a directory; format version 0 or 1; no extension but refStorage=files and objectFormat; no reftable, no config.worktree, no include; no link among the entries git reads and writes below the git directory or in its object store";

fn refusal(code: &'static str, detail: String) -> DaemonError {
    DaemonError::StructuredRpc {
        rpc_code: INVALID_PARAMS,
        message: format!("{code}: {detail}"),
        data: json!({ "code": code, "detail": detail }),
    }
}

/// The path belongs to the old harness: refused by the name the working
/// directory's own refusal has.
fn not_old_harness(what: &str, path: &Path) -> Result<()> {
    identity::check_not_old_harness(path).map_err(|foreign| {
        refusal(
            "working_dir_is_old_harness_property",
            format!("{what}: {foreign}"),
        )
    })
}

/// A repository of a kind this daemon does not follow.
fn shape(detail: String) -> DaemonError {
    refusal(
        "repository_shape_refused",
        format!("{detail}. This daemon launches only in: {ADMITTED}"),
    )
}

/// `path` with every link resolved, and not the old harness's. A path that
/// does not resolve is refused: a link that leads nowhere today can lead
/// anywhere once git creates its target.
fn resolved(what: &str, path: &Path) -> Result<PathBuf> {
    let real = std::fs::canonicalize(path).map_err(|error| {
        shape(format!(
            "{what} {} does not resolve: {error}",
            path.display()
        ))
    })?;
    not_old_harness(what, &real)?;
    Ok(real)
}

/// Require a small regular file when present, without following a link.
fn plain_file_exists(what: &str, path: &Path) -> Result<bool> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(shape(format!("{what} {}: {error}", path.display()))),
    };
    if meta.file_type().is_symlink() {
        // Where it leads decides the name of the refusal; it is refused
        // either way.
        resolved(what, path)?;
        return Err(shape(format!("{what} {} is a link", path.display())));
    }
    if !meta.is_file() || meta.len() > admitted::FILE_BYTES {
        return Err(shape(format!(
            "{what} {} is not a regular file of a sane size",
            path.display()
        )));
    }
    Ok(true)
}

/// The repository's configuration is of the admitted kind, and no place it
/// names belongs to the old harness. `top` is where a relative hooks path
/// starts.
fn check_config(common: &Path, top: &Path) -> Result<()> {
    let path = common.join("config");
    if !plain_file_exists("the repository's configuration", &path)? {
        return Err(shape(format!(
            "{} has no configuration file",
            common.display()
        )));
    }
    let listing = crate::daemon_git::list_config(&path).map_err(|why| {
        shape(format!(
            "the repository's configuration {}: {why}",
            path.display()
        ))
    })?;
    if !listing.is_empty() && !listing.ends_with('\0') {
        return Err(shape(format!(
            "incomplete Git config listing for {}",
            path.display()
        )));
    }
    for record in listing.split_terminator('\0') {
        let (name, value) = record.split_once('\n').unwrap_or((record, "true"));
        let (section, rest) = name.split_once('.').ok_or_else(|| {
            shape(format!(
                "{} has a setting outside any section",
                path.display()
            ))
        })?;
        // Git folds the section and variable names. A subsection retains
        // case and may itself contain dots, including a leading or trailing dot.
        let (subsection, key) = rest
            .rsplit_once('.')
            .map_or((None, rest), |(sub, key)| (Some(sub), key));
        match (section, subsection, key) {
            (name, _, _) if admitted::NO_SECTIONS.contains(&name) => {
                // Named as the old harness's when that is where it reads from.
                check_path(top, "an included configuration file", value)?;
                return Err(shape(format!(
                    "{} reads configuration from elsewhere ([{name}])",
                    path.display()
                )));
            }
            ("core", None, "repositoryformatversion")
                if !admitted::FORMAT_VERSIONS.contains(&value) =>
            {
                return Err(shape(format!(
                    "{} has repository format version {value}",
                    path.display()
                )));
            }
            ("extensions", _, extension) => {
                let value = value.to_ascii_lowercase();
                let known = admitted::EXTENSIONS
                    .iter()
                    .any(|(name, values)| *name == extension && values.contains(&value.as_str()));
                if !known {
                    return Err(shape(format!(
                        "{} sets extensions.{extension} = {value}",
                        path.display()
                    )));
                }
            }
            // Review ed09d636: the work tree is named elsewhere than beside
            // its repository. Git then reports that other place as the top,
            // and whatever repository lies there is the one the allocator
            // would discover.
            ("remote", _, "promisor" | "partialclonefilter") => {
                return Err(shape(format!(
                    "{} declares a partial clone",
                    path.display()
                )));
            }
            ("core", None, "worktree") => {
                return Err(shape(format!(
                    "{} sets core.worktree = {value}",
                    path.display()
                )));
            }
            ("core", None, "hookspath") => {
                check_path(top, "the hooks path of the repository", value)?;
            }
            ("remote", Some(_), "url" | "pushurl") => {
                check_configured(top, "a remote of the repository", value)?;
            }
            // `[url "<base>"] insteadOf = …`: every such base is where a
            // remote of this repository may really lead.
            ("url", Some(base), _) => {
                check_configured(top, "a rewritten remote of the repository", base)?;
            }
            _ => {}
        }
    }
    Ok(())
}

/// `text` with `%XX` escapes decoded, when the result is text.
fn percent_decoded(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let escaped = (bytes[at] == b'%' && at + 2 < bytes.len())
            .then(|| std::str::from_utf8(&bytes[at + 1..at + 3]).ok())
            .flatten()
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match escaped {
            Some(byte) => {
                out.push(byte);
                at += 3;
            }
            None => {
                out.push(bytes[at]);
                at += 1;
            }
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| text.to_string())
}

/// A configured location (a hooks path, a remote, an include): where it
/// leads, when it is a path on this machine. A remote that is not a path
/// (`https://…`, `git@host:…`) passes; a home of another user (`~name/…`),
/// which this module cannot resolve, is refused.
fn check_configured(base: &Path, what: &str, value: &str) -> Result<()> {
    check_location(base, what, value, false)
}

/// A setting git always reads as a path of this machine (`core.hooksPath`,
/// an include): no URL and no `host:path` reading excuses it.
fn check_path(base: &Path, what: &str, value: &str) -> Result<()> {
    check_location(base, what, value, true)
}

fn check_location(base: &Path, what: &str, value: &str, path_only: bool) -> Result<()> {
    if value.is_empty() {
        return Ok(());
    }
    let local: String = if let Some(rest) = value.strip_prefix("file://") {
        let rest = percent_decoded(rest);
        match rest.find('/') {
            // `file:///path`, or `file://host/path` without its host.
            Some(slash) => rest[slash..].to_string(),
            None => return Err(shape(format!("{what} {value} names no path"))),
        }
    } else if value.starts_with('/') || value.starts_with('.') || value.starts_with('~') {
        value.to_string()
    } else if !path_only && value.contains("://") {
        return Ok(()); // a URL of another scheme
    } else if !path_only
        && value
            .split_once(':')
            .is_some_and(|(host, _)| !host.contains('/'))
    {
        return Ok(()); // `host:path`, the scp spelling
    } else {
        value.to_string()
    };
    if let Some(rest) = local.strip_prefix('~') {
        if !(rest.is_empty() || rest.starts_with('/')) {
            return Err(shape(format!("{what} {value} names another user's home")));
        }
        for home in identity::old_harness::user_homes() {
            not_old_harness(what, &home.join(rest.trim_start_matches('/')))?;
        }
        return Ok(());
    }
    let path = base.join(&local);
    // As written and, where it exists, with its links resolved.
    not_old_harness(what, &path)?;
    if let Ok(real) = std::fs::canonicalize(&path) {
        not_old_harness(what, &real)?;
    }
    Ok(())
}

/// The object directories `objects` borrows from, each resolved, asked of
/// the list and itself free of links, to [`admitted::ALTERNATES_DEPTH`].
fn check_alternates(objects: &Path, depth: usize) -> Result<()> {
    let info = objects.join("info");
    if std::fs::symlink_metadata(&info).is_ok_and(|meta| meta.file_type().is_symlink()) {
        resolved("the info directory of an object store", &info)?;
        return Err(shape(format!("{} is a link", info.display())));
    }
    // Git reports usable alternates for an entire repository, not the entries
    // of one file (including missing targets) needed for the depth and fanout checks.
    let path = info.join("alternates");
    if !plain_file_exists("the alternates file", &path)? {
        return Ok(());
    }
    let text = rsid_core::bounded_read::read_text_bounded_nofollow(&path, admitted::FILE_BYTES)
        .map_err(|error| shape(format!("the alternates file {}: {error}", path.display())))?;
    if depth == 0 {
        return Err(shape(format!(
            "the object alternates of {} chain deeper than {}",
            objects.display(),
            admitted::ALTERNATES_DEPTH
        )));
    }
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect();
    if lines.len() > admitted::ALTERNATES_PER_FILE {
        return Err(shape(format!(
            "{} names more than {} alternates",
            objects.display(),
            admitted::ALTERNATES_PER_FILE
        )));
    }
    for line in lines {
        let alternate = resolved("an object alternate", &objects.join(line))?;
        if alternate.file_name().is_some_and(|name| name == "objects")
            && let Some(git_dir) = alternate.parent()
        {
            plain_object_store(git_dir)?;
        }
        check_alternates(&alternate, depth - 1)?;
    }
    Ok(())
}

/// No link where git reads objects (the kept walk of
/// `rsid_core::sandbox_git`: the fan-out directories and loose objects,
/// `pack/` and its files, `info/` and its files).
fn plain_object_store(git_dir: &Path) -> Result<()> {
    rsid_core::sandbox_git::refuse_symlinked_object_store(git_dir)
        .map_err(|found| shape(format!("the object store holds a link: {found}")))
}

/// Everything below a common git directory that the allocator's git reads
/// or writes is of the admitted kind.
fn check_common(common: &Path, top: &Path) -> Result<()> {
    for entry in admitted::ABSENT {
        let path = common.join(entry);
        if let Ok(meta) = std::fs::symlink_metadata(&path) {
            if meta.file_type().is_symlink() {
                resolved("a link inside the git directory", &path)?;
            }
            return Err(shape(format!("{} exists", path.display())));
        }
    }
    for entry in admitted::PLAIN {
        let path = common.join(entry);
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                // Named as the old harness's when that is where it leads.
                resolved("a link inside the git directory", &path)?;
                return Err(shape(format!("{} is a link", path.display())));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(shape(format!("{}: {error}", path.display()))),
        }
    }
    check_config(common, top)?;
    plain_object_store(common)?;
    check_alternates(&common.join("objects"), admitted::ALTERNATES_DEPTH)
}

/// What git itself requires of a git directory: a `HEAD`, and in its common
/// directory `objects` and `refs`.
fn is_repository(git_dir: &Path, common: &Path) -> bool {
    git_dir.join("HEAD").is_file()
        && common.join("objects").is_dir()
        && common.join("refs").is_dir()
}

/// The per-worktree git directory of a linked worktree: nothing git reads
/// or writes there for this launch may be a link.
fn check_worktree_dir(git_dir: &Path) -> Result<()> {
    for entry in [
        "HEAD",
        "commondir",
        "gitdir",
        "logs",
        "refs",
        "index",
        "config.worktree",
    ] {
        let path = git_dir.join(entry);
        if std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_symlink()) {
            resolved("a link inside the worktree's git directory", &path)?;
            return Err(shape(format!("{} is a link", path.display())));
        }
    }
    if git_dir.join("config.worktree").exists() {
        return Err(shape(format!(
            "{} has a config.worktree",
            git_dir.display()
        )));
    }
    Ok(())
}

/// Git terminates a path with one newline. Other whitespace is part of the path.
fn git_path<S: AsRef<OsStr>>(
    dir: &Path,
    what: &str,
    args: impl IntoIterator<Item = S>,
) -> Result<PathBuf> {
    let failed = |why: String| {
        shape(format!(
            "git could not tell {what} of {}: {why}",
            dir.display()
        ))
    };
    let mut command = git_worktree::git_command();
    command
        .current_dir(dir)
        .args(["--no-optional-locks", "rev-parse"])
        .args(args);
    let output = git_worktree::capture_command_bounded_for(
        command,
        "resolve repository path",
        std::time::Duration::from_secs(5),
    )
    .map_err(|error| failed(error.to_string()))?;
    if !output.status.success() {
        return Err(failed(
            String::from_utf8_lossy(&output.stderr).trim_end().into(),
        ));
    }
    let bytes = output
        .stdout
        .strip_suffix(b"\n")
        .ok_or_else(|| failed("incomplete path".into()))?;
    resolved(what, Path::new(OsStr::from_bytes(bytes)))
}

/// The repository of a launch in `dir` (canonical, already outside the old
/// harness's property): `None` when `dir` is in no working tree, else the
/// top of its working tree and the result of `before_probe`, run after the
/// filesystem checks. Refused, typed, when the repository is not of
/// the admitted kind or any place it keeps its git state belongs to the old
/// harness. Blocking.
///
/// Called before the allocator for a fresh launch, and again before a
/// sandboxed session's repository is used for a later turn.
pub fn check<T>(
    dir: &Path,
    before_probe: impl FnOnce(&Path) -> Result<T>,
) -> Result<Option<(PathBuf, T)>> {
    if dir
        .components()
        .any(|part| matches!(part, Component::ParentDir))
    {
        return Err(shape(format!("{} is not a resolved path", dir.display())));
    }
    // Pass 1: locate the repository and inspect its config without loading it.
    let mut entry = None;
    for ancestor in dir.ancestors() {
        let candidate = ancestor.join(".git");
        if std::fs::symlink_metadata(&candidate).is_ok() {
            entry = Some((ancestor.to_path_buf(), candidate));
            break;
        }
        // A directory that is itself a git directory: git would stop here
        // and call it bare. No working tree, no sandbox, and no git is run.
        if is_repository(ancestor, ancestor) {
            return Ok(None);
        }
    }
    let Some((holder, entry)) = entry else {
        return Ok(None);
    };
    let (git_dir, common) =
        crate::daemon_git::Domain::repository_dirs(&holder).ok_or_else(|| {
            shape(format!(
                "the repository of {} changed during inspection",
                holder.display()
            ))
        })?;
    let meta = std::fs::symlink_metadata(&entry)
        .map_err(|error| shape(format!("{}: {error}", entry.display())))?;
    if meta.is_symlink() && !resolved("the link at .git", &entry)?.is_dir() {
        return Err(shape(format!(
            "{} is a link that does not lead to a directory",
            entry.display()
        )));
    }
    if !is_repository(&git_dir, &common) {
        return Err(shape(format!(
            "{} is not a repository (no HEAD, objects or refs)",
            entry.display()
        )));
    }
    check_common(&common, &holder)?;
    if git_dir != common {
        check_worktree_dir(&git_dir)?;
    }
    // This form of rev-parse can validate a gitfile from outside the checkout,
    // after its target HEAD and commondir have passed the filesystem checks.
    let actual = if meta.is_file() {
        git_path(
            Path::new("/"),
            "the git directory a gitfile names",
            [OsStr::new("--resolve-git-dir"), entry.as_os_str()],
        )?
    } else {
        resolved("the git directory", &entry)?
    };
    if actual != git_dir {
        return Err(shape(format!(
            "{} no longer names {}",
            entry.display(),
            git_dir.display()
        )));
    }

    // Pass 2: git's own answer, which must name the same places.
    let checked = before_probe(&holder)?;
    if !git_worktree::origin_admits_sandbox(dir) {
        return Ok(None);
    }
    let top = git_path(dir, "the top of the working tree", ["--show-toplevel"])?;
    let told_git_dir = git_path(dir, "the git directory", ["--absolute-git-dir"])?;
    let told_common = git_path(
        dir,
        "the common git directory",
        ["--path-format=absolute", "--git-common-dir"],
    )?;
    if told_git_dir != git_dir || told_common != common {
        return Err(shape(format!(
            "git places the repository of {} at {} (common {}), its files say {} (common {})",
            dir.display(),
            told_git_dir.display(),
            told_common.display(),
            git_dir.display(),
            common.display()
        )));
    }
    // Review ed09d636: the top git reports is the directory whose repository
    // was examined. Anything else (a work tree set by configuration, or by a
    // means this walk does not know) would hand the allocator a directory
    // whose own repository nobody looked at.
    if top != holder {
        return Err(shape(format!(
            "git reports {} as the top of the working tree, and the repository examined is the one kept at {}",
            top.display(),
            holder.display()
        )));
    }
    Ok(Some((top, checked)))
}

/// A sandbox this daemon made keeps its git state in a real directory of
/// its own, of the admitted kind, with no link and no pointer in it. A
/// session can write its sandbox, so before a later turn lets custody run
/// git there, the sandbox's git directory is walked like a repository's:
/// no `commondir`, no link among the entries git reads, no include, no
/// unknown extension, no link in its object store, and its alternates
/// (which lead to the repository it was made from) asked of the list.
pub fn check_sandbox_root(root: &Path) -> Result<()> {
    let git_dir = root.join(".git");
    match std::fs::symlink_metadata(&git_dir) {
        Ok(meta) if meta.file_type().is_dir() => {}
        Ok(_) => {
            return Err(shape(format!(
                "the sandbox {} no longer keeps its repository in a directory of its own",
                root.display()
            )));
        }
        Err(error) => return Err(shape(format!("{}: {error}", git_dir.display()))),
    }
    if std::fs::symlink_metadata(git_dir.join("commondir")).is_ok()
        || std::fs::symlink_metadata(git_dir.join("gitdir")).is_ok()
    {
        return Err(shape(format!(
            "the sandbox {} points its repository elsewhere (commondir)",
            root.display()
        )));
    }
    if !is_repository(&git_dir, &git_dir) {
        return Err(shape(format!(
            "the sandbox {} no longer holds a repository",
            root.display()
        )));
    }
    check_common(&git_dir, root)
}
