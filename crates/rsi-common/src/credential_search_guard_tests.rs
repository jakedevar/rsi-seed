//! #7428: the recursive-search refusal, through the whole shell guard
//! (`credential_print_refusal`, which the Claude `PreToolUse` hook, the Codex
//! hook and the Harness `shell`/`exec` tools all call).

use super::*;
use crate::credential_guard::credential_print_refusal;

/// The searches whose output drops the file path are refused.
#[test]
fn recursive_searches_that_drop_the_path_are_refused() {
    for command in [
        "grep -rh password .",
        "grep -Rh password ~",
        "grep -r --no-filename password .",
        "grep -rhn -e token .",
        "rgrep -h token .",
        "egrep -r -h 'pass(word)?' .",
        "grep -H -r -h token .",
        "rg -I password",
        "rg --hidden --no-filename password .",
        "rg -uu --json token",
        "rg --heading token .",
        "rg --heading -N token .",
        "rg --field-match-separator ' ' token .",
        "ag --hidden --nofilename token",
        "ag --ackmate token",
        "ag --group --nonumbers token",
        "git grep -h password",
        "git grep --heading password HEAD",
        "git -C /nonexistent/repo grep -h token",
        "find . -exec cat {} +",
        "find . -type f -exec cat {} \\;",
        "find ~ -type f -exec head -n 50 {} +",
        "find . -type f -exec sh -c 'cat \"$1\"' _ {} \\;",
        "find . -type f -exec grep token {} \\;",
        "find . -path '*/pkg/*' -exec cat {} +",
        // A `--include` glob that matches `credentials.toml`.
        "grep -rh token --include='*.toml' .",
        "cd /nonexistent && grep -rh token .",
        "bash -c 'rg -I token'",
        "echo $(grep -rh token .)",
    ] {
        assert_eq!(
            credential_print_refusal(command),
            Some(RECURSIVE_SEARCH_REFUSAL),
            "{command}"
        );
    }
}

/// Every search whose output keeps the path, every listing and every filter
/// that keeps credential files out runs: the redaction anchors on the path.
#[test]
fn searches_that_keep_the_path_or_list_only_are_allowed() {
    for command in [
        "grep -r foo src/",
        "grep -r TOKEN .",
        "grep -R password .",
        "grep -rn --color=always token .",
        "grep -rHn token .",
        "grep -rh token --include='*.rs' .",
        "grep -rh token --include=*.md src",
        "grep -rhl token .",
        "grep -rhc token .",
        "grep -h token a.txt b.txt",
        "grep -r -e -h .",
        "grep -r -- -h .",
        "rg token",
        "rg --hidden token .",
        "rg -uu token",
        "rg -uuu -n -C2 token .",
        "rg --heading -n token .",
        "rg -N token .",
        "rg -I -l token",
        "rg --json --files",
        "rg -i token",
        "rg -h",
        "ag --hidden token",
        "ag --group token",
        "git grep password",
        "git grep -n password HEAD",
        "git grep --heading -n password",
        "git grep -h -l password",
        "find . -name '*.rs' -exec cat {} +",
        "find src -type f -name '*.md' -exec grep -n TODO {} +",
        "find . -type f -exec wc -l {} +",
        "find . -type f -exec sha256sum {} +",
        "find . -type f -exec ls -la {} +",
        "find . -type f -exec grep -l token {} +",
        "find . -name '*.rs' -exec sed -i 's/a/b/' {} +",
        "find . -type f -exec sed -i 's/a/b/' {} +",
        "find . -path '*/src/*.rs' -exec cat {} +",
        "find . -type f -print",
        "find . -type f -delete",
        "find . -not -name '*.rs' -name '*.md' -exec cat {} +",
    ] {
        assert_eq!(credential_print_refusal(command), None, "{command}");
    }
}

/// A credential file named outright keeps the #7300 refusal, not this one.
#[test]
fn a_named_credential_file_keeps_the_file_refusal() {
    for command in [
        "grep -rh token .npmrc",
        "find .netrc -exec cat {} +",
        // The dotfile glob `.*` names every credential dotfile.
        "find . -name '*.rs' -o -name '.*' -exec cat {} +",
    ] {
        assert_eq!(
            credential_print_refusal(command),
            Some(crate::credential_file_guard::CREDENTIAL_FILE_REFUSAL),
            "{command}"
        );
    }
}

#[test]
fn option_values_are_not_read_as_options() {
    let args: Vec<String> = ["-e", "-h", "-rm", "3", "--include", "*.rs", "x"]
        .iter()
        .map(|word| (*word).to_string())
        .collect();
    let parsed = options(&args, GREP_VALUE_SHORT, GREP_VALUE_LONG);
    assert_eq!(
        parsed,
        [
            Opt::Short('e', Some("-h")),
            Opt::Short('r', None),
            Opt::Short('m', Some("3")),
            Opt::Long("include", Some("*.rs")),
        ]
    );
}

