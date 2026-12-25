//! #882 (hub #6172): refuse agent shell commands whose purpose is to print
//! live cloud credential material.
//!
//! A worker ran cloud CLI commands that print live session credentials, and
//! the provider persisted them in its transcript. AGENTS.md hard rule 4
//! forbids credentials in logs; this guard enforces it at the tool boundary for
//! every managed session, whatever hooks the target repository has: the Claude
//! and Codex `PreToolUse` hook (`boundary_mail_hook`) and the Harness shell
//! tools call [`credential_print_refusal`]. #7300 extends it to
//! package-manager and registry credential files
//! ([`crate::credential_file_guard`]), which also covers the Claude `Read` and
//! `Grep` tools.
//!
//! Like the kill and Python guards it is a guard rail for cooperative agents,
//! not a security boundary: it reads the command text with the shared shell
//! lexer and does not follow scripts, aliases or variables.

/// What a refused command is told.
pub const CREDENTIAL_PRINT_REFUSAL: &str = "rsi refused this command (#882): AGENTS.md hard \
rule 4 (never write credentials into logs or transcripts). It prints live cloud credential \
material (access keys, secret keys, session or access tokens, or a decrypted secret value), and \
every tool result is persisted in the session transcript. Use the profile or role directly \
instead of printing it: run the command you actually need with `--profile <name>` or \
`AWS_PROFILE` (a role profile with `role_arn` and `source_profile` assumes the role for you), \
`gcloud --account` or `az` with the logged-in context. Check identity with `aws sts \
get-caller-identity`, `gcloud auth list` or `az account show`. Never print, export or copy the \
credential. A secret's key names cannot be listed without fetching its value, and a pipeline \
such as `| jq keys` still brings the value into this process, so it is refused too (#7320): ask \
the operator for the key names. Nothing was run.";

use std::path::Path;

use crate::arg_file::ArgFileScope;
use crate::credential_word_diff_scope::PathspecEvidence;
use crate::kill_guard::{
    UNREADABLE_REFUSAL, command_word, marker_refusal, quoted_commands_with_stdin_in,
    reads_stdin_script,
};

/// Shell programs whose `-c` script is checked too.
const SHELLS: &[&str] = &["sh", "bash", "dash", "zsh", "ksh", "fish"];

/// AWS CLI `service operation` pairs whose output is credential material.
const AWS_ALWAYS: &[&[&str]] = &[
    &["configure", "export-credentials"],
    &["sts", "get-session-token"],
    &["sts", "get-federation-token"],
    &["sts", "assume-role"],
    &["sts", "assume-role-with-web-identity"],
    &["sts", "assume-role-with-saml"],
    &["secretsmanager", "get-secret-value"],
    &["secretsmanager", "batch-get-secret-value"],
];

/// AWS CLI parameter reads that print the decrypted value with
/// `--with-decryption`.
const AWS_DECRYPTED: &[&[&str]] = &[
    &["ssm", "get-parameter"],
    &["ssm", "get-parameters"],
    &["ssm", "get-parameters-by-path"],
    &["ssm", "get-parameter-history"],
];

/// `aws configure get <key>` keys that hold a secret.
const AWS_SECRET_KEYS: &[&str] = &["secret_access_key", "session_token"];

/// `gcloud` command paths that print a token or a secret value.
const GCLOUD: &[&[&str]] = &[
    &["auth", "print-access-token"],
    &["auth", "print-identity-token"],
    &["secrets", "versions", "access"],
];

/// `az` command paths that print a token or a secret value.
const AZ: &[&[&str]] = &[
    &["account", "get-access-token"],
    &["keyvault", "secret", "show"],
];

/// Path fragments of credential stores the cloud CLIs keep on disk.
const CREDENTIAL_PATHS: &[&str] = &[
    ".aws/credentials",
    ".aws/cli/cache/",
    ".aws/sso/cache/",
    "gcloud/application_default_credentials.json",
    "gcloud/credentials.db",
    "gcloud/access_tokens.db",
    "gcloud/legacy_credentials/",
    ".azure/msal_token_cache.json",
    ".azure/accesstokens.json",
];

/// Programs that may name a credential file without printing its contents.
const METADATA_ONLY: &[&str] = &[
    "ls", "stat", "test", "[", "[[", "file", "du", "chmod", "chown", "chgrp", "touch", "realpath",
    "readlink", "dirname", "basename", "echo", "printf", "mkdir",
];

/// `Some(reason)` when `command` prints live cloud credential material
/// ([`CREDENTIAL_PRINT_REFUSAL`]) or reads a package-manager or registry
/// credential file (#7300,
/// [`crate::credential_file_guard::CREDENTIAL_FILE_REFUSAL`]); `None`
/// otherwise. Names are matched in lower case; the command keeps its case so
/// an awk, sed, grep or perl option is read as written (`-E` is no `-e`,
/// #7500).
/// #1147: else [`UNREADABLE_REFUSAL`] when a level it follows holds a `$(..)` the lexer cannot read.
#[must_use]
pub fn credential_print_refusal(command: &str) -> Option<&'static str> {
    print_refusal(command, ArgFileScope::Legacy)
}

/// #8612: `cwd` is where `command` runs on this host; without it no pathspec scopes a word diff.
/// #1270: the file of an `xargs -a FILE` is read from `cwd` too; a file it cannot read is unreadable ([`UNREADABLE_REFUSAL`]).
#[must_use]
pub fn credential_print_refusal_in(command: &str, cwd: Option<&Path>) -> Option<&'static str> {
    print_refusal(command, ArgFileScope::At(cwd))
}

