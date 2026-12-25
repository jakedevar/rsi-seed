//! #8612: a pathspec scopes a word diff only when the repository shows it reaches no credential file.

use std::path::{Path, PathBuf};

use crate::credential_file_guard::{git_subcommand_index, piece_names_credential_file};
use crate::custody_scan::probe_git;

/// #8612: `dir` is where the command runs, `quoted` marks the arguments git receives as written.
#[derive(Clone, Copy)]
pub(crate) struct PathspecEvidence<'a> {
    pub(crate) dir: &'a Path,
    pub(crate) quoted: &'a [bool],
}

// #8612: a probe must not run a program the repository's config names.
const QUIET_CONFIG: [&str; 4] = [
    "-c",
    "core.fsmonitor=false",
    "-c",
    "log.showSignature=false",
];

const HISTORY: [&str; 9] = [
    "log",
    "--all",
    "--reflog",
    "--full-history",
    "--diff-merges=separate",
    "--no-relative",
    "--name-status",
    "-z",
    "--format=",
];

/// #8612: `args` are git's arguments as written; any doubt about what they reach is a `false`.
pub(crate) fn pathspecs_reach_no_credential_file(
    args: &[String],
    evidence: PathspecEvidence<'_>,
) -> bool {
    let Some(end) = args.iter().position(|arg| arg == "--") else {
        return false;
    };
    let Some(subcommand) = git_subcommand_index(&args[..end]) else {
        return false;
    };
    let quoted = evidence.quoted.get(end + 1..).unwrap_or_default();
    let (Some(globals), Some(pathspecs)) = (
        read_globals(&args[..subcommand], evidence.dir),
        pathspecs(&args[end + 1..], quoted),
    ) else {
        return false;
    };
    let words = &args[subcommand + 1..end];
    if words.iter().any(|word| widens_past_pathspecs(word)) {
        return false;
    }
    if words
        .iter()
        .any(|word| abbreviates(word, "no-ind", "no-index"))
    {
        return pathspecs
            .iter()
            .all(|path| is_ordinary_file(&globals.dir.join(path)));
    }
    let follows =
        pathspecs.len() == 1 && matches!(args[subcommand].as_str(), "log" | "show" | "whatchanged");
    matched_paths(&globals, words, &pathspecs, follows).is_some_and(|paths| {
        !paths.is_empty() && !paths.iter().any(|path| names_credential_file(path))
    })
}

struct Globals<'a> {
    dir: PathBuf,
    pathspec_modes: Vec<&'a str>,
}

// #8612: any other global option may point git at another repository or reread the pathspecs.
fn read_globals<'a>(globals: &'a [String], cwd: &Path) -> Option<Globals<'a>> {
    let mut dir = cwd.to_path_buf();
    let mut pathspec_modes = Vec::new();
    let mut words = globals.iter();
    while let Some(word) = words.next() {
        match word.as_str() {
            "-C" => dir.push(words.next()?),
            "-c" if sets_path_quoting(words.next()?) => {}
            "--no-pager" | "--no-optional-locks" => {}
            "--literal-pathspecs"
            | "--glob-pathspecs"
            | "--noglob-pathspecs"
            | "--icase-pathspecs" => pathspec_modes.push(word.as_str()),
            _ => return None,
        }
    }
    Some(Globals {
        dir,
        pathspec_modes,
    })
}

// #8617: `core.quotepath` changes only how git quotes a path it prints.
fn sets_path_quoting(setting: &str) -> bool {
    const BOOLS: [&str; 8] = ["true", "false", "yes", "no", "on", "off", "1", "0"];
    setting.split_once('=').is_some_and(|(key, value)| {
        key.eq_ignore_ascii_case("core.quotepath")
            && BOOLS.iter().any(|known| value.eq_ignore_ascii_case(known))
    })
}