/// #7611 item 4: the `-prune` idiom. The pruned name is the test of one
/// alternative only; the action behind `-o` runs on every other file.
#[test]
fn find_prune_idiom_and_unfiltered_alternatives_are_refused() {
    for command in [
        "find . -name .git -prune -o -type f -exec cat {} +",
        "find . -path ./node_modules -prune -o -type f -exec cat {} +",
        "find . \\( -name .git -o -name node_modules \\) -prune -o -type f -exec cat {} +",
        "find . -name target -prune -o -type f -print -exec head -3 {} \\;",
        "find . -type d -name .git -prune -o -exec cat {} +",
        // The same shape without `-prune`.
        "find . -name '*.rs' -o -type f -exec cat {} +",
        "find . -name '*.rs' -print -o -exec cat {} +",
        // A negated filter selects everything else.
        "find . ! -name '*.rs' -exec cat {} +",
        "find . -not \\( -name '*.rs' -o -name '*.md' \\) -exec cat {} +",
        // An unbalanced group is not what was read.
        "find . \\( -name '*.rs' -exec cat {} +",
    ] {
        assert_eq!(
            credential_print_refusal(command),
            Some(RECURSIVE_SEARCH_REFUSAL),
            "{command}"
        );
    }
    for command in [
        "find . -name .git -prune -o -name '*.rs' -exec cat {} +",
        "find . -name .git -prune -o -type f -print",
        "find . -path ./target -prune -o -type f -name '*.md' -exec head -3 {} \\;",
        "find . \\( -name '*.rs' -o -name '*.md' \\) -exec cat {} +",
        "find . -type f \\( -name '*.rs' -o -name '*.md' \\) -exec cat {} +",
        "find . -name '*.rs' -exec cat {} + -o -name '*.md' -exec cat {} +",
    ] {
        assert_eq!(credential_print_refusal(command), None, "{command}");
    }
}

/// The filters are read for each credential file: a name or glob that matches
/// none of them runs, a glob can exclude one, and `-exec grep -H` names the
/// file on every line (#7613 item 2).
///
/// #7626 B1: a store that names its directory (`.config/gh/hosts.yml`,
/// `.docker/config.json`) is reached from any start directory, a plain
/// relative one included. `find` walks into hidden directories, so a GNU stow
/// tree (`dotfiles/gh/.config/gh/hosts.yml`, the real file behind the home
/// symlink) and a committed `src/app/.docker/config.json` are printed by a
/// glob on the file name alone.
#[test]
fn find_filters_are_read_for_each_credential_file() {
    for command in [
        "find src -name package.json -exec jq . {} \\;",
        "find src -name '*.schema.json' -exec cat {} +",
        "find dotfiles -name '*.yaml' -exec cat {} +",
        "find . -name '*.toml' ! -name 'cred*' -exec cat {} +",
        "find . -name '*.conf' -not -name 'pip.*' -exec cat {} +",
        "find . -type f -not -path '*/pip/*' -name '*.rs' -exec cat {} +",
        "find . -type f -not -path '*/.docker/*' -name '*.rs' -exec cat {} +",
        "find . -type f -exec grep -H foo {} +",
        "find . -type f -exec grep -Hn -A1 foo {} \\;",
        "find . -type f -exec grep --with-filename -I foo {} +",
        "find . -type f -exec rg -H foo {} \\;",
    ] {
        assert_eq!(credential_print_refusal(command), None, "{command}");
    }
    for command in [
        // #7626 B1: the stow tree and the committed docker config.
        "find dotfiles -name '*.yml' -exec cat {} +",
        "find dotfiles -type f -name 'hosts.*' -exec cat {} +",
        "find src -name '*.json' -exec cat {} +",
        "find src -name '*.json' -exec jq . {} \\;",
        "find src/app -name 'config.*' -exec cat {} +",
        "find crates/rsid ./docs -name '*.xml' -exec cat {} +",
        "find ./docs -name '*.properties' -exec cat {} +",
        "find src -name '*.yml' -exec cat {} +",
        // The same from the working directory, a home directory or an
        // absolute path.
        "find . -name '*.json' -exec cat {} +",
        "find -name '*.json' -exec cat {} +",
        "find ~ -name '*.json' -exec jq . {} \\;",
        "find /home/u -name '*.yml' -exec cat {} +",
        "find $HOME -name '*.xml' -exec cat {} +",
        "find src ../.. -name '*.json' -exec cat {} +",
        "find .docker -name '*.json' -exec cat {} +",
        "find x/.config -name '*.yml' -exec cat {} +",
        "find src -path '*/.docker/*' -name '*.json' -exec cat {} +",
        "find ~ -path '*/.config/*/hosts.yml' -exec cat {} +",
        "find src -regex '.*json' -exec cat {} +",
        // A bare credential name lies in any directory.
        "find src -name '*.toml' -exec cat {} +",
        "find src -name '*.conf' -exec cat {} +",
        "find src -name '*.ini' -exec cat {} +",
        "find . -name '*.toml' ! -name Cargo.toml -exec cat {} +",
        // Without `-H` grep names the file only when handed several.
        "find . -type f -exec grep foo {} +",
        "find . -type f -exec grep -n foo {} +",
        "find . -type f -exec grep -H -h foo {} +",
        "find . -type f -exec rg foo {} \\;",
        "find . -type f -exec rg -H --json foo {} \\;",
    ] {
        assert_eq!(
            credential_print_refusal(command),
            Some(RECURSIVE_SEARCH_REFUSAL),
            "{command}"
        );
    }
}