fn print_refusal(command: &str, scope: ArgFileScope<'_>) -> Option<&'static str> {
    let _work = crate::arg_file::WorkGuard::begin();
    refusal_in(command, 0, true, false, scope)
        .or_else(|| refusal_in(command, 0, true, true, scope))
        .or_else(|| crate::kill_guard::unreadable_refusal_with(command, scope))
}

#[cfg(test)]
mod input_data_tests {
    #[test]
    fn xargs_receives_here_string_data() {
        assert!(super::credential_print_refusal("xargs cat <<< .npmrc").is_some());
    }
}

/// Nesting levels (`bash -c`, `eval`, run wrappers) the guard follows.
const MAX_DEPTH: usize = 4;

#[cfg(test)]
thread_local! {
    static SCRIPT_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn count_script_visits<R>(f: impl FnOnce() -> R) -> (R, usize) {
    SCRIPT_VISITS.with(|visits| visits.set(0));
    let result = f();
    let count = SCRIPT_VISITS.with(std::cell::Cell::get);
    (result, count)
}

#[derive(Clone, Copy)]
enum StatementTokens<'a> {
    Canonical(&'a [crate::exec_stdin::StmtWord]),
    Secondary,
    Raw,
}

/// `exact` says `script` keeps its written case; a script recovered only in
/// lower case (a wrapper that rewrote its command) is checked with no
/// program-text relaxation.
fn refusal_in(
    script: &str,
    depth: usize,
    exact: bool,
    refuse_unreadable: bool,
    scope: ArgFileScope<'_>,
) -> Option<&'static str> {
    if depth > MAX_DEPTH {
        return depth_limit_refusal(script);
    }
    #[cfg(test)]
    SCRIPT_VISITS.with(|visits| visits.set(visits.get() + 1));
    let quoted = quoted_commands_with_stdin_in(script, scope);
    let commands: Vec<Vec<String>> = quoted.iter().map(|command| command.words.clone()).collect();
    let scope = scope.within(runs_where_called(script, &commands));
    quoted
        .iter()
        .enumerate()
        .filter(|(at, _)| !for_list_is_data(&commands, *at))
        .find_map(|(_, command)| {
            let stmt = command
                .stmt_words
                .as_deref()
                .map_or(StatementTokens::Secondary, StatementTokens::Canonical);
            command_refusal(
                &command.words,
                Some(&command.whole),
                stmt,
                command.stdin.as_deref(),
                depth,
                exact,
                refuse_unreadable,
                scope,
            )
        })
        // #7564: `cat $(echo ~/.npmrc)` reads what the substitution names.
        .or_else(|| {
            crate::credential_file_guard::substitution_commands(script)
                .iter()
                .find_map(|words| {
                    command_refusal(
                        words,
                        None,
                        StatementTokens::Raw,
                        None,
                        depth,
                        exact,
                        refuse_unreadable,
                        scope.nested(),
                    )
                })
        })
        .or_else(|| {
            let mut seen_stdin: std::collections::HashSet<*const ()> =
                std::collections::HashSet::new();
            let inputs: Vec<&str> = quoted
                .iter()
                .filter_map(|command| command.stdin.as_ref())
                .filter(|stdin| seen_stdin.insert(std::sync::Arc::as_ptr(stdin).cast::<()>()))
                .map(AsRef::as_ref)
                .collect();
            crate::credential_file_guard::xargs_reads_credential_file(
                &commands,
                &inputs,
                exact,
                METADATA_ONLY,
            )
        })
        .or_else(|| {
            refuse_unreadable
                .then(|| commands.iter().find_map(|words| marker_refusal(words)))
                .flatten()
        })
}

// #8612: after one of these a command may read another directory, repository or path than its text shows.
fn runs_where_called(script: &str, commands: &[Vec<String>]) -> bool {
    !script.contains(['$', '`']) && !moves_shell_state(commands)
}

// #1270: whether a command of the script changes the directory, or the shell state a later command reads it from.
pub(crate) fn moves_shell_state(commands: &[Vec<String>]) -> bool {
    const MOVES: [&str; 9] = [
        "cd", "pushd", "popd", "export", "source", ".", "declare", "typeset", "eval",
    ];
    commands
        .iter()
        .any(|words| command_word(words).is_some_and(|(program, _)| MOVES.contains(&program)))
}

/// #7694: a `for NAME in WORDS` list is data unless a later command gives `$NAME` to a non-metadata-only program.
fn for_list_is_data(commands: &[Vec<String>], at: usize) -> bool {
    let words = crate::credential_file_guard::lower_case(
        &crate::credential_file_guard::credential_command_words(&commands[at]),
    );
    let [keyword, name, in_word, ..] = words.as_slice() else {
        return false;
    };
    if !matches!(keyword.as_str(), "for" | "select") || in_word != "in" || name.is_empty() {
        return false;
    }
    let plain = format!("${name}");
    let braced = format!("${{{name}");
    commands[at + 1..].iter().all(|later| {
        let later = crate::credential_file_guard::lower_case(
            &crate::credential_file_guard::credential_command_words(later),
        );
        if !later
            .iter()
            .any(|word| word.contains(&plain) || word.contains(&braced))
        {
            return true;
        }
        command_word(&later).is_some_and(|(program, _)| METADATA_ONLY.contains(&program))
    })
}

/// #7356 item 3: past [`MAX_DEPTH`] the guard stops parsing (five nested `sh
/// -c` levels or wrappers, `npx npx npx npx npx cat .npmrc`). It then fails
/// toward refusal: the rest is refused when it still names a cloud credential
/// store, a credential file or a registry secret, and allowed otherwise.
fn depth_limit_refusal(text: &str) -> Option<&'static str> {
    let text = text.to_lowercase();
    if names_cloud_credential_store(&text) {
        Some(CREDENTIAL_PRINT_REFUSAL)
    } else if crate::credential_file_guard::text_names_credential(&text) {
        Some(crate::credential_file_guard::CREDENTIAL_FILE_REFUSAL)
    } else {
        None
    }
}