// #8612: the shell removes a redirection, and may turn an unquoted pattern into other paths.
fn pathspecs<'a>(words: &'a [String], quoted: &[bool]) -> Option<Vec<&'a str>> {
    let mut named = Vec::new();
    let mut words = words.iter().enumerate();
    while let Some((at, word)) = words.next() {
        let operator = word.trim_start_matches(|c: char| c.is_ascii_digit() || c == '&');
        if operator.starts_with(['<', '>']) {
            if operator.trim_start_matches(['<', '>', '&', '|']).is_empty() {
                words.next();
            }
        } else if !quoted.get(at).copied().unwrap_or(false)
            && (word.starts_with('~') || word.contains(['*', '?', '[', '{', '\\']))
        {
            return None;
        } else {
            named.push(word.as_str());
        }
    }
    (!named.is_empty()).then_some(named)
}

// #8612: these print files the pathspecs do not name, or read more pathspecs.
fn widens_past_pathspecs(word: &str) -> bool {
    abbreviates(word, "full-d", "full-diff")
        || abbreviates(word, "sub", "submodule")
        || word == "--stdin"
}

fn abbreviates(word: &str, shortest: &str, option: &str) -> bool {
    word.strip_prefix("--").is_some_and(|name| {
        let name = name.split('=').next().unwrap_or(name);
        name.starts_with(shortest) && option.starts_with(name)
    })
}

fn is_ordinary_file(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|found| found.is_file())
        && path
            .canonicalize()
            .is_ok_and(|real| !names_credential_file(&real.to_string_lossy()))
}

fn names_credential_file(path: &str) -> bool {
    piece_names_credential_file(&path.to_lowercase().replace('\\', "/"), false)
}

// #8612: the index and every commit git can compare; `--follow` and `log.follow` also print a rename source.
fn matched_paths(
    globals: &Globals<'_>,
    words: &[String],
    pathspecs: &[&str],
    follows: bool,
) -> Option<Vec<String>> {
    let Globals {
        dir,
        pathspec_modes: modes,
    } = globals;
    let mut revisions = Vec::new();
    for word in words.iter().filter(|word| !word.starts_with('-')) {
        let found = probe(dir, &[], &["rev-parse", "--revs-only", word], &[])?;
        revisions.extend(
            found
                .lines()
                .map(|id| id.trim_start_matches('^').to_string()),
        );
    }
    let history = |extra: &[&'static str]| -> Vec<&str> {
        HISTORY
            .iter()
            .copied()
            .chain(extra.iter().copied())
            .chain(revisions.iter().map(String::as_str))
            .collect()
    };
    let mut listings = vec![
        probe(dir, modes, &["ls-files", "-z", "--full-name"], pathspecs)?,
        probe(dir, modes, &history(&["--no-renames"]), pathspecs)?,
    ];
    if follows {
        // #8617: `--follow` is fatal under these two, yet a `:(literal)` pathspec escapes `glob` and follows.
        let followable: Vec<&str> = modes
            .iter()
            .copied()
            .filter(|mode| !matches!(*mode, "--glob-pathspecs" | "--icase-pathspecs"))
            .collect();
        listings.push(probe(dir, &followable, &history(&["--follow"]), pathspecs)?);
    }
    Some(
        listings
            .iter()
            .flat_map(|listing| listing.split('\0'))
            .map(|path| path.trim_start_matches('\n'))
            .filter(|path| !path.is_empty())
            .map(str::to_string)
            .collect(),
    )
}

fn probe(dir: &Path, modes: &[&str], command: &[&str], pathspecs: &[&str]) -> Option<String> {
    let mut args: Vec<String> = QUIET_CONFIG
        .iter()
        .chain(modes)
        .chain(command)
        .map(ToString::to_string)
        .collect();
    if !pathspecs.is_empty() {
        args.push("--".to_string());
        args.extend(pathspecs.iter().map(ToString::to_string));
    }
    match probe_git(&args, dir) {
        Ok((Some(0), stdout)) => Some(stdout),
        _ => None,
    }
}

#[cfg(test)]
#[path = "credential_word_diff_scope_tests.rs"]
mod tests;
