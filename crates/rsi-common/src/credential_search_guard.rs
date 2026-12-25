//! #7428: refuse the recursive searches whose output the file-anchored
//! redaction cannot anchor.
//!
//! A recursive search (`grep -r`, `rg`, `ag`, `git grep`, `find -exec`)
//! reaches a credential file without naming it, so the #7300 name guard does
//! not see it. Its output is redacted instead
//! ([`crate::credential_file_lines`]): each line a search prints carries the
//! path of the file it came from, and every line of a credential file is
//! replaced by the marker. So a plain `grep -r foo .` or `rg --hidden foo`
//! runs, and no directory is walked to decide anything.
//!
//! What this guard refuses is the few output forms that drop the path, where
//! the redaction has no anchor:
//!
//! - `grep -r` with `-h`/`--no-filename`;
//! - `rg` with `-I`/`--no-filename`, `--json`, a custom field separator, a
//!   `--path-separator` other than a slash (#7611), or `--heading` without
//!   line numbers;
//! - `ag` with `--nofilename`, `--ackmate`, or `--group`/`--heading` with
//!   `--nonumbers`;
//! - `git grep` with `-h`, or `--heading` without `-n`;
//! - `find` running a content reader (`-exec cat {} +`, `-exec sh -c ...`)
//!   that a credential file can reach: no `-name`/`-path` test keeps it out,
//!   or the only one sits in a `-prune` alternative (`-name .git -prune -o
//!   -type f -exec cat {} +`, #7611). `-exec grep -H` names the file on every
//!   line and runs (#7613).
//!
//! A listing (`-l`, `-L`, `-c`, `-q`, `--files`) prints no content and is
//! never refused, nor is a `grep --include` whose globs match no credential
//! file. On providers whose tool results can be rewritten (Claude, Harness,
//! and every stored transcript), these refusals close what redaction cannot
//! see. Codex has no such seam: its model reads a plain `grep -r` result
//! before rsid sees it, so there this guard and the name guard are all there
//! is (#7457).
//!
//! #7598: a git diff prefix that holds a word character (`--line-prefix=x`,
//! `--output-indicator-new=a`) is refused too ([`DIFF_PREFIX_REFUSAL`]): it
//! stands before every changed line, where the registry patterns allow only
//! blanks and punctuation before a key.
//! #7628: `grep -rz`, `rg --null-data` and `find -exec grep -z` are refused too: only a NUL record's first line carries the path.
//!
//! #8612: a guard rail for cooperative agents; it reads command text, and the repository only for a scoped word diff.

use crate::credential_file_guard::{
    CREDENTIAL_FILES, FIND_EXEC, WRITE_ONLY, git_subcommand_index, is_registry_key_prefix,
    wildcard_matches,
};
use crate::credential_word_diff_scope::{PathspecEvidence, pathspecs_reach_no_credential_file};

/// What a refused search is told.
pub const RECURSIVE_SEARCH_REFUSAL: &str = "rsi refused this search (#7428): AGENTS.md hard rule 4 \
(never write credentials into logs or transcripts). It searches a directory tree that may hold a \
credential-bearing config file (.npmrc, .netrc, .pypirc, .git-credentials, .docker/config.json, \
...) and prints what it finds without the name of the file each line came from (`grep -rh`, `rg \
-I` or `--no-filename`, `rg --json`, `rg --path-separator`, `--heading` without line numbers, `git \
grep -h`, `ag --nofilename`, `grep -rz` or `--null-data`, which names a whole file only once, or \
`find ... -exec <reader>` whose tests let such a file through, a `-prune ... -o` walk included), so \
the transcript redaction cannot tell a credential file's line from any other. Keep the file names \
in the output (drop `-h`, `-I`, `-z` or `--null-data`, add `-n` to `--heading`, use \
`--no-heading`, run `find ... -exec grep -H`), list matching files with `-l`, or narrow the search \
to the files you need (`grep -r --include='*.rs'`, `rg -g '*.rs'`, `find src -name '*.rs' -exec \
...`; `-name '*.json'`, `'*.yml'`, `'*.toml'` and `'*.conf'` also match config.json, hosts.yml, \
credentials.toml and pip.conf under any directory, so name the files you mean, as in `-name \
'package.json'` or `-name 'Cargo.toml'`). Never print a credential file. Nothing was read or run.";

/// What a git command with a diff prefix the redaction cannot read past is
/// told (#7598).
pub const DIFF_PREFIX_REFUSAL: &str = "rsi refused this git command (#7598): AGENTS.md hard rule 4 \
(never write credentials into logs or transcripts). `--line-prefix` or `--output-indicator-new`, \
`-old` or `-context` puts a letter, digit, `_`, quote or control character before every diff line, \
so the transcript redaction cannot find a registry auth key at the start of a changed .npmrc or \
.yarnrc line. Drop the option, or give it blanks and punctuation only (`--line-prefix='| '`, \
`--output-indicator-new='>'`). Nothing was read or run.";