// #1266: the refusal of one command: its own words and redirections, or the program its stdin gives a shell; either refuses.
#[allow(clippy::too_many_arguments)]
fn command_refusal(
    words: &[String],
    whole_quoted: Option<&[bool]>,
    stmt_words: StatementTokens<'_>,
    stdin: Option<&str>,
    depth: usize,
    exact: bool,
    refuse_unreadable: bool,
    scope: ArgFileScope<'_>,
) -> Option<&'static str> {
    let outer = outer_refusal(
        words,
        whole_quoted,
        stmt_words,
        stdin,
        depth,
        exact,
        refuse_unreadable,
        scope,
    );
    if outer.is_some() || depth > MAX_DEPTH {
        return outer;
    }
    let script = stdin?;
    let program = match stmt_words {
        StatementTokens::Canonical(stmt_words) => {
            let lowered: Vec<crate::exec_stdin::StmtWord> = stmt_words
                .iter()
                .map(|word| crate::exec_stdin::StmtWord {
                    text: word.text.to_lowercase(),
                    literal: word.literal.to_lowercase(),
                    dynamic: word.dynamic,
                })
                .collect();
            let texts: Vec<String> = lowered.iter().map(|word| word.text.clone()).collect();
            crate::kill_guard::stmt_command_index(&lowered, &texts).and_then(|index| {
                let word = lowered[index].text.as_str();
                let program = word.rsplit('/').next().unwrap_or(word);
                crate::kill_guard::reads_stdin_script_words(program, &lowered[index + 1..])
                    .then(|| program.to_string())
            })
        }
        StatementTokens::Secondary => None,
        StatementTokens::Raw => {
            let (written, _) =
                crate::credential_file_guard::credential_command_words_marked(words, None);
            let lowered = crate::credential_file_guard::lower_case(&written);
            command_word(&lowered).and_then(|(program, args)| {
                reads_stdin_script(program, args).then(|| program.to_string())
            })
        }
    };
    let program = program?;
    // #1269: a shell that is fish or zsh reads its stdin script as that shell, like its `-c` script (#1307); #9291: a hidden one defers to the refuse_unreadable pass.
    let Some(script) = crate::kill_guard::shell_faithful_script(&program, script) else {
        return refuse_unreadable.then_some(UNREADABLE_REFUSAL);
    };
    refusal_in(&script, depth + 1, exact, refuse_unreadable, scope.nested())
}

enum ScriptCheck {
    Handled(Option<&'static str>),
    NotScript,
}

// #1270: what the guard walks to find a script run by a command: where it is, and what a nested script may assume.
#[derive(Clone, Copy)]
struct ScriptWalk<'a> {
    depth: usize,
    exact: bool,
    refuse_unreadable: bool,
    scope: ArgFileScope<'a>,
    words: &'a [String],
    stdin: Option<&'a str>,
}

impl ScriptWalk<'_> {
    fn script(self, script: &str) -> Option<&'static str> {
        refusal_in(
            script,
            self.depth + 1,
            self.exact,
            self.refuse_unreadable,
            self.scope.nested(),
        )
    }

    // #1270: `xargs -I{} bash -c {}` runs each input line as the script, so each is read too; #9297: a fish expansion is read as fish, like its `-c` script.
    fn shell(self, program: &str, script: &str, operand: &str) -> Option<&'static str> {
        self.script(script).or_else(|| {
            crate::shell_input::xargs_scripts(self.words, operand, self.stdin).find_map(|text| {
                match text {
                    Ok(text) => match crate::kill_guard::shell_faithful_script(program, &text) {
                        Some(text) => self.script(&text),
                        None => self.refuse_unreadable.then_some(UNREADABLE_REFUSAL),
                    },
                    Err(_) => Some(UNREADABLE_REFUSAL),
                }
            })
        })
    }
}

// #9270: select shell `-c` and `eval` scripts on redirection-stripped statement words so redirections never mask the script operand.
fn stripped_shell_or_eval_refusal(
    stmt_words: &[crate::exec_stdin::StmtWord],
    walk: ScriptWalk<'_>,
) -> ScriptCheck {
    let lower_texts: Vec<String> = stmt_words
        .iter()
        .map(|word| word.text.to_lowercase())
        .collect();
    let Some(index) = crate::kill_guard::stmt_command_index(stmt_words, &lower_texts) else {
        return ScriptCheck::NotScript;
    };
    let word = lower_texts[index].as_str();
    let program = word.rsplit('/').next().unwrap_or(word);
    let args_lower = &lower_texts[index + 1..];
    let args_written = &stmt_words[index + 1..];
    if let Some(at) = shell_script(program, args_lower) {
        let Some(script) =
            crate::kill_guard::shell_faithful_script(program, &args_written[at].text)
        else {
            return ScriptCheck::Handled(walk.refuse_unreadable.then_some(UNREADABLE_REFUSAL));
        };
        return ScriptCheck::Handled(walk.shell(program, &script, &args_written[at].text));
    }
    if program == "eval" {
        let mut parts = args_written
            .iter()
            .map(|word| word.text.as_str())
            .peekable();
        if parts.peek() == Some(&"--") {
            parts.next();
        }
        let joined = parts.collect::<Vec<_>>().join(" ");
        return ScriptCheck::Handled(walk.script(&joined));
    }
    ScriptCheck::NotScript
}

fn raw_shell_or_eval_refusal(
    program: &str,
    args: &[String],
    written_args: &[String],
    walk: ScriptWalk<'_>,
) -> ScriptCheck {
    if let Some(at) = shell_script(program, args) {
        let Some(script) = crate::kill_guard::shell_faithful_script(program, &written_args[at])
        else {
            return ScriptCheck::Handled(walk.refuse_unreadable.then_some(UNREADABLE_REFUSAL));
        };
        return ScriptCheck::Handled(walk.shell(program, &script, &written_args[at]));
    }
    if program == "eval" {
        return ScriptCheck::Handled(walk.script(&written_args.join(" ")));
    }
    ScriptCheck::NotScript
}