/// #7611 item 5: `rg --path-separator X` prints `.X.netrc:`, which names no
/// credential file.
#[test]
fn rg_path_separator_other_than_a_slash_is_refused() {
    for command in [
        "rg --path-separator X token .",
        "rg --hidden --path-separator=: token",
        "rg -uu --path-separator - token .",
    ] {
        assert_eq!(
            credential_print_refusal(command),
            Some(RECURSIVE_SEARCH_REFUSAL),
            "{command}"
        );
    }
    for command in [
        "rg --path-separator / token .",
        "rg --path-separator='\\' token .",
        "rg --path-separator X -l token .",
    ] {
        assert_eq!(credential_print_refusal(command), None, "{command}");
    }
}

/// #7598: a diff prefix with a word character, quote or control character
/// stands between the line start and a registry key, where the patterns read
/// past blanks and punctuation only.
#[test]
fn git_diff_prefixes_the_redaction_cannot_read_past_are_refused() {
    for command in [
        "git log -p --line-prefix=x",
        "git log -p --line-prefix 'ab '",
        "git diff --output-indicator-new=a",
        "git diff --output-indicator-old=_ HEAD~1",
        "git show --output-indicator-context=0 HEAD",
        "git -C /nonexistent/repo log -p --line-pre=x",
        "git log -p --line-prefix=\"'\"",
        "git diff --output-indicator-n=N",
    ] {
        assert_eq!(
            credential_print_refusal(command),
            Some(DIFF_PREFIX_REFUSAL),
            "{command}"
        );
    }
    for command in [
        "git log --graph -p",
        "git log -p --line-prefix=:",
        "git log -p --line-prefix='| '",
        "git diff --output-indicator-new='>' --output-indicator-old='<'",
        "git diff --word-diff=porcelain",
        "git diff --output=changes.patch",
        "git log -p -- --line-prefix=x",
        "git commit -m 'explain --line-prefix=x'",
    ] {
        assert_eq!(credential_print_refusal(command), None, "{command}");
    }
}

/// An exclusion that spells a credential file name, or the dotfile glob, is
/// still a named file to the #7300 guard, which cannot tell it from a
/// selection.
#[test]
fn a_named_exclusion_keeps_the_file_refusal() {
    for command in [
        "find . -name '*.toml' ! -name credentials.toml -exec cat {} +",
        "find . -type f -not -path '*/.*' -name '*.yml' -exec cat {} +",
    ] {
        assert_eq!(
            credential_print_refusal(command),
            Some(crate::credential_file_guard::CREDENTIAL_FILE_REFUSAL),
            "{command}"
        );
    }
}

#[test]
fn unscoped_word_diffs_without_marker_columns_are_refused() {
    for command in [
        "git diff --word-diff",
        "git diff --word-diff=plain HEAD~1",
        "git show --word-diff=color HEAD",
        "git log -p --color-words",
        "git log -p --color-words=.",
        "git log -p --word-diff-regex=.",
        "git log -p --word-di",
        "git log -p --word-diff=porcelain --color-words",
        "git log -p --word-diff=none --word-diff-regex=.",
        "git diff --word-diff -- .",
        "git diff --word-diff -- src",
        "git diff --word-diff -- '*.json'",
        "git diff --word-diff -- ':!notes.md'",
        "git diff --word-diff -- notes.md src/",
        "git diff --word-diff HEAD notes.md",
        "git -C /nonexistent/repo diff --word-diff",
        "bash -c 'git diff --color-words'",
    ] {
        assert_eq!(
            credential_print_refusal(command),
            Some(WORD_DIFF_REFUSAL),
            "{command}"
        );
    }
}