/// #8606: what an unscoped plain or coloured word diff is told.
pub const WORD_DIFF_REFUSAL: &str = "rsi refused this git command (#8606): AGENTS.md hard rule 4 \
(never write credentials into logs or transcripts). A plain or coloured word diff (`--word-diff`, \
`--color-words`, `--word-diff-regex`) prints file lines with no marker column, so the transcript \
redaction cannot tell where the hunk of a credential file ends. Use `--word-diff=porcelain`, drop \
the option, or name after `--` tracked paths that hold no credential file (`git diff --word-diff \
-- docs/notes.md`). rsi asks the repository what those paths match, which it can only do for a \
plain `git` command in the tool's own directory, whose only global options are `-C <dir>`, `-c \
core.quotepath=<bool>`, `--no-pager`, `--no-optional-locks` and `--literal-pathspecs`, \
`--glob-pathspecs`, `--noglob-pathspecs` or `--icase-pathspecs`: not after `cd` or `export`, with \
`$`, an unquoted pattern, a wrapper or in a container. Nothing was run.";

/// `find` actions whose program prints no file content (a count or a digest),
/// beyond the metadata and write-only programs.
const DIGEST_ONLY: &[&str] = &[
    "wc",
    "md5sum",
    "sha1sum",
    "sha224sum",
    "sha256sum",
    "sha384sum",
    "sha512sum",
    "b2sum",
    "cksum",
    "sum",
    "shasum",
];

/// `find` tests on the file name alone.
pub(crate) const FIND_NAME_TESTS: &[&str] = &["-name", "-iname"];

/// `find` tests on the whole path, where `*` crosses `/`.
pub(crate) const FIND_PATH_TESTS: &[&str] = &["-path", "-ipath", "-wholename", "-iwholename"];

/// `find` tests on the whole path by a regex, which is not read.
pub(crate) const FIND_REGEX_TESTS: &[&str] = &["-regex", "-iregex"];

/// `Some(reason)` when the simple command `program args` (lower case)
/// searches a tree and prints content without its file path
/// ([`RECURSIVE_SEARCH_REFUSAL`]), or is a git command whose diff prefix hides
/// a registry key from the redaction ([`DIFF_PREFIX_REFUSAL`]).
/// `written_args` are the arguments as written, when known: `grep -h` and
/// `grep -H` differ only in case. `metadata_only` are the programs that only
/// name a file ([`crate::credential_guard`]).
#[must_use]
pub(crate) fn recursive_search_refusal(
    program: &str,
    args: &[String],
    written_args: Option<&[String]>,
    metadata_only: &[&str],
    evidence: Option<PathspecEvidence<'_>>,
) -> Option<&'static str> {
    let written = written_args.unwrap_or(args);
    let refused = match program {
        "grep" | "egrep" | "fgrep" | "rgrep" => grep_hides_path(program, written),
        "rg" => rg_hides_path(written),
        "ag" => ag_hides_path(written),
        "git" => {
            let flags = git_flag_words(args, written);
            if git_prefix_hides_keys(&flags) {
                return Some(DIFF_PREFIX_REFUSAL);
            }
            if git_word_diff_drops_markers(&flags)
                && !evidence.is_some_and(|found| pathspecs_reach_no_credential_file(written, found))
            {
                return Some(WORD_DIFF_REFUSAL);
            }
            git_subcommand_index(args)
                .is_some_and(|at| args[at] == "grep" && git_grep_hides_path(&written[at + 1..]))
        }
        "find" => find_prints_unfiltered(args, written, metadata_only),
        _ => false,
    };
    refused.then_some(RECURSIVE_SEARCH_REFUSAL)
}

/// The git diff options that put text before every diff line.
const GIT_PREFIX_OPTIONS: &[&str] = &[
    "line-prefix",
    "output-indicator-new",
    "output-indicator-old",
    "output-indicator-context",
];

// #8612: git reads the word after one of these as its value, never as a diff flag.
const GIT_VALUE_OPTIONS: &[&str] = &[
    "--grep",
    "--author",
    "--committer",
    "--grep-reflog",
    "--since",
    "--after",
    "--since-as-filter",
    "--until",
    "--before",
    "--encoding",
    "--anchored",
    "--ignore-matching-lines",
    "--src-prefix",
    "--dst-prefix",
    "--word-diff-regex",
    "-S",
    "-G",
    "-I",
    "-O",
];