/// The refusal for one simple command. `words` are as written when `exact`;
/// every check but the program-text option parse reads them in lower case.
#[allow(clippy::too_many_arguments)]
fn outer_refusal(
    words: &[String],
    whole_quoted: Option<&[bool]>,
    stmt_words: StatementTokens<'_>,
    stdin: Option<&str>,
    depth: usize,
    exact: bool,
    refuse_unreadable: bool,
    scope: ArgFileScope<'_>,
) -> Option<&'static str> {
    if depth > MAX_DEPTH {
        return depth_limit_refusal(&words.join(" "));
    }
    // #7347 W2: `if`, `then`, `do`, ... are never the program.
    let (written, quoted) =
        crate::credential_file_guard::credential_command_words_marked(words, whole_quoted);
    let words = crate::credential_file_guard::lower_case(&written);
    // #1266: an `xargs -a FILE` file is read as its arguments, with or without a command to run.
    if let Some(refusal) = xargs_arg_file_refusal(&words) {
        return Some(refusal);
    }
    let raw = command_word(&words);
    if let Some((_, args)) = raw {
        // #7356: a program word that names a credential file is refused whatever its arguments, so a wrapper mis-parse fails toward refusal.
        if let Some(refusal) = crate::credential_file_guard::program_word_refusal(&words, args) {
            return Some(refusal);
        }
    }
    let walk = ScriptWalk {
        depth,
        exact,
        refuse_unreadable,
        scope,
        words: &written,
        stdin,
    };
    let script_check = match stmt_words {
        StatementTokens::Canonical(stmt_words) => stripped_shell_or_eval_refusal(stmt_words, walk),
        StatementTokens::Secondary => ScriptCheck::NotScript,
        StatementTokens::Raw => match raw {
            Some((program, args)) => {
                let written_args = &written[written.len() - args.len()..];
                raw_shell_or_eval_refusal(program, args, written_args, walk)
            }
            None => ScriptCheck::NotScript,
        },
    };
    if let ScriptCheck::Handled(refusal) = script_check {
        return refusal;
    }
    let (program, args) = raw?;
    let written_args = &written[written.len() - args.len()..];
    let quoted_args = &quoted[quoted.len() - args.len()..];
    if command_prints_credentials(program, args) {
        return Some(CREDENTIAL_PRINT_REFUSAL);
    }
    if crate::credential_file_guard::command_reads_credential_file(
        program,
        args,
        exact.then_some(written_args),
        exact.then_some(quoted_args),
        METADATA_ONLY,
    ) {
        return Some(crate::credential_file_guard::CREDENTIAL_FILE_REFUSAL);
    }
    // #7428: a recursive search that reaches a credential file unnamed is
    // redacted by the path its output carries; one that drops the path is
    // refused.
    if let Some(refusal) = crate::credential_search_guard::recursive_search_refusal(
        program,
        args,
        exact.then_some(written_args),
        METADATA_ONLY,
        scope
            .cwd()
            .filter(|_| exact && words.len() == args.len() + 1)
            .map(|dir| PathspecEvidence {
                dir,
                quoted: quoted_args,
            }),
    ) {
        return Some(refusal);
    }
    // #7347 W1: a package tool's run wrapper (`npx`, `npm exec`, `uv run`,
    // `docker exec`) is exempt itself, but the command it runs is checked.
    // #7356 W1: a mount rename hides the in-container name, so a container
    // command is also checked as written.
    let original = crate::credential_file_guard::unrenamed_container_command(program, args);
    if let Some(refusal) = original.and_then(|original| {
        let (wrapped, exact) = as_written(original, args, written_args, exact);
        command_refusal(
            &wrapped,
            None,
            StatementTokens::Raw,
            stdin,
            depth + 1,
            exact,
            refuse_unreadable,
            scope.nested(),
        )
    }) {
        return Some(refusal);
    }
    let wrapped = crate::credential_file_guard::wrapped_command(program, args)?;
    let (wrapped, exact) = as_written(wrapped, args, written_args, exact);
    command_refusal(
        &wrapped,
        None,
        StatementTokens::Raw,
        stdin,
        depth + 1,
        exact,
        refuse_unreadable,
        scope.nested(),
    )
}

/// A wrapped command (built from the lower-case `args`) as written, and
/// whether it is. A run wrapper hands on a tail of its arguments behind a
/// program word it may trim (`npx pnpm@9`) or a stand-in it may add
/// (`entrypoint`), so that tail is taken from `written_args`. Any other shape
/// (a renamed mount, a `-c` script before other words) stays in lower case
/// and is checked without the #7500 program-text relaxation.
fn as_written(
    wrapped: Vec<String>,
    args: &[String],
    written_args: &[String],
    exact: bool,
) -> (Vec<String>, bool) {
    let Some(tail) = wrapped.len().checked_sub(1) else {
        return (wrapped, false);
    };
    let Some(from) = args.len().checked_sub(tail) else {
        return (wrapped, false);
    };
    if !exact || wrapped[1..] != args[from..] {
        return (wrapped, false);
    }
    let mut written = Vec::with_capacity(wrapped.len());
    written.push(wrapped[0].clone());
    written.extend_from_slice(&written_args[from..]);
    (written, true)
}

// #1266: `xargs -a FILE [cmd]` hands the content of FILE to `cmd` (default `echo`) as arguments, whatever it is.
fn xargs_arg_file_refusal(words: &[String]) -> Option<&'static str> {
    let (program_at, xargs_at) = crate::kill_guard::scan_command(words);
    let words_end = program_at.unwrap_or(words.len());
    xargs_at.iter().enumerate().find_map(|(nth, &at)| {
        let end = xargs_at.get(nth + 1).copied().unwrap_or(words_end);
        crate::shell_input::xargs_options(&words[at + 1..end])
            .arg_files
            .iter()
            .find_map(|file| crate::credential_file_guard::credential_path_refusal(file))
    })
}