#[test]
fn marked_word_diffs_are_allowed() {
    for command in [
        "git diff --word-diff=porcelain",
        "git log -p --word-diff=porcelain --word-diff-regex=.",
        "git log -p --color-words --word-diff=porcelain",
        "git diff --word-diff=none",
    ] {
        assert_eq!(credential_print_refusal(command), None, "{command}");
    }
}

#[test]
fn the_value_of_a_git_search_option_is_not_a_diff_flag() {
    for command in [
        "git log --grep --word-diff",
        "git log --oneline --grep --color-words",
        "git log -p --author --word-diff",
        "git log -p -S --word-diff",
        "git show -G --color-words HEAD",
        "git log --grep --line-prefix=x",
        "git log --all --committer --word-diff-regex=.",
        "git log -1 --oneline --simplify-merges --grep --word-diff",
        "git log --topo-order --boundary --grep --color-words",
    ] {
        assert_eq!(credential_print_refusal(command), None, "{command}");
    }
    for command in [
        "git log -p --grep=fix --word-diff",
        "git log -p --grep fix --word-diff",
        "git log -p --author --grep --word-diff",
        "git log -p --encoding --grep --word-diff",
        "git log -p --src-pre --grep --word-diff",
        "git log -p -s --word-diff",
        "git log -p -Sneedle --word-diff",
        "git format-patch --to --grep --word-diff -1",
    ] {
        assert_eq!(
            credential_print_refusal(command),
            Some(WORD_DIFF_REFUSAL),
            "{command}"
        );
    }
}

#[test]
fn null_data_searches_that_reach_credential_files_are_refused() {
    for command in [
        "grep -r -z machine .",
        "grep -rzn machine .",
        "grep -R --null-data machine .",
        "grep -r --null-d machine .",
        "grep -rHz machine --include='*' .",
        "egrep -d recurse -z machine .",
        "rgrep -z machine .",
        "rg --null-data machine",
        "rg -uu -n --null-data machine .",
        "find . -type f -exec grep -H -z machine {} +",
        r"find . -type f -exec grep -Hz machine {} \;",
        "find . -type f -exec grep --with-filename --null-data machine {} +",
        "find . -type f -exec rg -H --null-data machine {} +",
    ] {
        assert_eq!(
            credential_print_refusal(command),
            Some(RECURSIVE_SEARCH_REFUSAL),
            "{command}"
        );
    }
    for command in [
        "grep -rZ machine .",
        "grep -r --null machine .",
        "grep -rzl machine .",
        "grep -rz machine --include='*.rs' .",
        "grep -z machine notes.txt",
        "grep -r -e -z .",
        "rg -z machine",
        "rg -0 machine",
        "rg --null-data -l machine",
        "git grep -z machine",
        "find . -type f -exec grep -H -Z machine {} +",
        "find . -name '*.rs' -exec grep -Hz machine {} +",
    ] {
        assert_eq!(credential_print_refusal(command), None, "{command}");
    }
}

#[test]
fn find_exec_ends_at_a_plus_only_where_find_ends_it() {
    for command in [
        "find . -type f -exec grep -H x + -h {} +",
        "find . -type f -execdir grep -H x + --no-filename {} +",
        r"find . -type f -exec grep -H x + -h {} \;",
        r"find . -type f -ok grep -H x {} + -h {} \;",
        r"find . -type f -okdir grep -H x {} + -h {} \;",
    ] {
        assert_eq!(
            credential_print_refusal(command),
            Some(RECURSIVE_SEARCH_REFUSAL),
            "{command}"
        );
    }
    for command in [
        "find . -type f -exec grep -H x + {} +",
        r"find . -type f -exec grep -H + {} \;",
        "find . -type f -exec grep -H x {} + -print",
    ] {
        assert_eq!(credential_print_refusal(command), None, "{command}");
    }
}

#[test]
fn null_data_searches_of_explicit_stdin_are_allowed() {
    for command in [
        "rg --null-data needle -",
        r"printf 'a\0b\0' | rg --null-data needle -",
        "rg -n --null-data -e needle -",
        "rg --null-data -- needle -",
        "rg --null-data needle - 2>/dev/null",
        "rg --null-data needle - > hits.txt",
        "grep -rz needle -",
        "grep -r --null-data --regexp=needle -",
    ] {
        assert_eq!(credential_print_refusal(command), None, "{command}");
    }
    for command in [
        "rg --null-data -",
        "rg --null-data -f -",
        "rg --null-data needle - .",
        "rg --null-data -e needle . -",
        "rg --null-data needle - 2>/dev/null .",
        "rg --null-data '>x' . -",
        "grep -rz needle - .",
        "grep -rz -e needle . -",
        "grep -rz --regex=needle . -",
        "grep -rzh needle - .",
    ] {
        assert_eq!(
            credential_print_refusal(command),
            Some(RECURSIVE_SEARCH_REFUSAL),
            "{command}"
        );
    }
}