// #8612: these take no detached value, so the word after one starts afresh.
const GIT_FLAG_OPTIONS: &[&str] = &[
    "--all",
    "--oneline",
    "--graph",
    "--patch",
    "--no-patch",
    "--stat",
    "--numstat",
    "--shortstat",
    "--summary",
    "--name-only",
    "--name-status",
    "--cached",
    "--staged",
    "--reverse",
    "--first-parent",
    "--merges",
    "--no-merges",
    "--follow",
    "--decorate",
    "--no-decorate",
    "--abbrev-commit",
    "--left-right",
    "--walk-reflogs",
    "--full-history",
    "--all-match",
    "--invert-grep",
    "--regexp-ignore-case",
    "--extended-regexp",
    "--fixed-strings",
    "--perl-regexp",
    "--pickaxe-all",
    "--pickaxe-regex",
    "--color",
    "--no-color",
    "--color-words",
    "--word-diff",
    "--reflog",
    "--alternate-refs",
    "--not",
    "--simplify-merges",
    "--simplify-by-decoration",
    "--dense",
    "--sparse",
    "--show-pulls",
    "--ancestry-path",
    "--exclude-first-parent-only",
    "--no-min-parents",
    "--no-max-parents",
    "--remove-empty",
    "--cherry",
    "--cherry-mark",
    "--cherry-pick",
    "--left-only",
    "--right-only",
    "--boundary",
    "--topo-order",
    "--date-order",
    "--author-date-order",
    "--no-walk",
    "--do-walk",
    "--branches",
    "--tags",
    "--remotes",
    "--parents",
    "--children",
    "--show-linear-break",
    "--relative-date",
    "--pretty",
    "--no-abbrev-commit",
    "--abbrev",
    "--no-abbrev",
    "--show-signature",
    "--no-show-signature",
    "--notes",
    "--no-notes",
    "--show-notes",
    "--standard-notes",
    "--no-standard-notes",
    "--expand-tabs",
    "--no-expand-tabs",
    "--source",
    "--mailmap",
    "--no-mailmap",
    "--use-mailmap",
    "--no-use-mailmap",
    "--full-diff",
    "--log-size",
    "--clear-decorations",
    "--basic-regexp",
    "--patch-with-raw",
    "--patch-with-stat",
    "--raw",
    "--compact-summary",
    "--dirstat",
    "--cumulative",
    "--dirstat-by-file",
    "--submodule",
    "--color-moved",
    "--no-color-moved",
    "--no-renames",
    "--find-renames",
    "--find-copies",
    "--find-copies-harder",
    "--irreversible-delete",
    "--break-rewrites",
    "--check",
    "--full-index",
    "--binary",
    "--minimal",
    "--histogram",
    "--patience",
    "--indent-heuristic",
    "--no-indent-heuristic",
    "--ignore-cr-at-eol",
    "--ignore-space-at-eol",
    "--ignore-space-change",
    "--ignore-all-space",
    "--ignore-blank-lines",
    "--function-context",
    "--exit-code",
    "--quiet",
    "--ext-diff",
    "--no-ext-diff",
    "--textconv",
    "--no-textconv",
    "--ignore-submodules",
    "--no-prefix",
    "--default-prefix",
    "--relative",
    "--no-relative",
    "--text",
    "--cc",
    "--remerge-diff",
    "--no-diff-merges",
    "--dd",
    "--root",
    "--merge-base",
    "--no-index",
];

// #8612: an unlisted option or shell syntax may take the next word, which then hides no later flag.
fn may_take_next_word(word: &str) -> bool {
    if word.starts_with("--") {
        !word.contains('=') && !GIT_FLAG_OPTIONS.contains(&word)
    } else if word.starts_with('-') {
        word.ends_with(['S', 'G', 'I', 'O', 'L', 'l', 'n'])
    } else {
        word.contains(['<', '>', '$', '`'])
    }
}

// #8612: the words up to `--` that git can read as flags; `written` keeps `-S` apart from `-s`.
fn git_flag_words<'a>(args: &'a [String], written: &[String]) -> Vec<&'a str> {
    let first_value = git_subcommand_index(args)
        .filter(|&at| matches!(args[at].as_str(), "log" | "show" | "diff" | "whatchanged"))
        .map_or(args.len(), |at| at + 1);
    let mut flags = Vec::new();
    let mut taken = false;
    let mut words = (0..args.len()).take_while(|&at| args[at] != "--");
    while let Some(at) = words.next() {
        flags.push(args[at].as_str());
        if at >= first_value && !taken && GIT_VALUE_OPTIONS.contains(&written[at].as_str()) {
            words.next();
        } else {
            taken = may_take_next_word(&written[at]);
        }
    }
    flags
}

/// A git command (lower-case `args`, up to `--`) whose `--line-prefix` or
/// `--output-indicator-*` value holds a character the registry patterns do
/// not read past before a key ([`is_registry_key_prefix`]). The value follows
/// `=` or is the next word, and git accepts an unambiguous abbreviation
/// (`--line-pre=x`).
fn git_prefix_hides_keys(flags: &[&str]) -> bool {
    let mut words = flags.iter();
    while let Some(arg) = words.next() {
        let Some(option) = arg.strip_prefix("--") else {
            continue;
        };
        let (name, value) = match option.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (option, None),
        };
        // An abbreviation must reach past `--line-` or `--output-`, so
        // `--output=FILE` (the diff written to a file) is not one.
        let is_prefix_option = (name.starts_with("line-p") || name.starts_with("output-i"))
            && GIT_PREFIX_OPTIONS
                .iter()
                .any(|known| known.starts_with(name));
        if !is_prefix_option {
            continue;
        }
        let value = value.or_else(|| words.next().copied());
        if value.is_some_and(|value| !is_registry_key_prefix(value)) {
            return true;
        }
    }
    false
}

// #8606: the last mode wins, and `--word-diff-regex` selects plain only when no mode is set yet.
fn git_word_diff_drops_markers(flags: &[&str]) -> bool {
    let mut unmarked = None;
    for arg in flags {
        let Some(option) = arg.strip_prefix("--") else {
            continue;
        };
        let (name, value) = match option.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (option, None),
        };
        if name.starts_with("color-w") && "color-words".starts_with(name) {
            unmarked = Some(true);
        } else if name.starts_with("word-diff-") && "word-diff-regex".starts_with(name) {
            unmarked.get_or_insert(true);
        } else if name.starts_with("word-d") && "word-diff".starts_with(name) {
            unmarked = match value {
                Some("none") => None,
                Some("porcelain") => Some(false),
                _ => Some(true),
            };
        }
    }
    unmarked == Some(true)
}

