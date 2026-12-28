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
//! Two passes. The first reads the filesystem only, so that a repository of
//! the old harness, or one of an unknown kind, is refused before git is run
//! in it even to read. The second asks git itself and must agree. The
//! daemon's own environment gives git no other way: `main` removes every
//! `GIT_*` variable before anything runs.
//!
//! This is a walk, and a walk is not a wall: the durable answer is a kernel
//! domain around the git processes the daemon starts (not built here).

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

/// `pointer` as written in a file inside `base`: absolute, or from `base`.
fn pointed(base: &Path, pointer: &str) -> PathBuf {
    let pointer = Path::new(pointer.trim());
    if pointer.is_absolute() {
        pointer.to_path_buf()
    } else {
        base.join(pointer)
    }
}

/// A small regular file of git (a gitfile, `commondir`, `alternates`,
/// `config`), never through a link. `None` when it is absent.
fn plain_file(what: &str, path: &Path) -> Result<Option<String>> {
    const CAP: u64 = 1024 * 1024;
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(shape(format!("{what} {}: {error}", path.display()))),
    };
    if meta.file_type().is_symlink() {
        // Where it leads decides the name of the refusal; it is refused
        // either way.
        resolved(what, path)?;
        return Err(shape(format!("{what} {} is a link", path.display())));
    }
    if !meta.is_file() || meta.len() > CAP {
        return Err(shape(format!(
            "{what} {} is not a regular file of a sane size",
            path.display()
        )));
    }
    std::fs::read_to_string(path)
        .map(Some)
        .map_err(|error| shape(format!("{what} {}: {error}", path.display())))
}

/// One `key = value` of a git configuration file, with its section.
struct Setting {
    section: String,
    subsection: Option<String>,
    key: String,
    value: String,
}

/// The repository's own configuration file, read as far as this module
/// needs it: sections, keys and values. A line it cannot place is a refusal.
fn parse_config(path: &Path, text: &str) -> Result<Vec<Setting>> {
    let mut settings = Vec::new();
    let mut section: Option<(String, Option<String>)> = None;
    let mut lines = text.lines();
    while let Some(mut part) = lines.next() {
        // Backslash pairs are literal. Only an unpaired one escapes the newline.
        let mut line = part.to_string();
        while part.bytes().rev().take_while(|&b| b == b'\\').count() % 2 == 1 {
            line.pop();
            part = lines.next().unwrap_or_default();
            line.push_str(part);
        }
        let mut line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        while line.starts_with('[') {
            // The closing bracket: the first one outside a quoted
            // subsection, read as git reads it (a backslash inside the
            // quotes takes the next character). A quote or a bracket in a
            // comment behind the header is not part of it (review da6d4b66
            // of #9525, `parse_config_comment_quote_bypass`).
            let mut end = None;
            let (mut quoted, mut escaped) = (false, false);
            for (at, character) in line.char_indices().skip(1) {
                match character {
                    _ if escaped => escaped = false,
                    '\\' if quoted => escaped = true,
                    '"' => quoted = !quoted,
                    ']' if !quoted => {
                        end = Some(at);
                        break;
                    }
                    _ => {}
                }
            }
            let Some(end) = end else {
                return Err(shape(format!(
                    "{} has a section this daemon cannot read",
                    path.display()
                )));
            };
            let header = line[1..end].trim();
            section = Some(match header.split_once(char::is_whitespace) {
                Some((name, sub)) => (
                    name.to_ascii_lowercase(),
                    Some(sub.trim().trim_matches('"').to_string()),
                ),
                // The old `[section.subsection]` spelling.
                None => match header.split_once('.') {
                    Some((name, sub)) => (name.to_ascii_lowercase(), Some(sub.to_string())),
                    None => (header.to_ascii_lowercase(), None),
                },
            });
            // Git allows a setting on the header's own line.
            line = line[end + 1..].trim();
        }
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        let Some((name, subsection)) = section.clone() else {
            return Err(shape(format!(
                "{} has a setting outside any section",
                path.display()
            )));
        };
        let (key, value) = match line.split_once('=') {
            Some((key, value)) => (key.trim(), value.trim()),
            None => (line, "true"),
        };
        settings.push(Setting {
            section: name,
            subsection,
            key: key.to_ascii_lowercase(),
            value: value.trim_matches('"').to_string(),
        });
    }
    Ok(settings)
}