/// Whether a (lower-case) path or shell word names a cloud CLI credential
/// store ([`CREDENTIAL_PATHS`]); the Claude `Read`/`Grep` check uses it too.
pub(crate) fn names_cloud_credential_store(arg: &str) -> bool {
    CREDENTIAL_PATHS.iter().any(|path| arg.contains(path))
}

fn command_prints_credentials(program: &str, args: &[String]) -> bool {
    match program {
        "aws" => aws_prints_credentials(args),
        "gcloud" => names_any(args, GCLOUD),
        "az" => names_any(args, AZ),
        "git" => git_prints_credentials(args) || reads_credential_file(program, args),
        "security" => security_prints_secret(args) || reads_credential_file(program, args),
        helper if helper.starts_with("git-credential-") => first_positional(args) == Some("get"),
        _ => reads_credential_file(program, args),
    }
}

/// The index in `args` of the `-c` script of a shell (`bash -c 'x'`, `bash -lc 'x'`).
fn shell_script(program: &str, args: &[String]) -> Option<usize> {
    if !SHELLS.contains(&program) {
        return None;
    }
    let position = args.iter().position(|arg| is_command_flag(arg))?;
    (position + 1 < args.len()).then_some(position + 1)
}

/// `-c`, or a short flag cluster that holds it (`-lc`, `-ec`).
fn is_command_flag(arg: &str) -> bool {
    let Some(flags) = arg.strip_prefix('-') else {
        return false;
    };
    !flags.starts_with('-') && flags.contains('c') && flags.chars().all(|c| c.is_ascii_alphabetic())
}

fn aws_prints_credentials(args: &[String]) -> bool {
    if names_any(args, AWS_ALWAYS) {
        return true;
    }
    if args.iter().any(|arg| is_with_decryption(arg)) && names_any(args, AWS_DECRYPTED) {
        return true;
    }
    configure_get_secret(args)
}

/// `--with-decryption` or its `--with-decryption=VALUE` spelling (the
/// `--no-with-decryption` form is a different flag and is not matched).
fn is_with_decryption(arg: &str) -> bool {
    arg == "--with-decryption" || arg.starts_with("--with-decryption=")
}

/// `git` options whose value is the next word (`git -C dir credential fill`).
const GIT_VALUE_OPTIONS: &[&str] = &[
    "-c",
    "-C",
    "--git-dir",
    "--work-tree",
    "--namespace",
    "--exec-path",
    "--config-env",
    "--super-prefix",
];

/// The first positional word of `args`, if any.
fn first_positional(args: &[String]) -> Option<&str> {
    positional(args).first().copied()
}

/// `git credential fill` and `git credential-<helper> get` print a stored
/// credential. Only the subcommand position counts, so `git grep credential
/// fill` and `git commit -m 'credential fill'` are not matched.
fn git_prints_credentials(args: &[String]) -> bool {
    let mut words = Vec::new();
    let mut remaining = args.iter();
    while let Some(arg) = remaining.next() {
        if GIT_VALUE_OPTIONS.contains(&arg.as_str()) {
            remaining.next();
        } else if !arg.starts_with('-') {
            words.push(arg.as_str());
            if words.len() == 2 {
                break;
            }
        }
    }
    match words.as_slice() {
        ["credential", "fill"] => true,
        [helper, "get"] => helper.starts_with("credential-"),
        _ => false,
    }
}

/// macOS keychain reads that print the secret: `security find-generic-password`
/// and `find-internet-password` with `-w` (print the password) or `-g` (print
/// it to stderr), alone or in a flag cluster (`-ws`). The command names are
/// folded to lower case, so `-G` reads as `-g`: a rare false refusal that
/// names the safe alternative.
fn security_prints_secret(args: &[String]) -> bool {
    matches!(
        first_positional(args),
        Some("find-generic-password" | "find-internet-password")
    ) && args.iter().any(|arg| {
        arg.strip_prefix('-').is_some_and(|flags| {
            !flags.is_empty()
                && flags.chars().all(|c| c.is_ascii_alphabetic())
                && flags.contains(['w', 'g'])
        })
    })
}

/// `aws configure get aws_secret_access_key` (or a profile-qualified key).
fn configure_get_secret(args: &[String]) -> bool {
    let words = positional(args);
    let Some(get) = words
        .windows(2)
        .position(|pair| pair == ["configure", "get"])
    else {
        return false;
    };
    words[get + 2..]
        .iter()
        .any(|key| AWS_SECRET_KEYS.iter().any(|secret| key.contains(secret)))
}

/// Whether the positional words hold one of `paths` in order. Global options
/// and their values may sit between the words (`gcloud --project p auth ...`).
fn names_any(args: &[String], paths: &[&[&str]]) -> bool {
    let words = positional(args);
    paths.iter().any(|path| holds_in_order(&words, path))
}

fn positional(args: &[String]) -> Vec<&str> {
    args.iter()
        .map(String::as_str)
        .filter(|arg| !arg.starts_with('-'))
        .collect()
}

fn holds_in_order(words: &[&str], path: &[&str]) -> bool {
    let mut remaining = words.iter();
    path.iter()
        .all(|wanted| remaining.any(|word| word == wanted))
}