/// One parsed option: a short letter or a long name, with its value when the
/// option takes one.
#[derive(Debug, PartialEq, Eq)]
enum Opt<'a> {
    Short(char, Option<&'a str>),
    Long(&'a str, Option<&'a str>),
}

impl Opt<'_> {
    fn is_short(&self, letters: &[char]) -> bool {
        matches!(self, Opt::Short(letter, _) if letters.contains(letter))
    }

    fn is_long(&self, names: &[&str]) -> bool {
        matches!(self, Opt::Long(name, _) if names.contains(name))
    }
}

/// The options of `args` up to `--`, wherever they stand (GNU tools permute
/// their arguments). `value_short` letters and `value_long` names take the
/// rest of the cluster or the next word as their value, so a value is never
/// read as an option (`grep -e -h`).
fn options<'a>(args: &'a [String], value_short: &[char], value_long: &[&str]) -> Vec<Opt<'a>> {
    split_args(args, value_short, value_long).0
}

// #7628: `options`, and the operands left over (a lone `-` is one).
fn split_args<'a>(
    args: &'a [String],
    value_short: &[char],
    value_long: &[&str],
) -> (Vec<Opt<'a>>, Vec<&'a str>) {
    let mut parsed = Vec::new();
    let mut operands = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        index += 1;
        if arg == "--" {
            operands.extend(args[index..].iter().map(String::as_str));
            break;
        }
        if let Some(long) = arg.strip_prefix("--") {
            let (name, mut value) = match long.split_once('=') {
                Some((name, value)) => (name, Some(value)),
                None => (long, None),
            };
            if value.is_none() && value_long.contains(&name) {
                value = args.get(index).map(String::as_str);
                index += 1;
            }
            parsed.push(Opt::Long(name, value));
        } else if let Some(cluster) = arg.strip_prefix('-').filter(|cluster| !cluster.is_empty()) {
            for (at, letter) in cluster.char_indices() {
                if value_short.contains(&letter) {
                    let rest = &cluster[at + letter.len_utf8()..];
                    let value = if rest.is_empty() {
                        index += 1;
                        args.get(index - 1).map(String::as_str)
                    } else {
                        Some(rest)
                    };
                    parsed.push(Opt::Short(letter, value));
                    break;
                }
                parsed.push(Opt::Short(letter, None));
            }
        } else {
            operands.push(arg);
        }
    }
    (parsed, operands)
}

// #7628: redirections count only at the end, so a quoted `>x` pattern never hides a later path.
fn before_redirections(args: &[String]) -> &[String] {
    let all_redirections = |words: &[String]| {
        let mut target = false;
        words.iter().all(|word| {
            if std::mem::take(&mut target) {
                return true;
            }
            let bare = word.trim_start_matches(|c: char| c.is_ascii_digit() || c == '&');
            let redirects = bare.starts_with(['<', '>']);
            target = redirects && bare.trim_start_matches(['<', '>', '&', '|']).is_empty();
            redirects
        })
    };
    let end = (0..args.len()).find(|&at| all_redirections(&args[at..]));
    &args[..end.unwrap_or(args.len())]
}

// #7628: a `grep` or `rg` whose every path operand is `-` reads stdin and walks no file.
fn reads_only_stdin(args: &[String], value_short: &[char], value_long: &[&str]) -> bool {
    let (parsed, operands) = split_args(before_redirections(args), value_short, value_long);
    let pattern_in_option = parsed.iter().any(|opt| {
        opt.is_short(&['e', 'f'])
            || matches!(
                opt,
                Opt::Long(name, _) if "regexp".starts_with(name) || "file".starts_with(name)
            )
    });
    let paths = operands.get(usize::from(!pattern_in_option)..);
    paths.is_some_and(|paths| !paths.is_empty() && paths.iter().all(|path| *path == "-"))
}