/// The repository's configuration is of the admitted kind, and no place it
/// names belongs to the old harness. `top` is where a relative hooks path
/// starts.
fn check_config(common: &Path, top: Option<&Path>) -> Result<()> {
    let path = common.join("config");
    let Some(text) = plain_file("the repository's configuration", &path)? else {
        return Err(shape(format!(
            "{} has no configuration file",
            common.display()
        )));
    };
    for setting in parse_config(&path, &text)? {
        let Setting {
            section,
            subsection,
            key,
            value,
        } = &setting;
        match (section.as_str(), subsection.as_deref(), key.as_str()) {
            (name, _, _) if admitted::NO_SECTIONS.contains(&name) => {
                // Named as the old harness's when that is where it reads from.
                check_path(
                    top.unwrap_or(common),
                    "an included configuration file",
                    value,
                )?;
                return Err(shape(format!(
                    "{} reads configuration from elsewhere ([{name}])",
                    path.display()
                )));
            }
            ("core", None, "repositoryformatversion")
                if !admitted::FORMAT_VERSIONS.contains(&value.as_str()) =>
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
                check_path(
                    top.unwrap_or(common),
                    "the hooks path of the repository",
                    value,
                )?;
            }
            ("remote", Some(_), "url" | "pushurl") => {
                check_configured(top.unwrap_or(common), "a remote of the repository", value)?;
            }
            // `[url "<base>"] insteadOf = …`: every such base is where a
            // remote of this repository may really lead.
            ("url", Some(base), _) => {
                check_configured(
                    top.unwrap_or(common),
                    "a rewritten remote of the repository",
                    base,
                )?;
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
    let value = value.trim();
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
    let path = pointed(base, &local);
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
    let Some(text) = plain_file("the alternates file", &info.join("alternates"))? else {
        return Ok(());
    };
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
        let alternate = resolved("an object alternate", &pointed(objects, line))?;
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
fn check_common(common: &Path, top: Option<&Path>) -> Result<()> {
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

/// The git directory and the common directory behind a `.git` entry, read
/// from the files alone.
fn follow_entry(entry: &Path) -> Result<(PathBuf, PathBuf)> {
    let meta = std::fs::symlink_metadata(entry)
        .map_err(|error| shape(format!("{}: {error}", entry.display())))?;
    let git_dir = if meta.file_type().is_dir() {
        resolved("the git directory", entry)?
    } else if meta.file_type().is_symlink() {
        // A link to a directory only. Git reads a gitfile behind a link from
        // the link's own directory and this walk would read it from the
        // target's, so that shape is not followed at all.
        let target = resolved("the link at .git", entry)?;
        if !target.is_dir() {
            return Err(shape(format!(
                "{} is a link that does not lead to a directory",
                entry.display()
            )));
        }
        target
    } else {
        let text = plain_file("the gitfile", entry)?
            .ok_or_else(|| shape(format!("{} vanished", entry.display())))?;
        let pointer = text
            .lines()
            .find_map(|line| line.strip_prefix("gitdir:"))
            .ok_or_else(|| {
                shape(format!(
                    "{} is neither a git directory nor a gitfile",
                    entry.display()
                ))
            })?;
        let base = entry.parent().unwrap_or(Path::new("/"));
        resolved("the git directory a gitfile names", &pointed(base, pointer))?
    };
    let common = match plain_file("the commondir pointer", &git_dir.join("commondir"))? {
        Some(pointer) => resolved("the common git directory", &pointed(&git_dir, &pointer))?,
        None => git_dir.clone(),
    };
    if !is_repository(&git_dir, &common) {
        // Git would walk on to the parent directories here; this walk does
        // not guess where that ends.
        return Err(shape(format!(
            "{} is not a repository (no HEAD, objects or refs)",
            entry.display()
        )));
    }
    Ok((git_dir, common))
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

/// One read-only git answer in `dir`, after the files alone were accepted.
fn git_answer(dir: &Path, what: &str, args: &[&str]) -> Result<String> {
    git_worktree::review_git_read_bounded(dir, args)
        .map(|bytes| String::from_utf8_lossy(&bytes).trim().to_string())
        .map_err(|error| {
            shape(format!(
                "git could not tell {what} of {}: {error}",
                dir.display()
            ))
        })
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
    // Pass 1: the files, as git's discovery walks them. No git runs yet.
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
    let (git_dir, common) = follow_entry(&entry)?;
    check_common(&common, Some(&holder))?;
    if git_dir != common {
        check_worktree_dir(&git_dir)?;
    }

    // Pass 2: git's own answer, which must name the same places.
    let checked = before_probe(&holder)?;
    if !git_worktree::origin_admits_sandbox(dir) {
        return Ok(None);
    }
    let top = resolved(
        "the top of the working tree",
        Path::new(&git_answer(
            dir,
            "the working tree",
            &["rev-parse", "--show-toplevel"],
        )?),
    )?;
    let told_git_dir = resolved(
        "the git directory",
        Path::new(&git_answer(
            dir,
            "the git directory",
            &["rev-parse", "--path-format=absolute", "--git-dir"],
        )?),
    )?;
    let told_common = git_worktree::repository_identity_path(dir)
        .map_err(|error| shape(format!("git could not tell the common directory: {error}")))?;
    not_old_harness("the common git directory", &told_common)?;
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
    check_common(&git_dir, Some(root))
}