/// `cat ~/.aws/credentials` and the like: any program but a metadata-only one
/// that names a credential store.
fn reads_credential_file(program: &str, args: &[String]) -> bool {
    if METADATA_ONLY.contains(&program) {
        return false;
    }
    args.iter().any(|arg| names_cloud_credential_store(arg))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fish_escaped_quote_cannot_hide_credential_reads() {
        let command = r#"fish -c "grep --label='it\\'s' x ~/.npm* \\'""#;
        let refusal = credential_print_refusal(command);
        assert!(refusal.is_some());
        assert_ne!(refusal, Some(UNREADABLE_REFUSAL));
    }

    #[test]
    fn bash_reads_the_fish_bypass_fixture_as_hidden() {
        let command = r#"bash -c "grep --label='it\\'s' x ~/.npm* \\'""#;
        assert_eq!(credential_print_refusal(command), None);
    }

    #[test]
    fn fish_escaped_quote_in_data_is_allowed() {
        for command in [
            r#"fish -c "printf '%s' 'O\\'Reilly\\'s'""#,
            r#"fish -c "echo hi # it\\'s""#,
            r#"grep -F "O'Reilly" <<< $'O\'Reilly'"#,
        ] {
            assert_eq!(credential_print_refusal(command), None, "{command}");
        }
    }

    #[test]
    fn ansi_c_here_string_names_a_credential_file_decoded() {
        assert!(credential_print_refusal(r"xargs cat <<< $'.np\x6dr\143'").is_some());
    }

    /// Synthetic fixtures only (#882): command text, never credential output.
    const REFUSED: &[&str] = &[
        // AWS credential export and STS credential output.
        "aws configure export-credentials --profile example",
        "aws configure export-credentials --profile example --format env",
        "aws --profile example configure export-credentials",
        "aws sts get-session-token",
        "aws sts get-session-token --duration-seconds 900 --profile example",
        "aws --region us-east-1 sts get-session-token",
        "aws sts assume-role --role-arn arn:aws:iam::123456789012:role/example --role-session-name s",
        "aws sts assume-role-with-web-identity --role-arn arn:aws:iam::123456789012:role/example",
        "aws sts get-federation-token --name example",
        "aws configure get aws_secret_access_key --profile example",
        "aws configure get aws_session_token",
        // Secret and parameter reads with decryption.
        "aws ssm get-parameter --name /example/param --with-decryption",
        "aws ssm get-parameters --names a b --with-decryption --profile example",
        "aws ssm get-parameters-by-path --path /example --with-decryption",
        "aws secretsmanager get-secret-value --secret-id example",
        "aws secretsmanager batch-get-secret-value --secret-id-list example",
        // Other clouds.
        "gcloud auth print-access-token",
        "gcloud --project example auth print-access-token",
        "gcloud auth print-identity-token --account example@example.invalid",
        "gcloud auth application-default print-access-token",
        "gcloud secrets versions access latest --secret example",
        "az account get-access-token",
        "az account get-access-token --resource https://example.invalid",
        "az keyvault secret show --vault-name example --name example",
        // Compounds.
        "cd /tmp && aws configure export-credentials --profile example",
        "ls; aws sts get-session-token",
        "aws sts get-session-token | jq .Credentials",
        "aws secretsmanager get-secret-value --secret-id example --query SecretString --output text | jq keys",
        "aws secretsmanager get-secret-value --secret-id example | jq '.SecretString | fromjson | keys'",
        "echo start || gcloud auth print-access-token",
        "eval \"$(aws configure export-credentials --profile example --format env)\"",
        "export TOKEN=$(az account get-access-token --query accessToken -o tsv)",
        "echo `aws sts get-session-token`",
        "bash -c 'aws configure export-credentials --profile example'",
        "sh -c \"aws sts assume-role --role-arn x --role-session-name s\"",
        "bash -lc 'gcloud auth print-access-token'",
        "eval aws sts get-session-token",
        "(aws sts get-session-token)",
        // Wrappers.
        "env AWS_PROFILE=example aws configure export-credentials",
        "AWS_PROFILE=example aws sts get-session-token",
        "env -u AWS_REGION aws sts get-session-token",
        "sudo aws ssm get-parameter --name /example --with-decryption",
        // #7355: a command after a reserved word is still the program.
        "if true; then aws sts get-session-token; fi",
        "while :; do gcloud auth print-access-token; done",
        "sudo -u example aws secretsmanager get-secret-value --secret-id example",
        "command aws sts get-session-token",
        "timeout 30 aws sts get-session-token",
        "/usr/local/bin/aws sts get-session-token",
        "xargs aws sts get-session-token",
        // Reading a credential file prints it too.
        "cat ~/.aws/credentials",
        "grep secret $HOME/.aws/credentials",
        "head -n 5 /home/example/.aws/credentials",
        "cat ~/.config/gcloud/application_default_credentials.json",
        "cat ~/.aws/sso/cache/example.json",
        "jq . ~/.azure/msal_token_cache.json",
    ];

    /// Ordinary profile and identity commands keep working, and a command
    /// named only as data is not refused.
    const ALLOWED: &[&str] = &[
        "aws sts get-caller-identity",
        "aws sts get-caller-identity --profile example",
        "aws s3 ls --profile p",
        "aws s3 ls s3://example-bucket --profile example",
        "aws ssm get-parameter --name x",
        "aws ssm get-parameter --name x --no-with-decryption",
        "aws ssm describe-parameters",
        "aws secretsmanager list-secrets --profile example",
        "aws secretsmanager describe-secret --secret-id example",
        "aws configure list --profile example",
        "aws configure list-profiles",
        "aws configure get region --profile example",
        "aws sso login --profile example",
        "gcloud auth list",
        "gcloud config list",
        "az account show",
        "az login --identity",
        "echo aws configure export-credentials",
        "echo 'aws configure export-credentials --profile example'",
        "printf '%s\\n' \"gcloud auth print-access-token\"",
        "git log --grep 'aws sts get-session-token'",
        "grep -rn export-credentials infra/aws/modules",
        "rg 'get-session-token|assume-role' docs/",
        "ls -la ~/.aws/",
        "ls ~/.aws/credentials",
        "stat ~/.aws/credentials",
        "test -f ~/.aws/credentials && echo present",
        "cat ~/.aws/config",
        "cat notes/aws/credentials-howto.md",
        "terraform plan -var profile=example",
    ];

    #[test]
    fn credential_printing_commands_are_refused_with_the_rule_and_safe_alternative() {
        for command in REFUSED {
            assert_eq!(
                credential_print_refusal(command),
                Some(CREDENTIAL_PRINT_REFUSAL),
                "{command}"
            );
        }
    }

    #[test]
    fn profile_and_identity_commands_and_mentions_are_allowed() {
        for command in ALLOWED {
            assert_eq!(credential_print_refusal(command), None, "{command}");
        }
    }

    #[test]
    fn the_refusal_names_the_rule_and_the_safe_alternative() {
        for part in [
            "#882",
            "hard rule 4",
            "--profile <name>",
            "aws sts get-caller-identity",
            "Nothing was run.",
        ] {
            assert!(CREDENTIAL_PRINT_REFUSAL.contains(part), "{part}");
        }
    }

    /// #6185 form 1: command names are matched case-insensitively (macOS runs
    /// `AWS` from its case-insensitive filesystem). Plain, compound, wrapped.
    const REFUSED_CASE_FOLDED: &[&str] = &[
        // Plain.
        "AWS sts get-session-token",
        "Aws Configure Export-Credentials --profile example",
        "GCLOUD auth print-access-token",
        "AZ account get-access-token",
        "AWS ssm get-parameter --name /example --WITH-DECRYPTION",
        "CAT ~/.AWS/Credentials",
        "jq . ~/.Azure/accessTokens.JSON",
        // Compound.
        "cd /tmp && AWS sts get-session-token",
        "ls; GCLOUD auth print-access-token",
        "AWS sts get-session-token | jq .Credentials",
        "export TOKEN=$(AZ account get-access-token -o tsv)",
        // Wrapped.
        "ENV AWS_PROFILE=example AWS sts get-session-token",
        "env AWS_PROFILE=example AWS configure export-credentials",
        "SUDO Aws sts assume-role --role-arn x --role-session-name s",
        "TIMEOUT 30 aws sts get-session-token",
        "BASH -c 'AWS sts get-session-token'",
        "bash -c \"GCloud auth print-access-token\"",
        "EVAL aws sts get-session-token",
        "/usr/local/bin/AWS sts get-session-token",
    ];

    /// #6185 form 2: `git credential fill` prints a stored credential.
    const REFUSED_GIT_CREDENTIAL: &[&str] = &[
        // Plain.
        "git credential fill",
        "git -C /tmp credential fill",
        "git -c credential.helper=store credential fill",
        "git credential-osxkeychain get",
        "git-credential-store get",
        "GIT Credential Fill",
        // Compound.
        "printf 'protocol=https\\nhost=example.invalid\\n\\n' | git credential fill",
        "cd /tmp && git credential fill < /tmp/example-request",
        "ls; git credential fill",
        "x=$(git credential fill < /tmp/example-request)",
        // Wrapped.
        "env GIT_TERMINAL_PROMPT=0 git credential fill",
        "GIT_TERMINAL_PROMPT=0 git credential fill",
        "sudo -u example git credential fill",
        "timeout 5 git credential fill",
        "/usr/bin/git credential fill",
        "bash -c 'git credential fill'",
        "sh -c \"echo host=example.invalid | git credential fill\"",
    ];

    /// #6185 form 3: macOS keychain reads that print the secret (`-w`, `-g`).
    const REFUSED_KEYCHAIN: &[&str] = &[
        // Plain.
        "security find-generic-password -s example -w",
        "security find-internet-password -s example.invalid -a example -w",
        "security find-generic-password -a example -s svc -g",
        "security find-generic-password -ws example",
        "security -q find-generic-password -s example -w",
        "security find-generic-password -w -s example",
        "/usr/bin/security find-generic-password -s example -w",
        "SECURITY Find-Generic-Password -s example -w",
        // Compound.
        "cd ~ && security find-generic-password -s example -w",
        "export TOKEN=$(security find-generic-password -s example -w)",
        "security find-internet-password -s example.invalid -w | pbcopy",
        "echo start || security find-generic-password -s example -w",
        // Wrapped.
        "env FOO=1 security find-generic-password -s example -w",
        "sudo -u example security find-internet-password -s example.invalid -w",
        "timeout 5 security find-generic-password -s example -w",
        "bash -c 'security find-generic-password -s example -w'",
        "eval security find-generic-password -s example -w",
    ];

    /// #6185 form 4: `--flag=VALUE` spellings of the credential flags.
    const REFUSED_FLAG_VALUE: &[&str] = &[
        // Plain.
        "aws ssm get-parameter --name x --with-decryption=true",
        "aws ssm get-parameter --with-decryption=1 --name x",
        "aws ssm get-parameters --names a b --with-decryption=TRUE --profile example",
        "aws ssm get-parameters-by-path --path /example --with-decryption=true --recursive",
        "aws --profile=example --region=us-east-1 sts get-session-token",
        "aws configure get --profile=example aws_secret_access_key",
        "gcloud --project=example auth print-access-token",
        "az account get-access-token --resource=https://example.invalid",
        // Compound.
        "cd /tmp && aws ssm get-parameter --name x --with-decryption=true",
        "aws ssm get-parameter --name x --with-decryption=true | jq .Parameter.Value",
        "export V=$(aws ssm get-parameter --name x --with-decryption=true --query Parameter.Value)",
        // Wrapped.
        "env AWS_PROFILE=example aws ssm get-parameter --name x --with-decryption=true",
        "sudo aws ssm get-parameter --name x --with-decryption=true",
        "bash -c 'aws ssm get-parameter --name x --with-decryption=true'",
        "AWS_PROFILE=example aws --profile=other sts get-session-token",
    ];

    /// The new forms do not catch the harmless neighbours.
    const ALLOWED_NEW: &[&str] = &[
        "AWS sts get-caller-identity",
        "AWS s3 ls --profile example",
        "ENV AWS_PROFILE=example aws sts get-caller-identity",
        "LS ~/.AWS/",
        "git credential approve",
        "git credential reject",
        "git credential-osxkeychain store",
        "git config credential.helper store",
        "git log --grep 'credential fill'",
        "git grep credential fill",
        "git commit -m 'credential fill'",
        "echo git credential fill",
        "security find-generic-password -s example",
        "security find-generic-password -s example -a example -l example",
        "security find-identity -v -p codesigning",
        "security list-keychains",
        "security show-keychain-info",
        "echo security find-generic-password -s example -w",
        "grep -rn 'find-generic-password' docs/",
        "aws ssm get-parameter --name x --no-with-decryption",
        "aws ssm get-parameter --name x --profile=example",
        "aws sts get-caller-identity --profile=example --region=us-east-1",
        "aws s3 ls --profile=example",
        "gcloud --project=example auth list",
        "az account show --output=json",
    ];

    fn assert_all_refused(commands: &[&str]) {
        for command in commands {
            assert_eq!(
                credential_print_refusal(command),
                Some(CREDENTIAL_PRINT_REFUSAL),
                "{command}"
            );
        }
    }

    #[test]
    fn case_folded_command_names_are_refused_in_plain_compound_and_wrapped_forms() {
        assert_all_refused(REFUSED_CASE_FOLDED);
    }

    #[test]
    fn git_credential_fill_is_refused_in_plain_compound_and_wrapped_forms() {
        assert_all_refused(REFUSED_GIT_CREDENTIAL);
    }

    #[test]
    fn keychain_secret_reads_are_refused_in_plain_compound_and_wrapped_forms() {
        assert_all_refused(REFUSED_KEYCHAIN);
    }

    #[test]
    fn flag_equals_value_forms_are_refused_in_plain_compound_and_wrapped_forms() {
        assert_all_refused(REFUSED_FLAG_VALUE);
    }

    #[test]
    fn harmless_neighbours_of_the_new_forms_are_allowed() {
        for command in ALLOWED_NEW {
            assert_eq!(credential_print_refusal(command), None, "{command}");
        }
    }

    const ALLOWED_FOR_METADATA: &[&str] = &[
        "for f in .npmrc .yarnrc .netrc .aws/credentials .claude/.credentials.json; do if [ -e \"$f\" ]; then test -r \"$f\" && echo readable; fi; done",
        "for f in ~/.aws/credentials ~/.npmrc; do test -r \"$f\" && echo \"$f readable\"; done",
        "for f in ~/.aws/credentials; do stat \"$f\"; ls -la \"${f}\"; done",
        "bash -c 'for f in .npmrc .aws/credentials; do [ -e \"$f\" ] && echo present; done'",
    ];

    const REFUSED_FOR_READ: &[&str] = &[
        "for f in ~/.aws/credentials; do cat \"$f\"; done",
        "for f in ~/.aws/credentials; do if [ -e \"$f\" ]; then cat \"$f\"; fi; done",
        "for f in ~/.aws/credentials; do test -r \"$f\" && cat \"${f}\"; done",
        "for f in ~/.aws/credentials; do source \"$f\"; done",
        "bash -c 'for f in ~/.aws/credentials; do cat \"$f\"; done'",
    ];

    #[test]
    fn a_for_loop_over_credential_paths_that_only_tests_them_is_allowed() {
        for command in ALLOWED_FOR_METADATA {
            assert_eq!(credential_print_refusal(command), None, "{command}");
        }
    }

    #[test]
    fn a_for_loop_over_credential_paths_that_reads_them_is_refused() {
        for command in REFUSED_FOR_READ {
            assert!(credential_print_refusal(command).is_some(), "{command}");
        }
    }

    /// #1147: Bash runs the `aws` command inside this `$(..)`, which the lexer cannot read.
    const UNREADABLE_SCRIPT: &str = "echo \"$(case a in a) aws sts get-session-token;; esac)\"";

    /// #1147: a level the guard follows that the lexer cannot read is refused, after the guard's own findings.
    #[test]
    fn a_followed_level_the_lexer_cannot_read_is_refused_after_the_guards_own_findings() {
        let t = UNREADABLE_SCRIPT;
        for command in [
            format!("bash -lc '{t}'"),
            format!("eval '{t}'"),
            format!("docker exec c sh -c '{t}'"),
            format!("bash -c '{t}'"),
            format!("sudo -u example bash -ec '{t}'"),
            format!(
                "bash -c \"eval '{}'\"",
                t.replace('"', "\\\"").replace('$', "\\$")
            ),
            t.to_string(),
        ] {
            assert_eq!(
                credential_print_refusal(&command),
                Some(UNREADABLE_REFUSAL),
                "{command}"
            );
        }
        for (command, own) in [
            (
                format!("bash -lc '{t}'; aws sts get-session-token"),
                CREDENTIAL_PRINT_REFUSAL,
            ),
            (
                format!("eval '{t}' && cat ~/.aws/credentials"),
                CREDENTIAL_PRINT_REFUSAL,
            ),
            (
                format!("docker exec c sh -c '{t}' || bash -c 'gcloud auth print-access-token'"),
                CREDENTIAL_PRINT_REFUSAL,
            ),
            (
                format!("eval '{t}'; cat ~/.npmrc"),
                crate::credential_file_guard::CREDENTIAL_FILE_REFUSAL,
            ),
        ] {
            assert_eq!(credential_print_refusal(&command), Some(own), "{command}");
        }
        for command in [
            "bash -lc 'echo ok'",
            "eval 'echo ok'",
            "docker exec c sh -c 'echo ok'",
            "bash -lc 'echo \"$(date)\"'",
        ] {
            assert_eq!(credential_print_refusal(command), None, "{command}");
        }
    }
}