/// The last of the options that turn a setting on (`on`) or off (`off`), or
/// `None` when neither is given.
fn last_setting(
    parsed: &[Opt<'_>],
    on: impl Fn(&Opt<'_>) -> bool,
    off: impl Fn(&Opt<'_>) -> bool,
) -> Option<bool> {
    parsed.iter().rev().find_map(|opt| {
        if on(opt) {
            Some(true)
        } else if off(opt) {
            Some(false)
        } else {
            None
        }
    })
}

/// GNU and BSD grep options that take a value.
const GREP_VALUE_SHORT: &[char] = &['e', 'f', 'm', 'A', 'B', 'C', 'd', 'D'];
const GREP_VALUE_LONG: &[&str] = &[
    "regexp",
    "file",
    "max-count",
    "after-context",
    "before-context",
    "context",
    "directories",
    "devices",
    "include",
    "exclude",
    "exclude-dir",
    "exclude-from",
    "label",
    "binary-files",
    "group-separator",
];

/// Whether grep options print only file names, counts or a status.
fn grep_lists_only(parsed: &[Opt<'_>]) -> bool {
    parsed.iter().any(|opt| {
        opt.is_short(&['l', 'L', 'c', 'q'])
            || opt.is_long(&[
                "files-with-matches",
                "files-without-match",
                "count",
                "quiet",
                "silent",
            ])
    })
}

// #7628: GNU grep takes any abbreviation past `--null-`; `--null` and `-Z` only end the path with NUL.
fn grep_reads_null_data(parsed: &[Opt<'_>]) -> bool {
    parsed.iter().any(|opt| {
        opt.is_short(&['z'])
            || matches!(
                opt,
                Opt::Long(name, _) if name.starts_with("null-") && "null-data".starts_with(name)
            )
    })
}

/// `grep -r` (or `rgrep`) with `-h`/`--no-filename` and no listing option,
/// unless every `--include` glob matches no credential file.
fn grep_hides_path(program: &str, args: &[String]) -> bool {
    let parsed = options(args, GREP_VALUE_SHORT, GREP_VALUE_LONG);
    let recursive = program == "rgrep"
        || parsed.iter().any(|opt| {
            opt.is_short(&['r', 'R'])
                || opt.is_long(&["recursive", "dereference-recursive"])
                || matches!(opt, Opt::Short('d', Some("recurse")))
                || matches!(opt, Opt::Long("directories", Some("recurse")))
        });
    let hides = last_setting(
        &parsed,
        |opt| opt.is_short(&['h']) || opt.is_long(&["no-filename"]),
        |opt| opt.is_short(&['H']) || opt.is_long(&["with-filename"]),
    ) == Some(true);
    let walks_null_data =
        grep_reads_null_data(&parsed) && !reads_only_stdin(args, GREP_VALUE_SHORT, GREP_VALUE_LONG);
    if !recursive || !(hides || walks_null_data) || grep_lists_only(&parsed) {
        return false;
    }
    let includes: Vec<&str> = parsed
        .iter()
        .filter_map(|opt| match opt {
            Opt::Long("include", Some(glob)) => Some(*glob),
            _ => None,
        })
        .collect();
    includes.is_empty() || includes.iter().any(|glob| name_glob_may_match(glob))
}

/// ripgrep options that take a value.
const RG_VALUE_SHORT: &[char] = &[
    'A', 'B', 'C', 'e', 'E', 'f', 'g', 'j', 'm', 'M', 'r', 't', 'T', 'd',
];
const RG_VALUE_LONG: &[&str] = &[
    "after-context",
    "before-context",
    "context",
    "regexp",
    "encoding",
    "file",
    "glob",
    "iglob",
    "threads",
    "max-count",
    "max-columns",
    "replace",
    "type",
    "type-not",
    "type-add",
    "type-clear",
    "max-depth",
    "maxdepth",
    "path-separator",
    "field-match-separator",
    "field-context-separator",
    "context-separator",
    "color",
    "colors",
    "dfa-size-limit",
    "regex-size-limit",
    "engine",
    "ignore-file",
    "max-filesize",
    "pre",
    "pre-glob",
    "sort",
    "sortr",
    "hyperlink-format",
    "generate",
];

/// Whether rg options print only file names, counts or a status.
fn rg_lists_only(parsed: &[Opt<'_>]) -> bool {
    parsed.iter().any(|opt| {
        opt.is_short(&['l', 'c', 'q'])
            || opt.is_long(&[
                "files-with-matches",
                "files-without-match",
                "count",
                "count-matches",
                "quiet",
                "files",
                "type-list",
            ])
    })
}

/// `rg` whose output drops the path: `-I`/`--no-filename`, `--json`, a custom
/// field separator, `--heading` with no line numbers (a terminal turns line
/// numbers on, a pipe does not), or a `--path-separator` other than a slash,
/// which prints `.netrc` under a tree as `.X.netrc` (#7611).
fn rg_hides_path(args: &[String]) -> bool {
    let parsed = options(args, RG_VALUE_SHORT, RG_VALUE_LONG);
    if rg_lists_only(&parsed) {
        return false;
    }
    let hides = last_setting(
        &parsed,
        |opt| opt.is_short(&['I']) || opt.is_long(&["no-filename"]),
        |opt| opt.is_short(&['H']) || opt.is_long(&["with-filename"]),
    ) == Some(true);
    let json = last_setting(
        &parsed,
        |opt| opt.is_long(&["json"]),
        |opt| opt.is_long(&["no-json"]),
    ) == Some(true);
    let custom_separator = parsed.iter().any(|opt| {
        opt.is_long(&["field-match-separator", "field-context-separator"])
            || matches!(
                opt,
                Opt::Long("path-separator", Some(separator))
                    if !matches!(*separator, "/" | "\\")
            )
    });
    let heading = last_setting(
        &parsed,
        |opt| opt.is_long(&["heading"]),
        |opt| opt.is_long(&["no-heading", "vimgrep"]),
    ) == Some(true);
    let numbered = last_setting(
        &parsed,
        |opt| opt.is_short(&['n']) || opt.is_long(&["line-number", "vimgrep"]),
        |opt| opt.is_short(&['N']) || opt.is_long(&["no-line-number"]),
    ) == Some(true);
    let walks_null_data = parsed.iter().any(|opt| opt.is_long(&["null-data"]))
        && !reads_only_stdin(args, RG_VALUE_SHORT, RG_VALUE_LONG);
    hides || json || custom_separator || walks_null_data || (heading && !numbered)
}

/// The Silver Searcher options that take a value.
const AG_VALUE_SHORT: &[char] = &['A', 'B', 'C', 'G', 'g', 'm', 'p', 'W'];
const AG_VALUE_LONG: &[&str] = &[
    "after",
    "before",
    "context",
    "file-search-regex",
    "max-count",
    "path-to-ignore",
    "width",
    "ignore",
    "ignore-dir",
    "depth",
    "pager",
    "workers",
];

/// `ag` whose output drops the path: `--nofilename`, `--ackmate`, or an
/// explicit group heading with `--nonumbers`.
fn ag_hides_path(args: &[String]) -> bool {
    let parsed = options(args, AG_VALUE_SHORT, AG_VALUE_LONG);
    let lists = parsed.iter().any(|opt| {
        opt.is_short(&['l', 'L', 'c'])
            || opt.is_long(&[
                "files-with-matches",
                "files-without-matches",
                "count",
                "list-file-types",
            ])
    });
    if lists {
        return false;
    }
    let hides = last_setting(
        &parsed,
        |opt| opt.is_long(&["nofilename"]),
        |opt| opt.is_long(&["filename"]),
    ) == Some(true);
    let grouped = last_setting(
        &parsed,
        |opt| opt.is_long(&["group", "heading"]),
        |opt| opt.is_long(&["nogroup", "noheading", "vimgrep"]),
    ) == Some(true);
    let unnumbered = last_setting(
        &parsed,
        |opt| opt.is_long(&["nonumbers"]),
        |opt| opt.is_long(&["numbers"]),
    ) == Some(true);
    hides || parsed.iter().any(|opt| opt.is_long(&["ackmate"])) || (grouped && unnumbered)
}

/// `git grep` options that take a value.
const GIT_GREP_VALUE_SHORT: &[char] = &['e', 'f', 'A', 'B', 'C', 'm'];
const GIT_GREP_VALUE_LONG: &[&str] = &[
    "after-context",
    "before-context",
    "context",
    "max-count",
    "max-depth",
    "threads",
];

/// `git grep` (the arguments after `grep`) whose output drops the path: `-h`,
/// or `--heading` without `-n`.
fn git_grep_hides_path(args: &[String]) -> bool {
    let parsed = options(args, GIT_GREP_VALUE_SHORT, GIT_GREP_VALUE_LONG);
    let lists = parsed.iter().any(|opt| {
        opt.is_short(&['l', 'L', 'c', 'q'])
            || opt.is_long(&[
                "files-with-matches",
                "name-only",
                "files-without-match",
                "count",
                "quiet",
            ])
    });
    if lists {
        return false;
    }
    let hides = last_setting(
        &parsed,
        |opt| opt.is_short(&['h']),
        |opt| opt.is_short(&['H']),
    ) == Some(true);
    let heading = last_setting(
        &parsed,
        |opt| opt.is_long(&["heading"]),
        |opt| opt.is_long(&["no-heading"]),
    ) == Some(true);
    let numbered = last_setting(
        &parsed,
        |opt| opt.is_short(&['n']) || opt.is_long(&["line-number"]),
        |opt| opt.is_long(&["no-line-number"]),
    ) == Some(true);
    hides || (heading && !numbered)
}

/// What one `find` test says of one credential file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verdict {
    /// True for that file wherever it lies.
    True,
    /// False for that file wherever it lies.
    False,
    /// It depends on something the command text does not say.
    Unknown,
}

impl Verdict {
    fn not(self) -> Self {
        match self {
            Self::True => Self::False,
            Self::False => Self::True,
            Self::Unknown => Self::Unknown,
        }
    }

    fn and(self, other: Self) -> Self {
        match (self, other) {
            (Self::False, _) | (_, Self::False) => Self::False,
            (Self::True, Self::True) => Self::True,
            _ => Self::Unknown,
        }
    }

    fn or(self, other: Self) -> Self {
        match (self, other) {
            (Self::True, _) | (_, Self::True) => Self::True,
            (Self::False, Self::False) => Self::False,
            _ => Self::Unknown,
        }
    }
}

/// A `find` (lower-case `args`, and the same words as `written`) that runs a
/// content reader on what it selects (`-exec cat {} +`) while a credential
/// file can still reach that action.
///
/// The expression is read as `find` evaluates it, once for each
/// [`CREDENTIAL_FILES`] entry: operands joined by `-a` (or nothing) run until
/// one is false, alternatives joined by `-o` run until one is true, `!`
/// negates and parentheses group. A `-name` test is decided by the entry's
/// file name, a `-path` test where its last component decides it, and every
/// other test is unknown. So the walk is refused when no test keeps the entry
/// from the reader: no name test at all, a glob that matches the entry, or
/// the `-prune` idiom, whose `-name .git -prune -o` alternative leaves every
/// other file to the action behind it (#7611). An exclusion by glob (`! -name
/// 'cred*'`) keeps the entry out and is allowed; one that spells the file
/// name, or the dotfile glob `.*`, is the name guard's to refuse (#7300).
///
/// An entry that names its directory (`.docker/config.json`,
/// `.config/gh/hosts.yml`) is read under every start directory, a plain
/// relative one included: `find` walks into hidden directories, so `find
/// dotfiles -name '*.yml' -exec cat {} +` reaches
/// `dotfiles/gh/.config/gh/hosts.yml`, the real store behind a symlinked
/// home, and `find src -name '*.json'` a committed `.docker/config.json`
/// (#7626). The npm and Yarn files are not read at all: their values are
/// redacted by key wherever a reader prints them, so they need no file name
/// ([`crate::credential_file_lines::KEY_REDACTED_FILES`]).
fn find_prints_unfiltered(args: &[String], written: &[String], metadata_only: &[&str]) -> bool {
    if !args.iter().any(|arg| FIND_EXEC.contains(&arg.as_str())) {
        return false;
    }
    let start = find_expression_start(args);
    let expression = &args[start..];
    let written = written.get(start..).unwrap_or(expression);
    let anchored = CREDENTIAL_FILES
        .iter()
        .filter(|file| !crate::credential_file_lines::KEY_REDACTED_FILES.contains(file));
    anchored.into_iter().any(|file| {
        let mut walk = FindWalk {
            tokens: expression,
            written,
            at: 0,
            metadata_only,
            file,
            printed: false,
            prints_anywhere: false,
            malformed: false,
        };
        walk.list(true);
        // A stray `)` or a missing one: the grouping is not what was read,
        // so any reader is taken to run.
        if walk.malformed || walk.at < walk.tokens.len() {
            return walk.prints_anywhere || walk.at < walk.tokens.len();
        }
        walk.printed
    })
}

/// The index a `find` expression starts at, after the options (`-H`, `-L`,
/// `-P`, `-O3`, `-D opts`) and the start directories.
fn find_expression_start(args: &[String]) -> usize {
    let mut first = 0;
    while let Some(arg) = args.get(first) {
        let optimisation = arg
            .strip_prefix("-o")
            .is_some_and(|level| !level.is_empty() && level.bytes().all(|b| b.is_ascii_digit()));
        if matches!(arg.as_str(), "-h" | "-l" | "-p") || optimisation {
            first += 1;
        } else if arg == "-d" && args.len() > first + 1 {
            first += 2;
        } else {
            break;
        }
    }
    args[first..]
        .iter()
        .position(|arg| {
            arg.starts_with('-') || matches!(arg.as_str(), "(" | "\\(" | ")" | "\\)" | "!" | ",")
        })
        .map_or(args.len(), |at| first + at)
}

/// The index of the word that ends the `-exec` action whose command starts at
/// `from` (`;` or `+`), or the length of `tokens` when nothing ends it.
/// #7628: as `find` reads it, `+` ends only `-exec`/`-execdir`, and only right after `{}`.
fn exec_end(action: &str, tokens: &[String], from: usize) -> usize {
    let batches = matches!(action, "-exec" | "-execdir");
    (from..tokens.len())
        .find(|&at| match tokens[at].as_str() {
            ";" | r"\;" => true,
            "+" => batches && at > from && tokens[at - 1] == "{}",
            _ => false,
        })
        .unwrap_or(tokens.len())
}

/// One reading of a `find` expression for one credential file.
struct FindWalk<'a> {
    /// The expression, lower case.
    tokens: &'a [String],
    /// The same words as written (`grep -H` and `grep -h` differ in case).
    written: &'a [String],
    at: usize,
    metadata_only: &'a [&'a str],
    /// The [`CREDENTIAL_FILES`] entry the expression is read for.
    file: &'a str,
    /// A content reader may run on `file`.
    printed: bool,
    /// The expression holds a content reader, reached or not.
    prints_anywhere: bool,
    /// A parenthesis has no partner.
    malformed: bool,
}

impl<'a> FindWalk<'a> {
    fn peek(&self) -> Option<&'a str> {
        let tokens: &'a [String] = self.tokens;
        tokens.get(self.at).map(String::as_str)
    }

    fn take(&mut self, words: &[&str]) -> bool {
        let found = self.peek().is_some_and(|token| words.contains(&token));
        if found {
            self.at += 1;
        }
        found
    }

    /// `expr , expr`: both run, the last one decides.
    fn list(&mut self, live: bool) -> Verdict {
        let mut value = self.alternatives(live);
        while self.take(&[","]) {
            value = self.alternatives(live);
        }
        value
    }

    /// `expr -o expr`: the right side runs only where the left is false.
    fn alternatives(&mut self, live: bool) -> Verdict {
        let mut value = self.conjunction(live);
        while self.take(&["-o", "-or"]) {
            let right = self.conjunction(live && value != Verdict::True);
            value = value.or(right);
        }
        value
    }

    /// `expr [-a] expr`: the right side runs only where the left is true.
    fn conjunction(&mut self, live: bool) -> Verdict {
        let mut value = Verdict::True;
        while !matches!(self.peek(), None | Some(")" | "\\)" | "-o" | "-or" | ",")) {
            if self.take(&["-a", "-and"]) {
                continue;
            }
            let operand = self.operand(live && value != Verdict::False);
            value = value.and(operand);
        }
        value
    }

    fn operand(&mut self, live: bool) -> Verdict {
        let Some(token) = self.peek() else {
            return Verdict::Unknown;
        };
        self.at += 1;
        match token {
            "!" | "-not" => self.operand(live).not(),
            "(" | "\\(" => {
                let value = self.list(live);
                if !self.take(&[")", "\\)"]) {
                    self.malformed = true;
                }
                value
            }
            _ if FIND_EXEC.contains(&token) => {
                let end = exec_end(token, self.tokens, self.at);
                let prints = match self.tokens.get(self.at) {
                    Some(program) if self.at < end => {
                        let from = (self.at + 1).min(end);
                        exec_prints_content(
                            program,
                            &self.tokens[from..end],
                            self.written
                                .get(from..end)
                                .unwrap_or(&self.tokens[from..end]),
                            self.metadata_only,
                        )
                    }
                    _ => true,
                };
                self.at = (end + 1).min(self.tokens.len());
                self.prints_anywhere |= prints;
                self.printed |= prints && live;
                Verdict::Unknown
            }
            _ if FIND_NAME_TESTS.contains(&token) => {
                let pattern = self.peek();
                self.at = (self.at + 1).min(self.tokens.len());
                pattern.map_or(Verdict::Unknown, |pattern| name_test(pattern, self.file))
            }
            _ if FIND_PATH_TESTS.contains(&token) => {
                let pattern = self.peek();
                self.at = (self.at + 1).min(self.tokens.len());
                pattern.map_or(Verdict::Unknown, |pattern| path_test(pattern, self.file))
            }
            _ if FIND_REGEX_TESTS.contains(&token) => {
                self.at = (self.at + 1).min(self.tokens.len());
                Verdict::Unknown
            }
            // These actions print names, never content, and are always true.
            "-prune" | "-print" | "-print0" | "-ls" => Verdict::True,
            // Every other test, and the argument of one (`-type f`).
            _ => Verdict::Unknown,
        }
    }
}

/// `-name GLOB` for the credential file `file`: decided by its file name. A
/// bracket, brace or escape in the glob is not read.
fn name_test(glob: &str, file: &str) -> Verdict {
    if glob.contains(['[', '{', '\\']) {
        return Verdict::Unknown;
    }
    let base = file.rsplit('/').next().unwrap_or(file);
    if wildcard_matches(glob.as_bytes(), base.as_bytes()) {
        Verdict::True
    } else {
        Verdict::False
    }
}

/// `-path GLOB` for the credential file `file`, which lies at `ANY/file`. `*`
/// crosses `/` in a path test, so the part after the last `/` must match the
/// end of the file name, or the test is false; and a glob that starts with
/// `*` and matches `/file` matches it under every directory.
fn path_test(glob: &str, file: &str) -> Verdict {
    if glob.contains(['[', '{', '\\']) {
        return Verdict::Unknown;
    }
    let base = file.rsplit('/').next().unwrap_or(file);
    let tail = glob.rsplit('/').next().unwrap_or(glob);
    if tail.is_empty() || !wildcard_matches(format!("*{tail}").as_bytes(), base.as_bytes()) {
        return Verdict::False;
    }
    if glob.starts_with('*') && wildcard_matches(glob.as_bytes(), format!("/{file}").as_bytes()) {
        Verdict::True
    } else {
        Verdict::Unknown
    }
}

/// Whether a `find -exec PROGRAM ARGS` action prints file content that
/// carries no file name. `written` holds `args` as written.
fn exec_prints_content(
    program: &str,
    args: &[String],
    written: &[String],
    metadata_only: &[&str],
) -> bool {
    let base = program.rsplit('/').next().unwrap_or(program);
    if metadata_only.contains(&base) || WRITE_ONLY.contains(&base) || DIGEST_ONLY.contains(&base) {
        return false;
    }
    match base {
        // An in-place edit writes the file back and prints nothing.
        "sed" | "gsed" | "perl" => !args.iter().any(|arg| {
            arg.starts_with("-i") || arg == "--in-place" || arg.starts_with("--in-place=")
        }),
        // `grep -H` names the file on every line, which the redaction
        // anchors on (#7613). Without it grep names the file only when it
        // is handed more than one, and `{} +` may hand it one.
        "grep" | "egrep" | "fgrep" => {
            let parsed = options(written, GREP_VALUE_SHORT, GREP_VALUE_LONG);
            !grep_lists_only(&parsed)
                && (!names_every_line(&parsed, 'h') || grep_reads_null_data(&parsed))
        }
        "rg" => {
            let parsed = options(written, RG_VALUE_SHORT, RG_VALUE_LONG);
            !rg_lists_only(&parsed) && (!names_every_line(&parsed, 'I') || rg_hides_path(written))
        }
        _ => true,
    }
}

/// `-H`/`--with-filename` given last among it and `--no-filename`, whose
/// short form is `no_filename` (`-h` for grep, `-I` for rg).
fn names_every_line(parsed: &[Opt<'_>], no_filename: char) -> bool {
    last_setting(
        parsed,
        |opt| opt.is_short(&['H']) || opt.is_long(&["with-filename"]),
        |opt| opt.is_short(&[no_filename]) || opt.is_long(&["no-filename"]),
    ) == Some(true)
}

/// Whether the file name glob `glob` may match the last path component of a
/// [`CREDENTIAL_FILES`] entry. A bracket, brace or escape is taken to.
fn name_glob_may_match(glob: &str) -> bool {
    let glob = glob.to_lowercase();
    if glob.contains(['[', '{', '\\']) {
        return true;
    }
    CREDENTIAL_FILES.iter().any(|file| {
        let base = file.rsplit('/').next().unwrap_or(file);
        wildcard_matches(glob.as_bytes(), base.as_bytes())
    })
}

#[cfg(test)]
#[path = "credential_search_guard_tests.rs"]
mod tests;
