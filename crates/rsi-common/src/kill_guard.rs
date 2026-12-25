//! #1227: refuse agent shell commands that signal processes by name or
//! pattern.
//!
//! On 2026-10-05 an agent ran `pkill -f "run-rsid-test-shards.sh shard"` to
//! stop its own test run. The pattern also matched another worker's detached
//! `systemd-run` test unit and the manager's lander shard, and SIGTERM killed
//! all three in the same second. `pkill`, `killall`, `kill -1` and a `kill`
//! fed by `pgrep` reach every process this user owns. Every agent shares that
//! user, so these commands are refused before they run: the Claude
//! `PreToolUse` hook and the Harness shell tools both call
//! [`broad_kill_refusal`].
//!
//! It is a guard rail for cooperative agents, not a security boundary: it
//! reads the command text with a small shell lexer and does not follow
//! scripts, aliases or variables.
//!
//! #1137: where the shared lexer cannot read a `$(..)` this guard refuses the command ([`UNREADABLE_REFUSAL`]).
//! #1144: a caller that skips this guard checks [`unreadable_refusal`] before it runs any other guard.
//! #1147: the credential guard refuses it too, at every level it follows (`eval`, run wrappers).
//! #1152: this guard follows `eval` too, so its kill and unreadable verdicts reach the script `eval` runs.

use crate::arg_file::ArgFileScope;
use crate::exec_stdin::{StatementToken, StmtWord};
use crate::fish_script::FishReading;
use crate::zsh_script::ZshReading;
use std::borrow::Cow;
use std::path::Path;
use std::sync::Arc;

/// What a refused command is told.
pub const BROAD_KILL_REFUSAL: &str = "rsi refused this command (#1227): \
`pkill`, `killall`, `kill -1` and a `kill` fed by `pgrep` signal every process \
whose name matches, and every agent, test unit and lander runs as the same user, \
so the command can kill other agents' work. Signal only what you started: kill \
the exact PID you launched (`$!`, or one PID read from `pgrep -af` and checked), \
or stop your own unit with `systemctl --user stop <your-unit>`. A \
`systemctl stop`/`kill`/`restart` with a glob (`seed-job-*`) or an `rsi*.slice` stops \
every agent's job units and is refused too (#2121).";

/// What a command is told whose `$(..)` the lexer cannot read (#1137). The
/// guards would otherwise pass what they did not see.
pub const UNREADABLE_REFUSAL: &str = "rsi refused this command (#1137): the \
command guards cannot tell what it runs. A `$(..)` in it has no closing `)` \
that they can find, or a `${ ..; }` occurs where Bash versions read it differently, or a fish \
script has an escaped single quote that hides code from them, or a quote is left open. A `$(..)` \
may also \
nest more than 32 deep, open a heredoc whose body would \
begin behind its closing `)` (Bash versions read that differently), or sit in \
double quotes or a heredoc and hold a `case`, whose pattern `)` reads as the \
closing one. A backtick outside single quotes (a JavaScript template literal in \
a `node -e \"..\"` script, say) opens a substitution of its own that they read \
the same way. Close each `$(..)` on a line behind the end line of any heredoc \
inside it, keep `case` out of a quoted `$(..)` (assign its output to a variable \
first), or run the inner commands as separate steps. Put a script that holds \
backticks in a file and run it (`node file.js`), or keep it inside single quotes.";

/// The program word of the command the lexer puts out where it could not
/// read a `$(..)` ([`UNREADABLE_REFUSAL`]). No word of a command holds a NUL.
const UNREADABLE: &str = "\0unreadable";

/// #1268: what a command is told whose bare `exec` takes input (hub #8628 slice 2).
pub const BARE_EXEC_INPUT_REFUSAL: &str = "rsi refused this command (#1268): a bare exec that redirects stdin or opens a read descriptor is not supported in agent shell commands; pass input with a pipe, a here-string on the reader itself, or a file argument";

// #1268: the program word of the command the lexer puts out for such a bare `exec`.
pub(crate) const BARE_EXEC_INPUT: &str = "\0bare-exec-input";

/// Shell programs whose `-c` script is checked too.
const SHELLS: &[&str] = &["sh", "bash", "dash", "zsh", "ksh", "fish"];
/// Programs that run the rest of the line as a command.
const PASS_THROUGH: &[&str] = &[
    "sudo", "doas", "env", "command", "exec", "nohup", "setsid", "time", "nice", "ionice",
    "timeout", "xargs", "chrt", "taskset", "stdbuf", "builtin", "!",
];
/// Programs that signal processes chosen by name or pattern.
const PATTERN_KILLERS: &[&str] = &["pkill", "killall", "killall5"];

/// `Some(reason)` when `command` signals processes by name or pattern, or
/// every process (`kill -1`), or holds a `$(..)` the lexer cannot read
/// ([`UNREADABLE_REFUSAL`]); `None` otherwise.
#[must_use]
pub fn broad_kill_refusal(command: &str) -> Option<&'static str> {
    let _work = crate::arg_file::WorkGuard::begin();
    refusal(command, 0, ArgFileScope::Legacy)
}

/// #1270: [`broad_kill_refusal`] that also reads the file of an `xargs -a FILE` in `command`, which runs in `cwd`; a file it cannot read is unreadable ([`UNREADABLE_REFUSAL`]).
#[must_use]
pub fn broad_kill_refusal_in(command: &str, cwd: Option<&Path>) -> Option<&'static str> {
    let _work = crate::arg_file::WorkGuard::begin();
    refusal(command, 0, ArgFileScope::At(cwd))
}

/// #1144: the unreadable half of [`broad_kill_refusal`] alone, for a caller that runs guards without the kill guard.
#[must_use]
pub fn unreadable_refusal(command: &str) -> Option<&'static str> {
    let _work = crate::arg_file::WorkGuard::begin();
    unreadable_marker(command, 0, ArgFileScope::Legacy)
}

/// #1270: [`unreadable_refusal`] that also reads the file of an `xargs -a FILE` in `command`, which runs in `cwd`.
#[must_use]
pub fn unreadable_refusal_in(command: &str, cwd: Option<&Path>) -> Option<&'static str> {
    let _work = crate::arg_file::WorkGuard::begin();
    unreadable_marker(command, 0, ArgFileScope::At(cwd))
}

pub(crate) fn unreadable_refusal_with(
    command: &str,
    scope: ArgFileScope<'_>,
) -> Option<&'static str> {
    unreadable_marker(command, 0, scope)
}

/// #1147: whether `words` is the command the lexer puts out where it could not read a `$(..)`.
pub(crate) fn is_unreadable(words: &[String]) -> bool {
    matches!(words, [word] if word == UNREADABLE)
}

// #1268: the refusal for `words` when it is the unreadable marker or the one a bare `exec` that takes input puts out.
pub(crate) fn marker_refusal(words: &[String]) -> Option<&'static str> {
    match words {
        [word] => program_marker(word),
        _ => None,
    }
}

fn program_marker(program: &str) -> Option<&'static str> {
    match program {
        UNREADABLE => Some(UNREADABLE_REFUSAL),
        BARE_EXEC_INPUT => Some(BARE_EXEC_INPUT_REFUSAL),
        _ => None,
    }
}

/// Shell `-c` scripts nested deeper than this are not followed.
const MAX_SCRIPT_DEPTH: usize = 4;

/// #1147: the script of a shell's `-c` or of a cluster that holds it (`-lc`), read like every other guard reads it.
/// #1152: `eval` runs its arguments joined by spaces as a script, as the credential and custody guards read it.
/// #1266: a shell with no `-c` script and no script file runs its standard input, and so does `source /dev/stdin`.
// #9270: inner script detection uses lex-time redirection-stripped statement words once per statement so redirections never mask `-c`, `eval`, options, or operands.
fn inner_script_for(command: &StdinCommand) -> Option<(&str, Cow<'_, str>)> {
    let stmt_words = command.stmt_words.as_deref()?;
    let texts: Vec<String> = stmt_words.iter().map(|word| word.text.clone()).collect();
    let index = stmt_command_index(stmt_words, &texts)?;
    let word = stmt_words[index].text.as_str();
    let program = word.rsplit('/').next().unwrap_or(word);
    let arg_texts = &texts[index + 1..];
    if program == "eval" {
        let script = match arg_texts {
            [terminator, rest @ ..] if terminator == "--" => rest,
            _ => arg_texts,
        };
        return Some((program, Cow::Owned(script.join(" "))));
    }
    if SHELLS.contains(&program)
        && let Some(script) = crate::custody_scan::shell_script(program, arg_texts)
    {
        return Some((program, Cow::Owned(script.to_string())));
    }
    let stdin = command.stdin.as_deref()?;
    reads_stdin_script_words(program, &stmt_words[index + 1..])
        .then_some((program, Cow::Borrowed(stdin)))
}

/// #1266: whether the shell `program` with `args` reads its script from standard input: `bash`, `bash -s`, `bash -`, `bash /dev/stdin`, `source /dev/stdin`. A script file operand takes the place of stdin unless `-s` is given.
// #9270: strips raw redirections before option parsing for wrapped commands without lex-time tokens.
pub(crate) fn reads_stdin_script(program: &str, args: &[String]) -> bool {
    let stripped: Vec<StmtWord> = crate::exec_stdin::strip_raw_redirections(args)
        .into_iter()
        .map(StmtWord::plain)
        .collect();
    reads_stdin_script_words(program, &stripped)
}

// #9270: option and operand parsing on already redirection-stripped statement words.
pub(crate) fn reads_stdin_script_words(program: &str, args: &[StmtWord]) -> bool {
    if matches!(program, "source" | ".") {
        let mut remaining = args.iter();
        while let Some(arg) = remaining.next() {
            if !arg.dynamic && arg.text == "--" {
                return remaining.next().is_some_and(|operand| {
                    operand.dynamic || crate::shell_input::is_stdin_path(&operand.text)
                });
            }
            if !arg.dynamic && arg.text.len() > 1 && arg.text.starts_with('-') {
                continue;
            }
            if arg.dynamic && arg.literal.is_empty() {
                continue;
            }
            return arg.dynamic || crate::shell_input::is_stdin_path(&arg.text);
        }
        return false;
    }
    let texts: Vec<String> = args.iter().map(|word| word.text.clone()).collect();
    if !SHELLS.contains(&program) || crate::custody_scan::shell_script(program, &texts).is_some() {
        return false;
    }
    let mut reads = false;
    let mut remaining = args.iter();
    while let Some(arg) = remaining.next() {
        if arg.dynamic && arg.literal.is_empty() {
            continue;
        }
        if !arg.dynamic {
            match arg.text.as_str() {
                "-" => return true,
                "--" => {
                    return reads
                        || remaining.next().is_none_or(|operand| {
                            operand.dynamic || crate::shell_input::is_stdin_path(&operand.text)
                        });
                }
                "--rcfile" | "--init-file" => {
                    remaining.next();
                    continue;
                }
                long if long.starts_with("--") => continue,
                cluster if cluster.len() > 1 && cluster.starts_with(['-', '+']) => {
                    for flag in cluster[1..].chars() {
                        match flag {
                            's' if cluster.starts_with('-') => reads = true,
                            'o' | 'O' => {
                                remaining.next();
                            }
                            _ => {}
                        }
                    }
                    continue;
                }
                operand => return reads || crate::shell_input::is_stdin_path(operand),
            }
        }
        if arg.literal.starts_with(['-', '+']) {
            continue;
        }
        return reads || crate::shell_input::is_stdin_path(&arg.text);
    }
    true
}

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

/// Whether `script`, or a shell `-c` script inside it, holds the
/// [`unreadable`] command. It follows the scripts [`refusal`] follows.
// #1268: the same walk finds the bare-exec marker, and the refusal it earns is the one returned.
fn unreadable_marker(script: &str, depth: usize, scope: ArgFileScope<'_>) -> Option<&'static str> {
    if depth > MAX_SCRIPT_DEPTH {
        return None;
    }
    #[cfg(test)]
    SCRIPT_VISITS.with(|visits| visits.set(visits.get() + 1));
    commands_with_stdin(script, scope)
        .iter()
        .find_map(|command| {
            if let Some((program, _)) = command_word(&command.words)
                && let Some(refusal) = program_marker(program)
            {
                return Some(refusal);
            }
            let (program, inner) = inner_script_for(command)?;
            match shell_faithful_script(program, &inner) {
                None => Some(UNREADABLE_REFUSAL),
                Some(script) => unreadable_marker(&script, depth + 1, scope.nested()),
            }
        })
}

/// #1152: whether one shell, the `eval` scripts it runs included, runs a `pgrep` (or `pidof`) and a `kill`.
#[derive(Default)]
struct KillFeed {
    pgrep: bool,
    kill: bool,
}

/// Why `script`, or a shell `-c` script inside it, is refused.
fn refusal(script: &str, depth: usize, scope: ArgFileScope<'_>) -> Option<&'static str> {
    let mut feed = KillFeed::default();
    if let Some(reason) = shell_refusal(script, depth, scope, &mut feed) {
        return Some(reason);
    }
    // `kill $(pgrep -f X)` and `pgrep -f X | xargs kill` are `pkill -f X`.
    (feed.pgrep && feed.kill).then_some(BROAD_KILL_REFUSAL)
}

/// #1152: the refusal of the commands of one shell; the `pgrep` and `kill` it runs are noted in `feed`.
fn shell_refusal(
    script: &str,
    depth: usize,
    scope: ArgFileScope<'_>,
    feed: &mut KillFeed,
) -> Option<&'static str> {
    if depth > MAX_SCRIPT_DEPTH {
        return None;
    }
    #[cfg(test)]
    SCRIPT_VISITS.with(|visits| visits.set(visits.get() + 1));
    for command in &commands_with_stdin(script, scope) {
        if let Some((program, args)) = command_word(&command.words) {
            let stdin = command.stdin.as_deref();
            if let Some(refusal) = program_marker(program) {
                return Some(refusal);
            }
            if PATTERN_KILLERS.contains(&program) {
                return Some(BROAD_KILL_REFUSAL);
            }
            if let Some(reason) = inner_refusal_for(command, depth, scope, feed) {
                return Some(reason);
            }
            if let Some(reason) =
                xargs_script_refusal(&command.words, program, args, stdin, depth, scope)
            {
                return Some(reason);
            }
            // #1270: only these two programs read their fed arguments, so no other one has them built.
            let fed = if matches!(program, "kill" | "systemctl") {
                let Some(fed) = fed_arguments(&command.words, args, stdin) else {
                    return Some(UNREADABLE_REFUSAL);
                };
                fed
            } else {
                Vec::new()
            };
            if program == "systemctl" && fed.iter().any(|args| stops_unit_glob(args)) {
                return Some(BROAD_KILL_REFUSAL);
            }
            match program {
                "pgrep" | "pidof" => feed.pgrep = true,
                "kill" if fed.iter().any(|args| kills_every_process(args)) => {
                    return Some(BROAD_KILL_REFUSAL);
                }
                "kill" if fed.iter().all(|args| is_liveness_probe(args)) => {}
                "kill" => feed.kill = true,
                _ => {}
            }
        } else if let Some(reason) = inner_refusal_for(command, depth, scope, feed) {
            return Some(reason);
        }
    }
    None
}

// #1270: a shell `xargs -I` runs a `-c` script that holds the replace string runs each input line as that script.
fn xargs_script_refusal(
    words: &[String],
    program: &str,
    args: &[String],
    stdin: Option<&str>,
    depth: usize,
    scope: ArgFileScope<'_>,
) -> Option<&'static str> {
    if !SHELLS.contains(&program) {
        return None;
    }
    let script = crate::custody_scan::shell_script(program, args)?;
    crate::shell_input::xargs_scripts(words, script, stdin).find_map(|replaced| {
        let Ok(replaced) = replaced else {
            return Some(UNREADABLE_REFUSAL);
        };
        match shell_faithful_script(program, &replaced) {
            None => Some(UNREADABLE_REFUSAL),
            Some(script) => refusal(&script, depth + 1, scope.nested()),
        }
    })
}

/// #1266: the argument lists `program` runs with. Run by `xargs`, its input items are arguments too (`xargs kill -9 <<< -1` is `kill -9 -1`): after the written ones, or each in place of the `-I` replace string. Else the written ones.
/// #1270: `None` when building them goes past the work budget.
fn fed_arguments(
    words: &[String],
    args: &[String],
    stdin: Option<&str>,
) -> Option<Vec<Vec<String>>> {
    let Some(xargs_at) = words
        .len()
        .checked_sub(args.len() + 1)
        .and_then(|program_at| {
            words[..program_at]
                .iter()
                .rposition(|word| word.rsplit('/').next() == Some("xargs"))
        })
    else {
        return Some(vec![args.to_vec()]);
    };
    let Some(text) = stdin else {
        return Some(vec![args.to_vec()]);
    };
    let items = crate::shell_input::xargs_items(text);
    let options = crate::shell_input::xargs_options(&words[xargs_at + 1..]);
    let Some(replace) = options.replace.filter(|replace| !replace.is_empty()) else {
        let mut fed = args.to_vec();
        fed.extend(items);
        return Some(vec![fed]);
    };
    // #9277: each expansion costs its list and arguments (a fixed overhead per string, so empty ones count) and the item once per occurrence of the replace string.
    let overhead = args
        .iter()
        .fold(32usize, |sum, arg| sum.saturating_add(arg.len() + 32));
    let hits: usize = args
        .iter()
        .map(|arg| arg.matches(replace.as_str()).count())
        .fold(0, usize::saturating_add);
    let mut lists: Vec<Vec<String>> = Vec::new();
    for item in &items {
        let cost = overhead.saturating_add(hits.saturating_mul(item.len()));
        if !crate::arg_file::spend(cost) {
            return None;
        }
        lists.push(args.iter().map(|arg| arg.replace(&replace, item)).collect());
    }
    lists.push(args.to_vec());
    Some(lists)
}

/// #1152: an `eval` script runs in the shell that reads it and shares its `feed`; a `-c` script is a shell of its own.
/// #1266: so does a `source /dev/stdin` script.
fn inner_refusal_for(
    command: &StdinCommand,
    depth: usize,
    scope: ArgFileScope<'_>,
    feed: &mut KillFeed,
) -> Option<&'static str> {
    let (program, inner) = inner_script_for(command)?;
    let Some(inner) = shell_faithful_script(program, &inner) else {
        return Some(UNREADABLE_REFUSAL);
    };
    if matches!(program, "eval" | "source" | ".") {
        return shell_refusal(&inner, depth + 1, scope.nested(), feed);
    }
    refusal(&inner, depth + 1, scope.nested())
}

pub(crate) fn shell_faithful_script<'a>(program: &str, script: &'a str) -> Option<Cow<'a, str>> {
    if program == "zsh" {
        return match crate::zsh_script::reading(script) {
            ZshReading::AsWritten => Some(Cow::Borrowed(script)),
            ZshReading::Hides => None,
        };
    }
    if program != "fish" {
        return Some(Cow::Borrowed(script));
    }
    match crate::fish_script::reading(script) {
        FishReading::AsWritten => Some(Cow::Borrowed(script)),
        FishReading::Rewritten(text) => Some(Cow::Owned(text)),
        FishReading::Hides => None,
    }
}

/// #2121: `systemctl stop|kill|restart` of a glob (`seed-job-*`) or an rsi
/// slice reaches every agent's job unit. On 2026-10-13 three concurrent
/// `scoped_test` units stopped in one millisecond with no daemon stop logged.
/// Naming exact units stays allowed.
fn stops_unit_glob(args: &[String]) -> bool {
    // Option values (`-t service`, `-s SIGKILL`) sit before the verb, so find
    // the verb among all non-option words rather than assuming the first.
    let mut operands = args.iter().filter(|arg| !arg.starts_with('-'));
    operands.any(|word| {
        matches!(
            word.as_str(),
            "stop" | "kill" | "restart" | "try-restart" | "reload-or-restart"
        )
    }) && operands.any(|unit| {
        unit.contains(['*', '?', '['])
            // #9516: the seed's slices, and the old harness's, which a seed agent must not stop either.
            || ((unit.starts_with(crate::identity::SLICE_STEM)
                || unit.starts_with(crate::identity::old_harness::SLICE_STEM))
                && unit.ends_with(".slice"))
            // #9517: any unit the old harness owns (its daemon, its scopes and jobs), named exactly.
            || crate::identity::old_harness::owns_unit(unit)
    })
}

/// Shell reserved words that start a command position (`then pkill x`,
/// `do python3 y`); the simple command after them is the real one (#7355).
/// Matched on the exact word, never a path (`./do` is a program).
pub(crate) const RESERVED_WORDS: &[&str] = &["if", "then", "elif", "else", "do", "while", "until"];

// #1269: fish `and`, `or` and `not` lead a command the way `then` does; read as a program they would hide `and pkill x`.
const FISH_COMMAND_PREFIXES: &[&str] = &["and", "or", "not"];

/// The program (basename) and its arguments after leading `NAME=value`
/// assignments, shell reserved words (`then`, `do`, ...) and pass-through
/// wrappers.
pub fn command_word(words: &[String]) -> Option<(&str, &[String])> {
    let (program_at, _) = scan_command(words);
    let index = program_at?;
    let word = words[index].as_str();
    Some((word.rsplit('/').next().unwrap_or(word), &words[index + 1..]))
}

// #9270: locate the program word and any `xargs` wrappers in redirection-stripped statement words, skipping leading dynamic words that can expand to empty.
pub(crate) fn stmt_scan_command(
    words: &[StmtWord],
    texts: &[String],
) -> (Option<usize>, Vec<usize>) {
    let mut offset = 0;
    let mut xargs_at = Vec::new();
    while offset < words.len() {
        let (program_at, mut xargs) = scan_command(&texts[offset..]);
        for at in &mut xargs {
            *at += offset;
        }
        xargs_at.extend(xargs);
        let Some(rel) = program_at else {
            return (None, xargs_at);
        };
        let index = offset + rel;
        if words[index].dynamic && words[index].literal.is_empty() {
            offset = index + 1;
            continue;
        }
        return (Some(index), xargs_at);
    }
    (None, xargs_at)
}

pub(crate) fn stmt_command_index(words: &[StmtWord], texts: &[String]) -> Option<usize> {
    stmt_scan_command(words, texts).0
}

// #1266: where the program word is and where every `xargs` wrapper before it (or before the end of the words) is.
pub(crate) fn scan_command(words: &[String]) -> (Option<usize>, Vec<usize>) {
    let mut index = 0;
    let mut wrapper = "";
    let mut xargs_at = Vec::new();
    while index < words.len() {
        let word = words[index].as_str();
        let base = word.rsplit('/').next().unwrap_or(word);
        if RESERVED_WORDS.contains(&word) || FISH_COMMAND_PREFIXES.contains(&word) {
            index += 1;
            continue;
        }
        if is_assignment(word) {
            index += 1;
            continue;
        }
        // #1266: `xargs -a FILE cmd` and `xargs -I {} cmd` take a value that is no program.
        if wrapper == "xargs" && word.starts_with('-') && index > 0 {
            index += crate::shell_input::xargs_option_width(word).max(1);
            continue;
        }
        if word.starts_with('-') && index > 0 {
            // `env -u NAME cmd` must reach cmd, not mistake NAME for it; the
            // same holds for a cluster whose last flag takes the value
            // (`env -iC DIR cmd`, `sudo -iu USER cmd`).
            if matches!(word, "-u" | "--unset" | "-C" | "--chdir") || ends_in_value_flag(word) {
                index += 2;
                continue;
            }
            // A wrapper option; a numeric value (`nice -n 5`) is its argument,
            // never a program.
            index += 1;
            if words
                .get(index)
                .is_some_and(|next| next.chars().all(|c| c.is_ascii_digit()))
            {
                index += 1;
            }
            continue;
        }
        if PASS_THROUGH.contains(&base) {
            wrapper = base;
            if base == "xargs" {
                xargs_at.push(index);
            }
            index += 1;
            // `timeout 5 cmd`, `nice -n 5 cmd`: skip a duration or a niceness.
            if matches!(base, "timeout" | "nice" | "chrt" | "taskset")
                && words
                    .get(index)
                    .is_some_and(|next| next.starts_with(|c: char| c.is_ascii_digit()))
            {
                index += 1;
            }
            continue;
        }
        return (Some(index), xargs_at);
    }
    (None, xargs_at)
}

/// A short flag cluster (`-iC`, `-iu`) whose last flag takes the next word.
fn ends_in_value_flag(word: &str) -> bool {
    word.len() > 2
        && word.starts_with('-')
        && !word.starts_with("--")
        && word.chars().skip(1).all(|c| c.is_ascii_alphabetic())
        && word.ends_with(['u', 'C'])
}

/// #1144: `name=`, `name+=`, `name[..]=` and `name[..]+=` all assign.
pub(crate) fn is_assignment(word: &str) -> bool {
    let name_end = word
        .find(|c: char| c != '_' && !c.is_ascii_alphanumeric())
        .unwrap_or(word.len());
    if !is_name(&word[..name_end]) {
        return false;
    }
    let Some(rest) = behind_subscript(&word[name_end..]) else {
        return false;
    };
    rest.starts_with('=') || rest.starts_with("+=")
}

/// #1144: what follows the `[..]` subscript that `rest` begins with, or all of `rest` without one.
fn behind_subscript(rest: &str) -> Option<&str> {
    let Some(subscript) = rest.strip_prefix('[') else {
        return Some(rest);
    };
    let mut depth = 1usize;
    for (at, c) in subscript.char_indices() {
        match c {
            '[' => depth += 1,
            ']' if depth == 1 => return Some(&subscript[at + 1..]),
            ']' => depth -= 1,
            _ => {}
        }
    }
    None
}

/// #7731: `kill -0 PID`, `kill -s 0 PID` and `kill -n 0 PID` deliver no signal, so they never feed a `pgrep` into a kill.
fn is_liveness_probe(args: &[String]) -> bool {
    let rest = match args {
        [flag, rest @ ..] if flag == "-0" => rest,
        [flag, signal, rest @ ..]
            if matches!(flag.as_str(), "-s" | "-n" | "--signal") && signal == "0" =>
        {
            rest
        }
        _ => return false,
    };
    let operands = match rest {
        [terminator, operands @ ..] if terminator == "--" => operands,
        _ => rest,
    };
    !operands.iter().any(|operand| operand.starts_with('-'))
}

/// `kill [-SIG | -s SIG | -n NUM] [--] -1` targets every process.
fn kills_every_process(args: &[String]) -> bool {
    let mut operands = false;
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        if operands {
            if arg == "-1" {
                return true;
            }
        } else if arg == "--" {
            operands = true;
        } else if matches!(arg, "-s" | "-n" | "--signal") {
            index += 1;
        } else if index == 0 && arg.starts_with('-') {
            // The signal spec (`-9`, `-TERM`, `-1` as SIGHUP).
        } else if arg.starts_with('-') && arg != "-1" {
            // Another option, such as `-l`.
        } else {
            operands = true;
            if arg == "-1" {
                return true;
            }
        }
        index += 1;
    }
    false
}

/// Split `script` into simple commands (word lists) at unquoted `;`, `&`,
/// `|`, newlines, parentheses, standalone braces, backticks and `$(`. Quotes are removed
/// from words; separators inside quotes do not split. A here-string word and a
/// heredoc body are data and give no words, but the commands of the
/// substitutions Bash runs in them are returned (#7591).
pub fn simple_commands(script: &str) -> Vec<Vec<String>> {
    scoped_commands(script)
        .into_iter()
        .filter_map(|item| match item {
            Scoped::Command(words) => Some(words),
            Scoped::Enter | Scoped::Exit => None,
        })
        .collect()
}

/// One item of [`scoped_commands`]: a simple command, or the edge of a child
/// shell execution scope (a parenthesized subshell or a command substitution).
/// A child's `cd` never reaches the shell that started it (#2582).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scoped {
    Command(Vec<String>),
    Enter,
    Exit,
}

/// [`simple_commands`] with the subshell and command-substitution boundaries
/// kept as `Enter`/`Exit` items. A stray `)` (a `case` pattern) is an unmatched
/// `Exit`; readers ignore it.
pub fn scoped_commands(script: &str) -> Vec<Scoped> {
    lex_scopes(script)
        .into_iter()
        .filter_map(|item| match item {
            LexItem::Command(words) if words.is_empty() => None,
            LexItem::Command(words) => Some(Scoped::Command(words)),
            LexItem::Enter(_) => Some(Scoped::Enter),
            LexItem::Exit => Some(Scoped::Exit),
            LexItem::Data(_)
            | LexItem::Stdin(_)
            | LexItem::StdinUnbound
            | LexItem::StdinNull
            | LexItem::StatementWords(_) => None,
        })
        .collect()
}

/// How a child scope of [`lex_scopes`] opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScopeKind {
    /// A parenthesized subshell `( ... )`.
    Subshell,
    /// An unquoted `$( ... )` or backtick substitution. The lexer ends the
    /// enclosing simple command's words at its opener: the [`LexItem::Command`]
    /// right before this `Enter` holds the words before it, and the one right
    /// after its `Exit` the words after it (#7564).
    Substitution,
    /// A `$( ... )` or backtick substitution inside double quotes. Its text
    /// stays in the enclosing word, and its commands come before the
    /// enclosing command.
    QuotedSubstitution,
    /// A `$( ... )` or backtick substitution in a here-string word (`<<<
    /// "$(..)"`, `<<<$(..)`) or in an unquoted heredoc body (#7591). Bash runs
    /// it, and its output is the standard input of the command, never one of
    /// its words. The scope comes after a [`LexItem::Command`], never between
    /// a [`ScopeKind::Substitution`] and the commands around it: a
    /// here-string's waits for the end of the simple command that holds it,
    /// a heredoc body's for the end of that line.
    InputSubstitution,
}

/// One item of [`lex_scopes`]: [`Scoped`] with the kind of each child scope,
/// and with empty commands kept, so that the command before an unquoted
/// substitution's `Enter` and after its `Exit` is always the one around it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LexItem {
    Command(Vec<String>),
    Enter(ScopeKind),
    Exit,
    Data(String),
    // #1266: the text a here-string or heredoc gives the Command right before it, in the order written.
    Stdin(Arc<str>),
    // #1268: right behind a Stdin whose heredoc body ran to the end of the text with no delimiter line and holds a quote, backtick or backslash-newline the guard cannot bind.
    StdinUnbound,
    // #1271: right behind the StatementWords of a statement whose standard input is redirected from `/dev/null` (the last descriptor-0 file redirect, no input dup), which no pipe or other command can feed.
    StdinNull,
    // #9270: redirection-stripped words of the statement owning the Command right before it, shared in O(1) across slots of that statement.
    StatementWords(Arc<[StmtWord]>),
}

/// The lexer behind [`scoped_commands`].
pub(crate) fn lex_scopes(script: &str) -> Vec<LexItem> {
    lex_with_data(script)
        .into_iter()
        .filter(|item| {
            !matches!(
                item,
                LexItem::Data(_)
                    | LexItem::Stdin(_)
                    | LexItem::StdinUnbound
                    | LexItem::StdinNull
                    | LexItem::StatementWords(_)
            )
        })
        .collect()
}

pub(crate) fn lex_with_data(script: &str) -> Vec<LexItem> {
    lex(&mut Cursor::new(script), Level::SCRIPT)
        .items
        .into_iter()
        .filter(|item| !matches!(item, LexItem::StatementWords(_) | LexItem::StdinNull))
        .collect()
}

// #1266: a simple command and the text on its standard input: the last here-string or heredoc of its line, the one Bash binds.
pub(crate) struct StdinCommand {
    pub words: Vec<String>,
    pub whole: Vec<bool>,
    pub stmt_words: Option<Arc<[StmtWord]>>,
    pub stdin: Option<Arc<str>>,
    pub unbound: bool,
    pub stdin_null: bool,
}

impl StdinCommand {
    pub(crate) fn stdin_shell_program(&self) -> Option<&str> {
        let stmt_words = self.stmt_words.as_deref()?;
        let texts: Vec<String> = stmt_words.iter().map(|word| word.text.clone()).collect();
        let index = stmt_command_index(stmt_words, &texts)?;
        let word = stmt_words[index].text.as_str();
        let program = word.rsplit('/').next().unwrap_or(word);
        reads_stdin_script_words(program, &stmt_words[index + 1..]).then_some(program)
    }
}

// #1266: [`quoted_commands`] with the standard input of each command.
#[cfg(test)]
pub(crate) fn quoted_commands_with_stdin(script: &str) -> Vec<StdinCommand> {
    quoted_commands_with_stdin_in(script, ArgFileScope::Legacy)
}

// #1270: the same, with the content of each `xargs -a FILE` file as the input of its command, or the unreadable command when a file cannot be read.
pub(crate) fn quoted_commands_with_stdin_in(
    script: &str,
    scope: ArgFileScope<'_>,
) -> Vec<StdinCommand> {
    let clean = script.replace([QUOTED_OPEN, QUOTED_CLOSE], "\u{FFFD}");
    let mut found: Vec<StdinCommand> = Vec::new();
    for item in lex(&mut Cursor::new(&clean), Level::MARKING).items {
        match item {
            LexItem::Command(words) => {
                let (words, whole) = unmark(words);
                found.push(StdinCommand {
                    words,
                    whole,
                    stmt_words: None,
                    stdin: None,
                    unbound: false,
                    stdin_null: false,
                });
            }
            LexItem::StatementWords(stmt_words) => {
                if let Some(last) = found.last_mut() {
                    last.stmt_words = Some(stmt_words);
                }
            }
            LexItem::Stdin(text) => {
                if let Some(last) = found.last_mut() {
                    last.stdin = Some(text);
                }
            }
            LexItem::StdinUnbound => {
                if let Some(last) = found.last_mut() {
                    last.unbound = true;
                }
            }
            LexItem::StdinNull => {
                if let Some(last) = found.last_mut() {
                    last.stdin_null = true;
                }
            }
            LexItem::Enter(_) | LexItem::Exit | LexItem::Data(_) => {}
        }
    }
    let unbound_reader = reads_unbound_input(&found);
    inherit_stdin(&mut found);
    found.retain(|command| !command.words.is_empty());
    crate::arg_file::bind(&mut found, scope);
    if unbound_reader {
        found.push(unreadable_command());
    }
    found
}

// #1270: the command the lexer puts out where the guards cannot tell what a command reads.
pub(crate) fn unreadable_command() -> StdinCommand {
    StdinCommand {
        words: vec![UNREADABLE.to_string()],
        stmt_words: None,
        whole: vec![false],
        stdin: None,
        unbound: false,
        stdin_null: false,
    }
}

// #1268: a heredoc body that ran to the end of the text and that the guard cannot bind: the command it is bound to, and any later one that takes stdin from a pipe, that runs a shell program or reads `xargs` input is unreadable.
fn reads_unbound_input(found: &[StdinCommand]) -> bool {
    let any_unbound = found.iter().any(|command| command.unbound);
    any_unbound
        && found.iter().any(|command| {
            let Some(stmt_words) = command.stmt_words.as_deref() else {
                return false;
            };
            (command.unbound || command.stdin.is_none())
                && crate::exec_stdin::reads_input(stmt_words)
        })
}

// #1266: an input given to a group (`(cmd) <<EOF`, `{ cmd; } <<EOF`, `done <<EOF`) reaches every command in it, and one given to another command may reach a shell through a pipe (`cat <<EOF | bash`). The lexer keeps neither, so a command with no input of its own takes these, and the guards read more than Bash runs, never less.
fn inherit_stdin(found: &mut [StdinCommand]) {
    // #9282: only a statement's canonical slot can be a named group closer (`done`/`fi`/`esac`), keeping empty slots for `(..)` and `{..}` redirects.
    let closes_group = |command: &StdinCommand| {
        command.words.is_empty()
            || (command.stmt_words.is_some()
                && matches!(
                    command.words.first().map(String::as_str),
                    Some("done" | "fi" | "esac")
                ))
    };
    let mut seen_stdin: std::collections::HashSet<*const ()> = std::collections::HashSet::new();
    let mut group: Vec<Arc<str>> = Vec::new();
    for command in found.iter_mut().filter(|command| closes_group(command)) {
        if let Some(stdin) = command.stdin.take()
            && seen_stdin.insert(Arc::as_ptr(&stdin).cast::<()>())
        {
            group.push(stdin);
        }
    }
    let mut own: Vec<Arc<str>> = Vec::new();
    for command in found.iter() {
        if let Some(stdin) = &command.stdin
            && seen_stdin.insert(Arc::as_ptr(stdin).cast::<()>())
        {
            own.push(Arc::clone(stdin));
        }
    }
    let group_text: Option<Arc<str>> = (!group.is_empty()).then(|| {
        if group.len() == 1 {
            Arc::clone(&group[0])
        } else {
            let joined: Vec<&str> = group.iter().map(AsRef::as_ref).collect();
            Arc::from(joined.join("\n"))
        }
    });
    let everything: Option<Arc<str>> = match (group.as_slice(), own.as_slice()) {
        ([], []) => None,
        ([only], []) | ([], [only]) => Some(Arc::clone(only)),
        _ => {
            let joined: Vec<&str> = group.iter().chain(&own).map(AsRef::as_ref).collect();
            Some(Arc::from(joined.join("\n")))
        }
    };
    for command in found.iter_mut().filter(|command| command.stdin.is_none()) {
        // #1271: a shell redirected from `/dev/null` reads that, never the input of another command.
        let reads_stdin = !command.stdin_null && command.stdin_shell_program().is_some();
        let inherited = if reads_stdin {
            &everything
        } else {
            &group_text
        };
        command.stdin.clone_from(inherited);
    }
}

// #1266: [`simple_commands`] with the standard input of each command.
pub(crate) fn commands_with_stdin(script: &str, scope: ArgFileScope<'_>) -> Vec<StdinCommand> {
    let mut found = quoted_commands_with_stdin_in(script, scope);
    found.iter_mut().for_each(|command| command.whole.clear());
    found
}

#[cfg(test)]
mod input_data_tests {
    use super::{LexItem, lex_scopes, lex_with_data};

    #[test]
    fn input_data_is_kept_out_of_command_words() {
        for (script, data) in [
            ("xargs cat <<< .npmrc", ".npmrc"),
            ("cat <<EOF\n.npmrc\nEOF", ".npmrc\n"),
        ] {
            assert!(lex_with_data(script).contains(&LexItem::Data(data.to_string())));
            assert!(
                !lex_scopes(script)
                    .iter()
                    .any(|item| matches!(item, LexItem::Data(_)))
            );
        }
    }
}

/// #1144: what ends one run of [`lex`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Run {
    /// #1144: a whole script, or the body of a backtick substitution: the end of its text.
    Script,
    /// #1144: the inside of a `$(..)`: its `)`.
    CommandSubstitution,
    /// #1144: the inside of a `<(..)` or `>(..)`, which Bash reads like a `$(..)`: its `)`.
    ProcessSubstitution,
    /// #1144: the inside of a Bash 5.3 `${ ..; }` or `${| ..; }`: a `}` where a command begins.
    FunctionSubstitution,
}

impl Run {
    /// #1144: inside it a heredoc also ends at a line that begins with its delimiter and holds this.
    fn closer(self) -> Option<char> {
        match self {
            Run::Script => None,
            Run::CommandSubstitution | Run::ProcessSubstitution => Some(')'),
            Run::FunctionSubstitution => Some('}'),
        }
    }
}

/// #1144: one run of [`lex`]: how many runs are open around it, and what ends it.
#[derive(Debug, Clone, Copy)]
struct Level {
    depth: usize,
    run: Run,
    mark_quoted: bool,
}

impl Level {
    const SCRIPT: Level = Level {
        depth: 0,
        run: Run::Script,
        mark_quoted: false,
    };

    const MARKING: Level = Level {
        mark_quoted: true,
        ..Level::SCRIPT
    };

    fn inner(self, run: Run) -> Level {
        Level {
            depth: self.depth + 1,
            run,
            mark_quoted: self.mark_quoted,
        }
    }
}

/// #1197: the quoting of the word [`lex`] is reading.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum WordQuote {
    #[default]
    Empty,
    Whole,
    Mixed,
}

impl WordQuote {
    /// #1197: a `'..'` or `".."` segment ends: the word is whole only when it is the word's first and only part and was read to its closing quote with nothing in it the shell expands.
    fn segment(&mut self, proven: bool) {
        *self = if *self == WordQuote::Empty && proven {
            WordQuote::Whole
        } else {
            WordQuote::Mixed
        };
    }

    fn mix(&mut self) {
        *self = WordQuote::Mixed;
    }
}

/// #1197: open and close of a word the lexer proved to be one quoted segment, in [`quoted_commands`] only.
const QUOTED_OPEN: char = '\u{E000}';
const QUOTED_CLOSE: char = '\u{E001}';

/// #1197: the finished command, its words wrapped in [`QUOTED_OPEN`] and [`QUOTED_CLOSE`] when `marking` and the word is whole-quoted.
fn command_item(words: &mut Vec<String>, whole: &mut Vec<bool>, marking: bool) -> LexItem {
    let words = std::mem::take(words);
    let whole = std::mem::take(whole);
    if !marking {
        return LexItem::Command(words);
    }
    let marked = words
        .into_iter()
        .zip(whole)
        .map(|(word, proven)| match proven {
            true => format!("{QUOTED_OPEN}{word}{QUOTED_CLOSE}"),
            false => word,
        })
        .collect();
    LexItem::Command(marked)
}

/// #1197: [`simple_commands`] with, for each word, whether the lexer read it as exactly one single- or double-quoted segment (`'.*'`, `".*"`; never `$'..'`, a quote glued to other text, or a double-quoted `$` or backtick). The marks cannot be forged: the two private-use characters are removed from `script` before it is lexed, and only the lexer adds them.
#[cfg(test)]
pub(crate) fn quoted_commands(script: &str) -> Vec<(Vec<String>, Vec<bool>)> {
    quoted_commands_with_stdin(script)
        .into_iter()
        .map(|command| (command.words, command.whole))
        .collect()
}

fn unmark(words: Vec<String>) -> (Vec<String>, Vec<bool>) {
    words
        .into_iter()
        .map(|word| {
            match word
                .strip_prefix(QUOTED_OPEN)
                .and_then(|inner| inner.strip_suffix(QUOTED_CLOSE))
            {
                Some(inner) => (inner.to_string(), true),
                None => (word, false),
            }
        })
        .unzip()
}

/// How deep `$(..)` may nest before the lexer stops following it (#1137).
/// Each level is one nested run of [`lex`], and a guard runs inside the
/// daemon, so a hostile command must not be able to overflow its stack. No
/// real command comes near this depth.
const MAX_SUBSTITUTION_DEPTH: usize = 32;

/// The lexer's place in its text: the characters still to come, one of them
/// peekable, and that text as a slice, so what a nested run read is the
/// difference of two slices and never a second pass over the text.
struct Cursor<'a> {
    chars: std::str::Chars<'a>,
    /// The character [`Cursor::peek`] last looked at.
    peeked: Option<char>,
}

impl<'a> Cursor<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            chars: text.chars(),
            peeked: None,
        }
    }

    /// The next character, which stays unread.
    fn peek(&mut self) -> Option<&char> {
        self.peeked = self.chars.clone().next();
        self.peeked.as_ref()
    }

    /// The text not yet read.
    fn rest(&self) -> &'a str {
        self.chars.as_str()
    }

    /// Move `bytes` on, to the end where the text is shorter.
    fn advance(&mut self, bytes: usize) {
        self.chars = self.rest().get(bytes..).unwrap_or_default().chars();
    }
}

impl Iterator for Cursor<'_> {
    type Item = char;

    fn next(&mut self) -> Option<char> {
        self.chars.next()
    }
}

/// A heredoc whose body has not begun: its delimiter, whether `<<-` strips
/// leading tabs, and whether the delimiter was quoted (the body is then data).
type Heredoc = (String, bool, bool, Option<usize>);

// #1266: the text of one here-string or heredoc and the ordinal, among the Command items its run pushes, of the command that owns it.
struct StdinRecord {
    on_stdin: bool,
    owner: usize,
    text: String,
    unbound: bool,
}

// #1266: put the Command item at `commands` and note where it sits, so a later heredoc body can follow its owner.
fn push_command(commands: &mut Vec<LexItem>, slots: &mut Vec<usize>, item: LexItem) {
    slots.push(commands.len());
    commands.push(item);
}

// #9270: slot span and redirection-stripped words for one statement, so inner scripts and bound stdin attach once per statement.
struct StatementSpan {
    slot_start: usize,
    slot_end: usize,
    words: Vec<StmtWord>,
    stdin_null: bool,
}

fn resolve_attached_stdin(
    own: &[&StdinRecord],
    off_stdin: Option<(&Arc<str>, bool)>,
    has_dup: bool,
) -> Option<(Arc<str>, bool)> {
    if has_dup {
        if own.is_empty() {
            off_stdin.map(|(text, unbound)| (Arc::clone(text), unbound))
        } else if off_stdin.is_none() && own.len() == 1 {
            Some((Arc::from(own[0].text.as_str()), own[0].unbound))
        } else {
            let mut parts: Vec<&str> = own.iter().map(|record| record.text.as_str()).collect();
            let mut unbound = own.iter().any(|record| record.unbound);
            if let Some((text, off_unbound)) = off_stdin {
                parts.push(text.as_ref());
                unbound |= off_unbound;
            }
            Some((Arc::from(parts.join("\n")), unbound))
        }
    } else {
        own.last()
            .map(|last| (Arc::from(last.text.as_str()), last.unbound))
    }
}

fn push_bound_stdin(attached: &mut Vec<LexItem>, bound: &(Arc<str>, bool)) {
    attached.push(LexItem::Stdin(Arc::clone(&bound.0)));
    if bound.1 {
        attached.push(LexItem::StdinUnbound);
    }
}

fn join_off_stdin(stdin: &[StdinRecord]) -> Option<(Arc<str>, bool)> {
    let mut text = String::new();
    let mut unbound = false;
    let mut any = false;
    for record in stdin {
        if !record.on_stdin {
            if any {
                text.push('\n');
            }
            text.push_str(&record.text);
            unbound |= record.unbound;
            any = true;
        }
    }
    any.then_some((Arc::from(text), unbound))
}

// #9282: attach statement words once to the canonical slot and share bound stdin via Arc across every non-empty slot of the statement (or slot_start when all slots are empty).
fn attach_stdin(
    commands: Vec<LexItem>,
    slots: &[usize],
    stdin: &[StdinRecord],
    dups: &[usize],
    mut statements: Vec<StatementSpan>,
) -> Vec<LexItem> {
    if stdin.is_empty() && statements.is_empty() {
        return commands;
    }
    let has_stdin = !stdin.is_empty();
    let off_stdin_joined = has_stdin.then(|| join_off_stdin(stdin)).flatten();
    let off_stdin = off_stdin_joined
        .as_ref()
        .map(|(text, unbound)| (text, *unbound));
    let mut attached = Vec::with_capacity(commands.len() + stdin.len() + statements.len());
    let mut own: Vec<&StdinRecord> = Vec::new();
    let mut next_slot = 0;
    let mut stdin_at = 0;
    let mut dup_at = 0;
    if statements.is_empty() {
        for (at, item) in commands.into_iter().enumerate() {
            attached.push(item);
            if slots.get(next_slot) != Some(&at) {
                continue;
            }
            if has_stdin {
                own.clear();
                while let Some(record) = stdin.get(stdin_at) {
                    if record.owner > next_slot {
                        break;
                    }
                    if record.owner == next_slot && record.on_stdin {
                        own.push(record);
                    }
                    stdin_at += 1;
                }
                while dups.get(dup_at).is_some_and(|&slot| slot < next_slot) {
                    dup_at += 1;
                }
                let has_dup = dups.get(dup_at) == Some(&next_slot);
                if let Some(bound) = resolve_attached_stdin(&own, off_stdin, has_dup) {
                    push_bound_stdin(&mut attached, &bound);
                }
            }
            next_slot += 1;
        }
        return attached;
    }
    let canon_slots: Vec<Option<usize>> = statements
        .iter()
        .map(|stmt| {
            (stmt.slot_start..stmt.slot_end).find(|&slot| {
                matches!(&commands[slots[slot]], LexItem::Command(words) if !words.is_empty())
            })
        })
        .collect();
    let mut stmt_at = 0;
    let mut stmt_bound: Option<(Arc<str>, bool)> = None;
    for (at, item) in commands.into_iter().enumerate() {
        let is_non_empty = matches!(&item, LexItem::Command(words) if !words.is_empty());
        attached.push(item);
        if slots.get(next_slot) != Some(&at) {
            continue;
        }
        if let Some(stmt) = statements.get_mut(stmt_at) {
            if next_slot == stmt.slot_start {
                stmt_bound = if has_stdin {
                    own.clear();
                    while let Some(record) = stdin.get(stdin_at) {
                        if record.owner >= stmt.slot_end {
                            break;
                        }
                        if record.owner >= stmt.slot_start && record.on_stdin {
                            own.push(record);
                        }
                        stdin_at += 1;
                    }
                    let mut has_dup = false;
                    while let Some(&slot) = dups.get(dup_at) {
                        if slot >= stmt.slot_end {
                            break;
                        }
                        if slot >= stmt.slot_start {
                            has_dup = true;
                        }
                        dup_at += 1;
                    }
                    resolve_attached_stdin(&own, off_stdin, has_dup)
                } else {
                    None
                };
            }
            let canon = canon_slots[stmt_at];
            if canon == Some(next_slot) {
                let words = std::mem::take(&mut stmt.words);
                attached.push(LexItem::StatementWords(words.into()));
                if stmt.stdin_null {
                    attached.push(LexItem::StdinNull);
                }
            }
            if let Some(bound) = &stmt_bound
                && (is_non_empty || (canon.is_none() && next_slot == stmt.slot_start))
            {
                push_bound_stdin(&mut attached, bound);
            }
            if next_slot + 1 == stmt.slot_end {
                stmt_bound = None;
                stmt_at += 1;
            }
        }
        next_slot += 1;
    }
    attached
}

/// One run of [`lex`].
struct Lexed {
    items: Vec<LexItem>,
    /// Whether the run ended at the `)` that closes its `$(..)`, not at the
    /// end of the text.
    closed: bool,
    /// Whether the run holds a `case`. The lexer does not parse `case`, so
    /// the `)` of a pattern (`a)`, `a|esac)`) may have been read as the
    /// closing one and the `$(..)` may go on behind it. Behind an unquoted
    /// `$(..)` the rest is lexed as commands anyway; inside double quotes it
    /// would be taken as text.
    in_case: bool,
    /// #1144: whether the run itself read a heredoc or a comment, which Bash 5.2 does not see in `${ ..}`.
    heredoc_or_comment: bool,
}

/// The command the lexer puts out where it could not read a `$(..)`: the
/// command guard refuses a script that holds one ([`UNREADABLE_REFUSAL`]).
fn unreadable() -> LexItem {
    LexItem::Command(vec![UNREADABLE.to_string()])
}

// #9270: lex-time token recorder for one statement, keeping unquoted redirections and glued words distinct.
#[derive(Default)]
struct StatementBuilder {
    tokens: Vec<StatementToken>,
    text: String,
    literal: String,
    in_word: bool,
    dynamic: bool,
    unquoted_prefix: usize,
    ended_unquoted: bool,
    in_var_name: bool,
    skip_one_literal: bool,
    expecting_target: bool,
    has_input: bool,
    // #1271: the target of the last plain descriptor-0 `<` is awaited, it was `/dev/null`, and any other redirect that may feed descriptor 0.
    null_pending: bool,
    stdin_null: bool,
    stdin_other: bool,
}

impl StatementBuilder {
    fn clear_word(&mut self) {
        self.text.clear();
        self.literal.clear();
        self.in_word = false;
        self.dynamic = false;
        self.unquoted_prefix = 0;
        self.ended_unquoted = false;
        self.in_var_name = false;
        self.skip_one_literal = false;
    }

    fn reset(&mut self) {
        self.tokens.clear();
        self.clear_word();
        self.expecting_target = false;
        self.has_input = false;
        self.null_pending = false;
        self.stdin_null = false;
        self.stdin_other = false;
    }

    fn start_quoted(&mut self) {
        self.in_word = true;
        self.ended_unquoted = false;
        self.in_var_name = false;
        self.skip_one_literal = false;
    }

    fn push_quoted_char(&mut self, c: char) {
        self.start_quoted();
        self.text.push(c);
        self.literal.push(c);
    }

    fn push_quoted_str(&mut self, text: &str) {
        self.start_quoted();
        self.text.push_str(text);
        self.literal.push_str(text);
    }

    fn push_dynamic_char(&mut self, c: char) {
        self.in_word = true;
        self.dynamic = true;
        self.ended_unquoted = false;
        self.in_var_name = false;
        self.skip_one_literal = false;
        self.text.push(c);
    }

    fn push_dynamic_text(&mut self, text: &str) {
        self.in_word = true;
        self.dynamic = true;
        self.ended_unquoted = false;
        self.in_var_name = false;
        self.skip_one_literal = false;
        self.text.push_str(text);
    }

    fn mark_substitution(&mut self) {
        self.in_word = true;
        self.dynamic = true;
        self.ended_unquoted = false;
        self.in_var_name = false;
        self.skip_one_literal = false;
    }

    fn start_var_name(&mut self) {
        self.in_word = true;
        self.dynamic = true;
        self.ended_unquoted = false;
        self.in_var_name = true;
        self.skip_one_literal = false;
        self.text.push('$');
    }

    fn start_special_var(&mut self) {
        self.in_word = true;
        self.dynamic = true;
        self.ended_unquoted = false;
        self.in_var_name = false;
        self.skip_one_literal = true;
        self.text.push('$');
    }

    fn push_plain(&mut self, c: char) {
        if self.skip_one_literal {
            self.skip_one_literal = false;
            self.in_word = true;
            self.text.push(c);
            return;
        }
        if self.in_var_name {
            if c.is_ascii_alphanumeric() || c == '_' {
                self.in_word = true;
                self.text.push(c);
                return;
            }
            self.in_var_name = false;
        }
        if self.text.len() == self.unquoted_prefix && !self.dynamic {
            self.unquoted_prefix += c.len_utf8();
        }
        self.in_word = true;
        self.text.push(c);
        self.literal.push(c);
        self.ended_unquoted = true;
    }

    fn push_bracket_char(&mut self, c: char) {
        if self.dynamic {
            self.push_dynamic_char(c);
        } else {
            self.push_plain(c);
        }
    }

    // #1271: whether a `<` about to be pushed redirects descriptor 0: `None` when it names another descriptor, `Some(true)` when it surely is descriptor 0, `Some(false)` when that is unclear.
    fn input_redirect_reach(&self, in_word: bool, word: &str) -> Option<bool> {
        if self.expecting_target {
            return Some(false);
        }
        if self.is_descriptor_prefix() {
            return word.bytes().all(|b| b == b'0').then_some(true);
        }
        Some(!in_word)
    }

    // #1271: a plain `<FILE` on descriptor 0 awaits its target; any other redirect that may feed descriptor 0 (`<&N`, `<>`, an unclear prefix) rules `/dev/null` out for the statement.
    fn note_input_redirect(&mut self, reach: Option<bool>, plain: bool) {
        match reach {
            None => {}
            Some(true) if plain => self.null_pending = true,
            Some(_) => self.stdin_other = true,
        }
    }

    // #1271: a `<&` or `>&` about to be pushed copies onto another descriptor than 0 only for a bare `>` (descriptor 1) or an unquoted, unescaped, literal nonzero digit run in front; a quoted or escaped number is an argument and anything unclear may land on descriptor 0.
    fn dup_leaves_stdin(&self, in_word: bool, output: bool) -> bool {
        if self.expecting_target {
            return false;
        }
        if !in_word {
            return output;
        }
        self.ended_unquoted
            && !self.dynamic
            && self.is_descriptor_prefix()
            && self.text.bytes().all(|b| b.is_ascii_digit())
            && !self.text.bytes().all(|b| b == b'0')
    }

    fn is_descriptor_prefix(&self) -> bool {
        self.in_word
            && crate::shell_input::is_descriptor_prefix_parts(
                &self.text,
                self.unquoted_prefix,
                self.ended_unquoted,
                self.dynamic,
            )
    }

    fn finish_word(&mut self) {
        if !self.in_word {
            return;
        }
        if std::mem::take(&mut self.null_pending) {
            self.stdin_null = self.expecting_target && !self.dynamic && self.text == "/dev/null";
        }
        self.tokens.push(StatementToken::Word(StmtWord {
            text: std::mem::take(&mut self.text),
            literal: std::mem::take(&mut self.literal),
            dynamic: std::mem::take(&mut self.dynamic),
        }));
        self.in_word = false;
        self.unquoted_prefix = 0;
        self.ended_unquoted = false;
        self.in_var_name = false;
        self.skip_one_literal = false;
        self.expecting_target = false;
    }

    fn push_redirect(&mut self, input: bool, takes_target: bool, allow_descriptor_prefix: bool) {
        if allow_descriptor_prefix && !self.expecting_target && self.is_descriptor_prefix() {
            self.clear_word();
        } else {
            self.finish_word();
        }
        self.has_input |= input;
        self.tokens.push(StatementToken::Redirect {
            input,
            takes_target,
        });
        self.expecting_target = takes_target;
    }
}

// #9270: finalize one statement's lex-time tokens, emitting BARE_EXEC_INPUT on bare exec with unquoted `<` and recording its slot span once.
fn end_statement(
    commands: &mut Vec<LexItem>,
    stmt: &mut StatementBuilder,
    statements: &mut Vec<StatementSpan>,
    stmt_slot_start: &mut usize,
    slots_len: usize,
    record_words: bool,
) {
    stmt.finish_word();
    if record_words && *stmt_slot_start < slots_len {
        let stripped: Vec<StmtWord> = crate::exec_stdin::strip_redirections(&stmt.tokens)
            .into_iter()
            .cloned()
            .collect();
        statements.push(StatementSpan {
            slot_start: *stmt_slot_start,
            slot_end: slots_len,
            words: stripped,
            stdin_null: stmt.stdin_null && !stmt.stdin_other,
        });
        *stmt_slot_start = slots_len;
    }
    if stmt.has_input && crate::exec_stdin::is_bare_exec(&stmt.tokens) {
        commands.push(LexItem::Command(vec![BARE_EXEC_INPUT.to_string()]));
    }
    stmt.reset();
}

/// Whether a finished simple command begins a `case` statement: `case` is
/// its program word, behind `coproc [name]` too. A `case` that is an argument
/// (`grep case f`) begins none.
fn begins_case(words: &[String]) -> bool {
    let Some((program, args)) = command_word(words) else {
        return false;
    };
    let behind_coproc = program == "coproc" && args.iter().take(2).any(|word| word == "case");
    program == "case" || behind_coproc
}

/// #1137: a nested run ends behind its own closer, its heredocs, comments and quotes read like the rest.
/// #1137: so a quote in a heredoc body inside `"$(..)"` does not run past the `)` (Bash 4 and later).
/// #1144: `level.run` says what ends the run; a backtick body is a whole script of its own.
fn lex(chars: &mut Cursor<'_>, level: Level) -> Lexed {
    let mut commands: Vec<LexItem> = Vec::new();
    let mut words: Vec<String> = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut heredocs: Vec<Heredoc> = Vec::new();
    let mut slots: Vec<usize> = Vec::new();
    let mut statements: Vec<StatementSpan> = Vec::new();
    let mut stmt_slot_start = 0usize;
    let mut stdin: Vec<StdinRecord> = Vec::new();
    let mut dups: Vec<usize> = Vec::new();
    let mut here_strings = HereStrings::default();
    let mut nesting = Nesting::default();
    let mut position = CommandPosition::new();
    let mut stmt = StatementBuilder::default();
    // Bash reads `$((` as arithmetic first.
    let mut arithmetic_next = level.run == Run::CommandSubstitution && chars.peek() == Some(&'(');
    // Whether the last thing read closed a substitution: a `#` right behind
    // it (`$(date)#tag`) goes on with the word and begins no comment.
    let mut substitution_closed = false;
    let mut after_angle = false;
    let mut after_amp = false;
    let mut dup_leaves_stdin = false;
    let mut open_groups = 0usize;
    let mut closed = false;
    // See `Lexed::in_case`.
    let mut in_case = false;
    let mut heredoc_or_comment = false;
    let mut quote_unclosed = false;
    let marking = level.mark_quoted;
    let mut quote = WordQuote::default();
    let mut whole: Vec<bool> = Vec::new();
    let finish_word = |words: &mut Vec<String>,
                       word: &mut String,
                       in_word: &mut bool,
                       quote: &mut WordQuote,
                       whole: &mut Vec<bool>| {
        let proven = std::mem::take(quote) == WordQuote::Whole;
        if *in_word {
            words.push(std::mem::take(word));
            whole.push(proven);
            *in_word = false;
        }
    };
    while let Some(c) = chars.next() {
        let closed_bracket = nesting.word_bracket(c);
        let closed_parameter = closed_bracket == ClosedBracket::Parameter;
        let glued = std::mem::take(&mut substitution_closed);
        let angle = std::mem::take(&mut after_angle);
        let amp = std::mem::take(&mut after_amp);
        let leaves_stdin = std::mem::take(&mut dup_leaves_stdin);
        // #1266: `N<&M` and `N>&M` copy a descriptor, so a body on another descriptor may reach stdin.
        // #1271: only a copy onto descriptor 0 (`<&N`, `0<&N`, `0>&N`) can make a body on another descriptor the stdin; `4>&1` and `>&2` copy onto another one.
        if c == '&' && angle && nesting.takes_redirections() && !leaves_stdin {
            // #9306: a copy onto descriptor 0 written with `>` (`0>&N`) replaces a `</dev/null` just as `<&N` does.
            stmt.stdin_other = true;
            dups.push(slots.len());
        }
        match c {
            // #1137: inside arithmetic or `${..}` a `<<` is a shift or plain
            // text. It falls through to the words below.
            '<' if chars.peek() == Some(&'<') && nesting.takes_redirections() => {
                chars.next();
                // #1266: `3<<EOF` and `{fd}<<EOF` redirect another descriptor and give the command no word; only descriptor 0 is its stdin.
                let descriptor = !stmt.expecting_target && stmt.is_descriptor_prefix();
                let on_stdin = !descriptor || word.bytes().all(|b| b == b'0');
                if descriptor {
                    word.clear();
                    in_word = false;
                }
                position.word_ends(&word, in_word);
                position.open = false;
                finish_word(&mut words, &mut word, &mut in_word, &mut quote, &mut whole);
                stmt.push_redirect(true, false, true);
                if chars.peek() == Some(&'<') {
                    // A here-string is one word of data, not a following
                    // body; Bash still runs the substitutions in it (#7591).
                    chars.next();
                    let text = here_string_word(chars, level, &mut here_strings.items);
                    stdin.push(StdinRecord {
                        owner: slots.len(),
                        text,
                        on_stdin,
                        unbound: false,
                    });
                } else {
                    let strip_tabs = chars.peek() == Some(&'-');
                    if strip_tabs {
                        chars.next();
                    }
                    let (delimiter, quoted) = heredoc_word(chars);
                    heredoc_or_comment = true;
                    if !delimiter.is_empty() || quoted {
                        heredocs.push((delimiter, strip_tabs, quoted, Some(stdin.len())));
                        stdin.push(StdinRecord {
                            owner: slots.len(),
                            text: String::new(),
                            on_stdin,
                            unbound: false,
                        });
                    }
                }
            }
            // #9270: record unquoted `<`, `<>`, `<&` operators at lex time while keeping `<(` as a process substitution word.
            '<' if nesting.takes_redirections() => {
                position.plain_char(&word, '<');
                let reach = stmt.input_redirect_reach(in_word, &word);
                dup_leaves_stdin = stmt.dup_leaves_stdin(in_word, false);
                in_word = true;
                quote.mix();
                match chars.peek() {
                    Some(&'(') => {
                        after_angle = true;
                        word.push('<');
                        stmt.mark_substitution();
                    }
                    Some(&'>') => {
                        chars.next();
                        position.plain_char(&word, '>');
                        word.push_str("<>");
                        stmt.push_redirect(true, true, true);
                        stmt.note_input_redirect(reach, false);
                    }
                    next => {
                        let plain = next != Some(&'&');
                        after_angle = true;
                        word.push('<');
                        stmt.push_redirect(true, true, true);
                        stmt.note_input_redirect(reach, plain);
                    }
                }
            }
            // #9270: record unquoted `>`, `>>`, `>|`, `>&`, `&>`, `&>>` operators at lex time while keeping `>(` as a process substitution word.
            '>' if nesting.takes_redirections() => {
                position.plain_char(&word, '>');
                dup_leaves_stdin = stmt.dup_leaves_stdin(in_word, true);
                in_word = true;
                quote.mix();
                match chars.peek() {
                    Some(&'(') if !amp => {
                        after_angle = true;
                        word.push('>');
                        stmt.mark_substitution();
                    }
                    Some(&'>') => {
                        chars.next();
                        position.plain_char(&word, '>');
                        word.push_str(">>");
                        stmt.push_redirect(false, true, !amp);
                    }
                    Some(&'|') if !amp => {
                        chars.next();
                        position.plain_char(&word, '|');
                        word.push_str(">|");
                        stmt.push_redirect(false, true, true);
                    }
                    _ => {
                        after_angle = !amp;
                        word.push('>');
                        stmt.push_redirect(false, true, !amp);
                    }
                }
            }
            '\'' => {
                in_word = true;
                quote_unclosed = true;
                let in_param = nesting.in_word_brackets();
                stmt.start_quoted();
                for inner in chars.by_ref() {
                    if inner == '\'' {
                        quote_unclosed = false;
                        break;
                    }
                    word.push(inner);
                    if in_param {
                        stmt.push_dynamic_char(inner);
                    } else {
                        stmt.push_quoted_char(inner);
                    }
                }
                quote.segment(!quote_unclosed);
            }
            '"' => {
                in_word = true;
                quote_unclosed = true;
                let in_param = nesting.in_word_brackets();
                stmt.start_quoted();
                let mut expands = false;
                let mut dq_var = false;
                let mut dq_skip_one = false;
                let mut dq_braces = 0usize;
                while let Some(inner) = chars.next() {
                    expands |= matches!(inner, '$' | '`');
                    match inner {
                        '"' => {
                            quote_unclosed = false;
                            break;
                        }
                        '\\' => {
                            dq_var = false;
                            dq_skip_one = false;
                            if let Some(escaped) = chars.next() {
                                if escaped != '\n' {
                                    word.push(escaped);
                                    if in_param || dq_braces > 0 {
                                        stmt.push_dynamic_char(escaped);
                                    } else {
                                        stmt.push_quoted_char(escaped);
                                    }
                                }
                            }
                        }
                        // #2288: Bash runs `$(..)` and backticks inside double
                        // quotes. The text stays part of the word and its commands
                        // are scanned with this same lexer, recursively.
                        '$' if chars.peek() == Some(&'(') => {
                            dq_var = false;
                            dq_skip_one = false;
                            chars.next();
                            let substitution = dollar_paren(chars, level, Run::CommandSubstitution);
                            word.push_str("$(");
                            word.push_str(substitution.text);
                            word.push(')');
                            stmt.push_dynamic_text("$(");
                            stmt.push_dynamic_text(substitution.text);
                            stmt.push_dynamic_char(')');
                            commands.push(LexItem::Enter(ScopeKind::QuotedSubstitution));
                            commands.extend(substitution.items);
                            commands.push(LexItem::Exit);
                            if substitution.in_case {
                                commands.push(unreadable());
                            }
                        }
                        '$' if opens_function_substitution(chars.rest()) => {
                            dq_var = false;
                            dq_skip_one = false;
                            chars.next();
                            let substitution =
                                dollar_paren(chars, level, Run::FunctionSubstitution);
                            word.push_str("${");
                            word.push_str(substitution.text);
                            word.push('}');
                            stmt.push_dynamic_text("${");
                            stmt.push_dynamic_text(substitution.text);
                            stmt.push_dynamic_char('}');
                            commands.extend(substitution.items);
                            commands.push(unreadable());
                        }
                        '$' if chars.peek() == Some(&'{') => {
                            dq_var = false;
                            dq_skip_one = false;
                            dq_braces += 1;
                            word.push('$');
                            stmt.push_dynamic_char('$');
                        }
                        '$' => {
                            word.push('$');
                            match chars.peek().copied() {
                                Some(next) if next.is_ascii_alphabetic() || next == '_' => {
                                    dq_var = true;
                                    dq_skip_one = false;
                                    stmt.push_dynamic_char('$');
                                }
                                Some(next)
                                    if next.is_ascii_digit()
                                        || matches!(
                                            next,
                                            '@' | '*' | '#' | '?' | '-' | '$' | '!'
                                        ) =>
                                {
                                    dq_var = false;
                                    dq_skip_one = true;
                                    stmt.push_dynamic_char('$');
                                }
                                _ => {
                                    dq_var = false;
                                    dq_skip_one = false;
                                    if in_param || dq_braces > 0 {
                                        stmt.push_dynamic_char('$');
                                    } else {
                                        stmt.push_quoted_char('$');
                                    }
                                }
                            }
                        }
                        '`' => {
                            dq_var = false;
                            dq_skip_one = false;
                            let body = read_backticks(chars, true);
                            word.push('`');
                            word.push_str(&body);
                            word.push('`');
                            stmt.push_dynamic_char('`');
                            stmt.push_dynamic_text(&body);
                            stmt.push_dynamic_char('`');
                            commands.push(LexItem::Enter(ScopeKind::QuotedSubstitution));
                            commands.extend(backticks(&body, level));
                            commands.push(LexItem::Exit);
                        }
                        _ => {
                            word.push(inner);
                            if dq_braces > 0 {
                                stmt.push_dynamic_char(inner);
                                if inner == '}' {
                                    dq_braces -= 1;
                                }
                            } else if dq_skip_one {
                                dq_skip_one = false;
                                stmt.push_dynamic_char(inner);
                            } else if dq_var && (inner.is_ascii_alphanumeric() || inner == '_') {
                                stmt.push_dynamic_char(inner);
                            } else {
                                dq_var = false;
                                if in_param {
                                    stmt.push_dynamic_char(inner);
                                } else {
                                    stmt.push_quoted_char(inner);
                                }
                            }
                        }
                    }
                }
                quote.segment(!quote_unclosed && !expands);
            }
            // #9270: backslash-newline is line continuation and must not invent an empty word.
            '\\' => match chars.next() {
                Some('\n') => {
                    after_angle = angle;
                    after_amp = amp;
                    substitution_closed = glued;
                }
                Some(escaped) => {
                    quote.mix();
                    in_word = true;
                    word.push(escaped);
                    if nesting.in_word_brackets() {
                        stmt.push_dynamic_char(escaped);
                    } else {
                        stmt.push_quoted_char(escaped);
                    }
                }
                None => {}
            },
            // #9270: Bash `$"..."` locale strings strip the leading `$` and read as double-quoted.
            '$' if chars.peek() == Some(&'"') => {
                quote.mix();
            }
            '$' if chars.peek() == Some(&'(') => {
                quote.mix();
                chars.next();
                position.substitution(&word, in_word);
                finish_word(&mut words, &mut word, &mut in_word, &mut quote, &mut whole);
                stmt.mark_substitution();
                in_case |= begins_case(&words);
                push_command(
                    &mut commands,
                    &mut slots,
                    command_item(&mut words, &mut whole, marking),
                );
                let substitution = dollar_paren(chars, level, Run::CommandSubstitution);
                commands.push(LexItem::Enter(ScopeKind::Substitution));
                commands.extend(substitution.items);
                commands.push(LexItem::Exit);
                substitution_closed = true;
                quote.mix();
                // What follows is lexed as commands here, but this run may
                // now end at a `)` that is not its own.
                in_case |= substitution.in_case;
            }
            // `$'..'`: a backslash protects the next character, a `'` too.
            // #1266: and its ANSI-C escapes (`\x2e`, `\056`) are decoded.
            '$' if chars.peek() == Some(&'\'') => {
                quote.mix();
                chars.next();
                in_word = true;
                quote_unclosed = true;
                let mut body = String::new();
                while let Some(inner) = chars.next() {
                    if inner == '\'' {
                        quote_unclosed = false;
                        break;
                    }
                    body.push(inner);
                    if inner == '\\' {
                        body.extend(chars.next());
                    }
                }
                let (decoded, readable) = crate::shell_input::decode_ansi_c(&body);
                word.push_str(&decoded);
                if nesting.in_word_brackets() {
                    stmt.push_dynamic_text(&decoded);
                } else {
                    stmt.push_quoted_str(&decoded);
                }
                if !readable {
                    commands.push(unreadable());
                }
            }
            // #1144: Bash 5.3 runs `${ cmd; }` and `${| cmd; }` in this shell; Bash 5.2 sees a parameter.
            '$' if opens_function_substitution(chars.rest()) => {
                quote.mix();
                chars.next();
                position.substitution(&word, in_word);
                finish_word(&mut words, &mut word, &mut in_word, &mut quote, &mut whole);
                stmt.mark_substitution();
                in_case |= begins_case(&words);
                push_command(
                    &mut commands,
                    &mut slots,
                    command_item(&mut words, &mut whole, marking),
                );
                let substitution = dollar_paren(chars, level, Run::FunctionSubstitution);
                commands.extend(substitution.items);
                if substitution.heredoc_or_comment {
                    commands.push(unreadable());
                }
                substitution_closed = true;
                quote.mix();
                in_case |= substitution.in_case;
            }
            '$' if chars.peek() == Some(&'{') => {
                quote.mix();
                chars.next();
                in_word = true;
                word.push_str("${");
                nesting.push(Nest::Parameter);
                stmt.push_dynamic_text("${");
            }
            '$' if chars.peek() == Some(&'[') => {
                quote.mix();
                chars.next();
                nesting.push(Nest::Bracket);
                in_word = true;
                word.push_str("$[");
                stmt.push_dynamic_text("$[");
            }
            // #1144: Bash ends `${ ..; }` at a `}` where a command begins, glued to what follows or not.
            '}' if level.run == Run::FunctionSubstitution
                && !closed_parameter
                && !in_word
                && open_groups == 0
                && nesting.is_empty()
                && ends_function_substitution(&words) =>
            {
                in_case |= begins_case(&words);
                push_command(
                    &mut commands,
                    &mut slots,
                    command_item(&mut words, &mut whole, marking),
                );
                here_strings.end_command(&mut commands);
                end_statement(
                    &mut commands,
                    &mut stmt,
                    &mut statements,
                    &mut stmt_slot_start,
                    slots.len(),
                    marking,
                );
                if !heredocs.is_empty() {
                    commands.push(unreadable());
                }
                closed = true;
                break;
            }
            // Braces inside words are operands (brace/parameter expansion),
            // not command boundaries. Splitting a log path such as
            // `/tmp/{rsid-store,rsid}.log` invents an executable named
            // `rsid-store,rsid`, which the test guard mistakes for libtest.
            '{' | '}'
                if closed_parameter
                    || in_word
                    || chars.peek().is_some_and(|c| {
                        !c.is_whitespace() && !matches!(c, ';' | '&' | '|' | '(' | ')')
                    }) =>
            {
                in_word = true;
                quote.mix();
                position.plain_char(&word, c);
                word.push(c);
                if closed_parameter || nesting.in_word_brackets() {
                    stmt.push_dynamic_char(c);
                } else {
                    stmt.push_plain(c);
                }
            }
            // #1144: Bash finds the closing backtick before it reads the body, heredocs and all.
            '`' => {
                quote.mix();
                position.substitution(&word, in_word);
                finish_word(&mut words, &mut word, &mut in_word, &mut quote, &mut whole);
                stmt.mark_substitution();
                in_case |= begins_case(&words);
                push_command(
                    &mut commands,
                    &mut slots,
                    command_item(&mut words, &mut whole, marking),
                );
                let body = read_backticks(chars, false);
                commands.push(LexItem::Enter(ScopeKind::Substitution));
                commands.extend(backticks(&body, level));
                commands.push(LexItem::Exit);
                substitution_closed = true;
                quote.mix();
            }
            // #1144: `<(..)` and `>(..)` end where a `$(..)` would, heredocs ending at `EOF)` too.
            '(' if angle && nesting.takes_redirections() => {
                quote.mix();
                position.substitution(&word, in_word);
                finish_word(&mut words, &mut word, &mut in_word, &mut quote, &mut whole);
                stmt.mark_substitution();
                in_case |= begins_case(&words);
                push_command(
                    &mut commands,
                    &mut slots,
                    command_item(&mut words, &mut whole, marking),
                );
                let substitution = dollar_paren(chars, level, Run::ProcessSubstitution);
                commands.push(LexItem::Enter(ScopeKind::Subshell));
                commands.extend(substitution.items);
                commands.push(LexItem::Exit);
                substitution_closed = true;
                quote.mix();
                in_case |= substitution.in_case;
            }
            ';' | '&' | '|' | '\n' | '(' | ')' | '{' | '}' => {
                position.word_ends(&word, in_word);
                finish_word(&mut words, &mut word, &mut in_word, &mut quote, &mut whole);
                in_case |= begins_case(&words);
                let group = brace_is_reserved(&words);
                push_command(
                    &mut commands,
                    &mut slots,
                    command_item(&mut words, &mut whole, marking),
                );
                here_strings.end_command(&mut commands);
                position = CommandPosition::new();
                // #9270: separators inside `${..}` or `[..]` and `&` glued to redirections (`2>&1`, `&>log`) stay inside the statement.
                let in_word_brackets = nesting.in_word_brackets();
                let dup_amp = c == '&' && nesting.takes_redirections() && angle;
                let redir_amp = c == '&'
                    && nesting.takes_redirections()
                    && !angle
                    && chars.peek() == Some(&'>');
                if in_word_brackets {
                    stmt.push_bracket_char(c);
                } else if dup_amp {
                } else if redir_amp {
                    stmt.finish_word();
                    after_amp = true;
                } else {
                    end_statement(
                        &mut commands,
                        &mut stmt,
                        &mut statements,
                        &mut stmt_slot_start,
                        slots.len(),
                        marking,
                    );
                }
                match c {
                    '(' => {
                        commands.push(LexItem::Enter(ScopeKind::Subshell));
                        here_strings.open_scope();
                        let double = std::mem::take(&mut arithmetic_next);
                        nesting.open_paren(double || chars.peek() == Some(&'('));
                    }
                    // The `)` that closes this run's `$(..)`.
                    ')' if level.run.closer() == Some(')') && nesting.is_empty() => {
                        // `$(cat <<EOF)`: Bash 5.2 and later read the body
                        // behind this line, earlier ones run those lines.
                        if !heredocs.is_empty() {
                            commands.push(unreadable());
                        }
                        closed = true;
                        break;
                    }
                    ')' => {
                        commands.push(LexItem::Exit);
                        here_strings.close_scope();
                        nesting.close_paren();
                    }
                    '{' if group => open_groups += 1,
                    '}' if group => open_groups = open_groups.saturating_sub(1),
                    // A newline inside arithmetic or `${..}` is part of that
                    // expression: Bash begins no heredoc body there.
                    '\n' if nesting.takes_redirections() => {
                        consume_heredocs(chars, &mut heredocs, &mut commands, &mut stdin, level);
                    }
                    _ => {}
                }
            }
            c if c.is_whitespace() => {
                position.word_ends(&word, in_word);
                finish_word(&mut words, &mut word, &mut in_word, &mut quote, &mut whole);
                if nesting.in_word_brackets() {
                    stmt.push_bracket_char(c);
                } else {
                    stmt.finish_word();
                }
            }
            '#' if !in_word && !glued && nesting.takes_comments() => {
                // A comment runs to the end of the line.
                for inner in chars.by_ref() {
                    if inner == '\n' {
                        break;
                    }
                }
                heredoc_or_comment = true;
                in_case |= begins_case(&words);
                push_command(
                    &mut commands,
                    &mut slots,
                    command_item(&mut words, &mut whole, marking),
                );
                here_strings.end_command(&mut commands);
                position = CommandPosition::new();
                end_statement(
                    &mut commands,
                    &mut stmt,
                    &mut statements,
                    &mut stmt_slot_start,
                    slots.len(),
                    marking,
                );
                if nesting.takes_redirections() {
                    consume_heredocs(chars, &mut heredocs, &mut commands, &mut stdin, level);
                }
            }
            _ => {
                // #1144: Bash reads `name[..]` where an assignment may stand as an arithmetic subscript.
                if c == '[' && nesting.takes_redirections() && position.opens_subscript(&word) {
                    nesting.push(Nest::Bracket);
                }
                position.plain_char(&word, c);
                in_word = true;
                quote.mix();
                word.push(c);
                if nesting.in_parameter() {
                    stmt.push_dynamic_char(c);
                } else if nesting.in_bracket() || closed_bracket == ClosedBracket::Bracket {
                    stmt.push_bracket_char(c);
                } else if c == '$' {
                    match chars.peek().copied() {
                        Some(next) if next.is_ascii_alphabetic() || next == '_' => {
                            stmt.start_var_name();
                        }
                        Some(next)
                            if next.is_ascii_digit()
                                || matches!(next, '@' | '*' | '#' | '?' | '-' | '$' | '!') =>
                        {
                            stmt.start_special_var();
                        }
                        _ => stmt.push_plain('$'),
                    }
                } else {
                    stmt.push_plain(c);
                }
            }
        }
    }
    if !closed {
        finish_word(&mut words, &mut word, &mut in_word, &mut quote, &mut whole);
        push_command(
            &mut commands,
            &mut slots,
            command_item(&mut words, &mut whole, marking),
        );
        end_statement(
            &mut commands,
            &mut stmt,
            &mut statements,
            &mut stmt_slot_start,
            slots.len(),
            marking,
        );
    }
    commands.append(&mut here_strings.items);
    // #1144: Bash refuses a quote the text leaves open, which is also what a misread quote looks like.
    let marker = unreadable();
    if level.run == Run::Script && quote_unclosed && !commands.contains(&marker) {
        commands.push(marker);
    }
    Lexed {
        items: attach_stdin(commands, &slots, &stdin, &dups, statements),
        closed,
        in_case,
        heredoc_or_comment,
    }
}

/// #1144: whether `rest`, behind a `$`, opens a Bash 5.3 `${ ..; }` or `${| ..; }`.
fn opens_function_substitution(rest: &str) -> bool {
    let mut chars = rest.chars();
    chars.next() == Some('{') && chars.next().is_none_or(|c| c.is_whitespace() || c == '|')
}

/// #1144: whether a `}` behind these words of a simple command is a reserved word.
fn ends_function_substitution(words: &[String]) -> bool {
    match words {
        [] => true,
        [word] => matches!(word.as_str(), "fi" | "done" | "esac"),
        [first, .., last] => first == "[[" && last == "]]",
    }
}

/// #1144: whether a `{` or `}` behind these words begins or ends a group.
fn brace_is_reserved(words: &[String]) -> bool {
    words
        .iter()
        .all(|word| RESERVED_WORDS.contains(&word.as_str()) || word == "!")
}

/// #1144: Bash reads `name[` as an arithmetic subscript only where an assignment may stand.
/// #1144: that is a command's first word, or one behind assignments and reserved words.
struct CommandPosition {
    /// #1144: every word of the simple command so far is an assignment or a reserved word.
    open: bool,
    /// #1144: the word being read went on behind a substitution, and was judged at its opener.
    judged: bool,
    /// #1144: how many bytes at the start of the word being read came unquoted.
    plain: usize,
    previous: PositionWord,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PositionWord {
    Other,
    Time,
    Coproc,
}

impl CommandPosition {
    fn new() -> Self {
        Self {
            open: true,
            judged: false,
            plain: 0,
            previous: PositionWord::Other,
        }
    }

    fn plain_char(&mut self, word: &str, c: char) {
        if word.len() == self.plain {
            self.plain += c.len_utf8();
        }
    }

    fn opens_subscript(&self, word: &str) -> bool {
        self.open && !self.judged && self.plain == word.len() && is_name(word)
    }

    fn word_ends(&mut self, word: &str, in_word: bool) {
        if in_word && !self.judged {
            let unquoted = self.plain == word.len();
            let special = unquoted
                && ((self.previous == PositionWord::Time && word == "-p")
                    || (self.previous == PositionWord::Coproc && is_name(word)));
            self.open &= special || keeps_command_position(word, self.plain);
            self.previous = if self.open && unquoted {
                match word {
                    "time" => PositionWord::Time,
                    "coproc" => PositionWord::Coproc,
                    _ => PositionWord::Other,
                }
            } else {
                PositionWord::Other
            };
        }
        self.judged = false;
        self.plain = 0;
    }

    fn substitution(&mut self, word: &str, in_word: bool) {
        if !self.judged {
            self.open &= in_word && keeps_command_position(word, self.plain);
        }
        self.judged = true;
        self.plain = 0;
    }
}

fn is_name(word: &str) -> bool {
    !word.is_empty()
        && !word.starts_with(|c: char| c.is_ascii_digit())
        && word.chars().all(|c| c == '_' || c.is_ascii_alphanumeric())
}

/// #1144: an assignment or a reserved word, read unquoted where Bash needs it to be.
fn keeps_command_position(word: &str, plain: usize) -> bool {
    let unquoted = plain == word.len();
    let reserved = RESERVED_WORDS.contains(&word) || matches!(word, "!" | "time" | "coproc");
    (unquoted && reserved) || is_assignment_word(word, plain)
}

/// #1144: an assignment whose name and the character behind it are unquoted.
fn is_assignment_word(word: &str, plain: usize) -> bool {
    let name_end = word
        .find(|c: char| c != '_' && !c.is_ascii_alphanumeric())
        .unwrap_or(word.len());
    name_end < plain && is_assignment(word)
}

/// What a bracket the lexer has open holds (#1137).
enum Nest {
    /// `(`: a subshell, whose text is commands.
    Subshell,
    /// `((`, the `(` right behind `$(`, or a parenthesis inside any
    /// expression.
    Arithmetic,
    /// `${name`, closed by the next `}`.
    Parameter,
    /// `$[`, closed by its `]`.
    Bracket,
}

/// The brackets one run of [`lex`] has open, for one question: can a `<<`
/// here be a redirection (#1137)? Bash reads `((..))`, `$((..))`, `${..}` and
/// `$[..]` to their closing bracket as one expression. A `<<` in them is a
/// shift or plain text, never a heredoc, and a newline in them begins no
/// heredoc body. Their text is still lexed as commands, so nothing in it is
/// hidden, and `((cmd) )`, which Bash runs as nested subshells, loses only
/// its heredocs. Only its own closer closes an entry: on unbalanced text an
/// expression stays open and what follows is lexed as commands.
#[derive(Default)]
struct Nesting {
    open: Vec<Nest>,
    parameters: usize,
    brackets: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ClosedBracket {
    None,
    Parameter,
    Bracket,
}

impl Nesting {
    fn is_empty(&self) -> bool {
        self.open.is_empty()
    }

    fn push(&mut self, nest: Nest) {
        match nest {
            Nest::Parameter => self.parameters += 1,
            Nest::Bracket => self.brackets += 1,
            Nest::Subshell | Nest::Arithmetic => {}
        }
        self.open.push(nest);
    }

    fn pop(&mut self) -> Option<Nest> {
        let popped = self.open.pop()?;
        match popped {
            Nest::Parameter => self.parameters -= 1,
            Nest::Bracket => self.brackets -= 1,
            Nest::Subshell | Nest::Arithmetic => {}
        }
        Some(popped)
    }

    /// Whether a `<<` here is a redirection and a newline ends a command
    /// line.
    fn takes_redirections(&self) -> bool {
        matches!(self.open.last(), None | Some(Nest::Subshell))
    }

    /// Whether a `#` here can begin a comment: inside `${..}` and `$[..]` it
    /// is an operator or plain text.
    fn takes_comments(&self) -> bool {
        !matches!(self.open.last(), Some(Nest::Parameter | Nest::Bracket))
    }

    fn in_parameter(&self) -> bool {
        self.parameters > 0
    }

    fn in_bracket(&self) -> bool {
        self.brackets > 0
    }

    fn in_word_brackets(&self) -> bool {
        self.parameters > 0 || self.brackets > 0
    }

    /// A `(`. `double` is the first parenthesis of `((` or of `$((`.
    fn open_paren(&mut self, double: bool) {
        let arithmetic = double || !self.takes_redirections();
        self.push(if arithmetic {
            Nest::Arithmetic
        } else {
            Nest::Subshell
        });
    }

    /// A `)`. One inside `${..}` or `$[..]` is plain text and closes nothing.
    fn close_paren(&mut self) {
        if matches!(self.open.last(), Some(Nest::Subshell | Nest::Arithmetic)) {
            self.pop();
        }
    }

    /// The brackets that are word characters to the lexer: the `}` of `${`,
    /// and `[` and `]` inside `$[`, which Bash counts.
    fn word_bracket(&mut self, c: char) -> ClosedBracket {
        match (c, self.open.last()) {
            ('}', Some(Nest::Parameter)) => {
                self.pop();
                ClosedBracket::Parameter
            }
            (']', Some(Nest::Bracket)) => {
                self.pop();
                ClosedBracket::Bracket
            }
            ('[', Some(Nest::Bracket)) => {
                self.push(Nest::Bracket);
                ClosedBracket::None
            }
            _ => ClosedBracket::None,
        }
    }
}

/// One `$(..)` read by [`dollar_paren`].
struct DollarParen<'a> {
    /// The text between its parentheses.
    text: &'a str,
    items: Vec<LexItem>,
    /// Whether the lexer read it through its closing `)`.
    closed: bool,
    /// See [`Lexed::in_case`].
    in_case: bool,
    /// #1144: see [`Lexed::heredoc_or_comment`].
    heredoc_or_comment: bool,
}

/// #1137: lex one `$(..)` whose `$(` was just consumed through its `)`, in a nested run of [`lex`].
/// #1137: one with no closer, or nested too deep, runs to the end of the text and is [`unreadable`].
/// #1137: it takes every run around it along, so the one a whole text's run reads holds [`every_word`].
/// #1144: `run` is what the opener began: a `$(..)`, a `<(..)` or `>(..)`, or a `${ ..; }`.
fn dollar_paren<'a>(chars: &mut Cursor<'a>, level: Level, run: Run) -> DollarParen<'a> {
    let start = chars.rest();
    let mut lexed = lex_substitution(chars, level.inner(run));
    let read = &start[..start.len() - chars.rest().len()];
    if !lexed.closed {
        lexed.items.push(unreadable());
    }
    if !lexed.closed && level.run == Run::Script {
        lexed.items.extend(every_word(read));
    }
    let closer = run.closer().unwrap_or(')');
    let text = read.strip_suffix(closer).filter(|_| lexed.closed);
    DollarParen {
        text: text.unwrap_or(read),
        items: lexed.items,
        closed: lexed.closed,
        in_case: lexed.in_case,
        heredoc_or_comment: lexed.heredoc_or_comment,
    }
}

/// The run of [`lex`] over the inside of a `$(..)`. Past
/// [`MAX_SUBSTITUTION_DEPTH`] there is none: the rest of the text stays
/// unread and the substitution unclosed.
fn lex_substitution(chars: &mut Cursor<'_>, level: Level) -> Lexed {
    if level.depth <= MAX_SUBSTITUTION_DEPTH {
        return lex(chars, level);
    }
    chars.advance(chars.rest().len());
    Lexed {
        items: Vec::new(),
        closed: false,
        in_case: false,
        heredoc_or_comment: false,
    }
}

/// #1144: the commands of a backtick body: its own text, lexed one level deeper.
fn backticks(body: &str, level: Level) -> Vec<LexItem> {
    let inner = level.inner(Run::Script);
    if inner.depth <= MAX_SUBSTITUTION_DEPTH {
        return lex(&mut Cursor::new(body), inner).items;
    }
    let mut items = vec![unreadable()];
    items.extend(every_word(body));
    items
}

/// How many words of an unreadable text [`every_word`] gives arguments to,
/// which bounds what it puts out to a few times the text.
const EVERY_WORD_WITH_ARGUMENTS: usize = 4096;

/// The words of text the lexer could not read, with its quoting ignored, as
/// commands: each word is the program of one, with the seven words behind it
/// as its arguments. The command guard refuses the [`unreadable`] command; a
/// guard that does not ask for it (a container target runs no command guard)
/// still sees every program name in the text and the words next to it.
fn every_word(text: &str) -> Vec<LexItem> {
    let words: Vec<&str> = text
        .split(|c: char| c.is_whitespace() || "'\"`$()<>;&|{}\\".contains(c))
        .filter(|word| !word.is_empty())
        .collect();
    (0..words.len())
        .map(|at| {
            let arguments = if at < EVERY_WORD_WITH_ARGUMENTS { 7 } else { 0 };
            let end = words.len().min(at + 1 + arguments);
            let command = words[at..end].iter().map(|word| (*word).to_string());
            LexItem::Command(command.collect())
        })
        .collect()
}

/// The here-string substitutions [`lex_scopes`] has read and not yet put out
/// (#7591). Each goes out behind the last `Command` of the simple command
/// that holds its here-string, in the scope that command is in: the words on
/// either side of an unquoted substitution stay next to its `Enter` and
/// `Exit`, and a here-string before `$(..)` is not taken into it.
#[derive(Default)]
struct HereStrings {
    items: Vec<LexItem>,
    /// For each scope the lexer has open, the length of `items` when it
    /// opened: what came before belongs to a command outside that scope.
    opened_at: Vec<usize>,
}

impl HereStrings {
    fn open_scope(&mut self) {
        self.opened_at.push(self.items.len());
    }

    /// A simple command of the innermost open scope ended.
    fn end_command(&mut self, commands: &mut Vec<LexItem>) {
        let from = self.opened_at.last().copied().unwrap_or(0);
        commands.extend(self.items.drain(from.min(self.items.len())..));
    }

    /// A `)` with no scope open (a `case` pattern) closes nothing.
    fn close_scope(&mut self) {
        self.opened_at.pop();
    }
}

/// #7591: read a here-string word whose `<<<` was just consumed: data on standard input, no word.
/// #7591: Bash still runs each `$(..)` and backtick in it, and those go to `out` as input scopes.
/// #1144: so does a `${ ..; }`, which is unreadable ([`data_function_substitution`]).
fn here_string_word(chars: &mut Cursor<'_>, level: Level, out: &mut Vec<LexItem>) -> String {
    while chars.peek().is_some_and(|c| matches!(*c, ' ' | '\t')) {
        chars.next();
    }
    let start = chars.rest();
    while let Some(&c) = chars.peek() {
        if c.is_whitespace() || matches!(c, ';' | '&' | '|' | '<' | '>' | '(' | ')') {
            break;
        }
        chars.next();
        match c {
            '$' if chars.peek() == Some(&'\'') => {
                chars.next();
                if !skip_ansi_c_quoted(chars) {
                    out.push(unreadable());
                }
            }
            '\'' => {
                let mut closed = false;
                for inner in chars.by_ref() {
                    if inner == '\'' {
                        closed = true;
                        break;
                    }
                }
                if !closed {
                    out.push(unreadable());
                }
            }
            '"' => expansion_substitutions(chars, Some('"'), level, out),
            '\\' => {
                chars.next();
            }
            '$' if chars.peek() == Some(&'(') => {
                chars.next();
                dollar_paren_substitutions(chars, level, out);
            }
            '$' if opens_function_substitution(chars.rest()) => {
                chars.next();
                data_function_substitution(chars, level, out);
            }
            '`' => input_substitution(&read_backticks(chars, false), level, out),
            _ => {}
        }
    }
    let (text, readable) =
        crate::shell_input::unquote_word(&start[..start.len() - chars.rest().len()]);
    if !readable {
        out.push(unreadable());
    }
    out.push(LexItem::Data(text.clone()));
    text
}

/// #1149: skip the inside of a `$'..'` word whose `$'` was just consumed (a backslash protects the next character, so `\'` never ends it); whether its `'` closed it.
fn skip_ansi_c_quoted(chars: &mut Cursor<'_>) -> bool {
    while let Some(c) = chars.next() {
        match c {
            '\'' => return true,
            '\\' => {
                chars.next();
            }
            _ => {}
        }
    }
    false
}

/// Scan text that Bash expands the way it expands the inside of double
/// quotes: a double-quoted part of a here-string word up to its closing quote
/// (`closing`), an unquoted heredoc body, or an arithmetic expression. The
/// text is data; a backslash protects the next character, and each `$(..)`
/// and backtick substitution in it goes to `out`.
fn expansion_substitutions(
    chars: &mut Cursor<'_>,
    closing: Option<char>,
    level: Level,
    out: &mut Vec<LexItem>,
) {
    while let Some(c) = chars.next() {
        match c {
            c if Some(c) == closing => return,
            '\\' => {
                chars.next();
            }
            '$' if chars.peek() == Some(&'(') => {
                chars.next();
                dollar_paren_substitutions(chars, level, out);
            }
            '$' if opens_function_substitution(chars.rest()) => {
                chars.next();
                data_function_substitution(chars, level, out);
            }
            '`' => input_substitution(&read_backticks(chars, closing.is_some()), level, out),
            _ => {}
        }
    }
    if closing.is_some() {
        out.push(unreadable());
    }
}

/// #1144: a `${ ..; }` in data, whose `$` was just consumed: its commands, and the unreadable one.
/// #1144: Bash 5.2 reads it as a parameter expansion, and where that one ends decides what is data.
fn data_function_substitution(chars: &mut Cursor<'_>, level: Level, out: &mut Vec<LexItem>) {
    let substitution = dollar_paren(chars, level, Run::FunctionSubstitution);
    out.extend(substitution.items);
    out.push(unreadable());
}

/// The scopes of one `$(..)` in data (see [`expansion_substitutions`]) whose
/// `$(` was just consumed. An arithmetic expansion (`$(( 1 + 2 ))`) is not a
/// command: only the substitutions inside its expression run. Anything else
/// is a command substitution.
fn dollar_paren_substitutions(chars: &mut Cursor<'_>, level: Level, out: &mut Vec<LexItem>) {
    let substitution = dollar_paren(chars, level, Run::CommandSubstitution);
    // The text behind it is data here, so a `)` that may not be its own
    // leaves commands unseen.
    if substitution.in_case {
        out.push(unreadable());
    }
    let expression = arithmetic_expression(substitution.text).filter(|_| substitution.closed);
    let Some(expression) = expression else {
        out.push(LexItem::Enter(ScopeKind::InputSubstitution));
        out.extend(substitution.items);
        out.push(LexItem::Exit);
        return;
    };
    // One level deeper, like the nested run it stands for: the depth bounds
    // this recursion too.
    let inner = level.inner(Run::CommandSubstitution);
    expansion_substitutions(&mut Cursor::new(expression), None, inner, out);
}

/// The expression of an arithmetic expansion whose `$(..)` body is `body`
/// (`( 1 + 2 )` of `$(( 1 + 2 ))`). Bash reads `$((` as arithmetic only when
/// the parenthesis after `$(` closes right before the final `)`; `$((a); (b))`
/// and `$((a) )` are command substitutions that start with a subshell, and so
/// is anything this cannot tell apart (`None`).
fn arithmetic_expression(body: &str) -> Option<&str> {
    let inner = body.strip_prefix('(')?;
    let mut depth = 1usize;
    for (at, c) in inner.char_indices() {
        match c {
            '(' => depth += 1,
            ')' if depth == 1 => return (at + 1 == inner.len()).then_some(&inner[..at]),
            ')' => depth -= 1,
            _ => {}
        }
    }
    None
}

/// One backtick substitution of a here-string word or an unquoted heredoc
/// body: its commands, lexed with this same lexer, as a child scope.
fn input_substitution(body: &str, level: Level, out: &mut Vec<LexItem>) {
    out.push(LexItem::Enter(ScopeKind::InputSubstitution));
    out.extend(backticks(body, level));
    out.push(LexItem::Exit);
}

/// The body of a backtick substitution whose opening backtick was just
/// consumed, up to its closing backtick. Bash finds that backtick before it
/// reads the body, so no quote inside hides it. `` \` ``, `\\` and `\$` are
/// the escapes of the enclosing substitution; the body is what the inner
/// shell reads. An unterminated substitution runs to the end of the text.
/// #1144: inside double quotes `\"` is one of those escapes too.
fn read_backticks(chars: &mut Cursor<'_>, double_quoted: bool) -> String {
    let mut body = String::new();
    while let Some(c) = chars.next() {
        if c == '`' {
            break;
        }
        if c != '\\' {
            body.push(c);
            continue;
        }
        let Some(escaped) = chars.next() else {
            body.push(c);
            break;
        };
        let removed = matches!(escaped, '`' | '\\' | '$') || (double_quoted && escaped == '"');
        if !removed {
            body.push(c);
        }
        body.push(escaped);
    }
    body
}

/// Quote removal on the redirection word; quoting any part suppresses body
/// expansion. Delimiters are collected before bodies begin at the next newline.
fn heredoc_word(chars: &mut Cursor<'_>) -> (String, bool) {
    while chars.peek().is_some_and(|c| matches!(*c, ' ' | '\t')) {
        chars.next();
    }
    let mut delimiter = String::new();
    let mut quoted = false;
    while let Some(&c) = chars.peek() {
        if c.is_whitespace() || matches!(c, ';' | '&' | '|' | '<' | '>' | '(' | ')') {
            break;
        }
        chars.next();
        match c {
            '\'' | '"' => {
                quoted = true;
                while let Some(inner) = chars.next() {
                    if inner == c {
                        break;
                    }
                    if c == '"' && inner == '\\' {
                        if let Some(escaped) = chars.next() {
                            if !matches!(escaped, '$' | '`' | '"' | '\\' | '\n') {
                                delimiter.push('\\');
                            }
                            if escaped != '\n' {
                                delimiter.push(escaped);
                            }
                        }
                    } else {
                        delimiter.push(inner);
                    }
                }
            }
            '\\' => {
                quoted = true;
                if let Some(escaped) = chars.next() {
                    delimiter.push(escaped);
                }
            }
            _ => delimiter.push(c),
        }
    }
    (delimiter, quoted)
}

/// #1144: read the bodies of the pending `heredocs`, which begin at the line the lexer is at.
/// #1137: one that never ends takes the rest of the text, and [`dollar_paren`] reports its run unclosed.
/// #1144: in a nested run a line that begins with the delimiter and holds the run's closer ends one too.
fn consume_heredocs(
    chars: &mut Cursor<'_>,
    heredocs: &mut Vec<Heredoc>,
    commands: &mut Vec<LexItem>,
    stdin: &mut [StdinRecord],
    level: Level,
) {
    for (delimiter, strip_tabs, quoted, record) in heredocs.drain(..) {
        let mut body = String::new();
        let mut ended_at_eof = false;
        loop {
            let rest = chars.rest();
            let raw = rest.split('\n').next().unwrap_or(rest);
            let line = heredoc_text(raw, strip_tabs);
            if line == delimiter {
                chars.advance(raw.len() + 1);
                break;
            }
            let closes = level
                .run
                .closer()
                .is_some_and(|closer| closes_substitution(line, &delimiter, closer));
            if closes {
                // The body ends behind the delimiter; the rest of the line
                // stays for the lexer.
                chars.advance(raw.len() - line.len() + delimiter.len());
                break;
            }
            chars.advance(raw.len() + 1);
            body.push_str(line);
            body.push('\n');
            if chars.peek().is_none() {
                ended_at_eof = true;
                break;
            }
        }
        if !quoted {
            // Plain body text is data, but Bash executes command substitutions
            // in unquoted heredocs. Keep checking only those executable parts,
            // each as the child scope it runs in (#7591).
            expansion_substitutions(&mut Cursor::new(&body), None, level, commands);
        }
        if let Some(record) = record {
            stdin[record].text = if quoted {
                body.clone()
            } else {
                crate::shell_input::unescape_heredoc_body(&body)
            };
            stdin[record].unbound =
                ended_at_eof && crate::exec_stdin::eof_body_unbindable(&body, quoted);
        }
        commands.push(LexItem::Data(body));
    }
}

/// A body line as Bash compares it with the delimiter: `<<-` drops its
/// leading tabs.
fn heredoc_text(raw: &str, strip_tabs: bool) -> &str {
    if strip_tabs {
        return raw.trim_start_matches('\t');
    }
    raw
}

/// #1137: inside `$(..)` Bash 5.2 and later also end a heredoc at a line that
/// begins with the delimiter and has a `)` anywhere behind it (`EOF)`,
/// `EOF )"`, `EOF cmd)`). The body ends behind the delimiter and the rest of
/// that line is commands again.
/// #1144: a `<(..)` ends one the same way, and a `${ ..; }` at a `}` instead.
fn closes_substitution(line: &str, delimiter: &str, closer: char) -> bool {
    line.strip_prefix(delimiter)
        .is_some_and(|rest| rest.contains(closer))
}

#[cfg(test)]
mod tests {
    #[test]
    fn assignment_subscripts_follow_time_and_coproc_prefixes() {
        for command in ["time -p a[1<<2]=5\npkill x", "coproc N a[1<<2]=5\npkill x"] {
            assert_eq!(
                super::broad_kill_refusal(command),
                Some(super::BROAD_KILL_REFUSAL),
                "{command}"
            );
        }
    }

    #[test]
    fn unfinished_here_string_quotes_are_unreadable() {
        for command in ["cat <<< 'hello", "cat <<< \"hello"] {
            assert_eq!(
                super::unreadable_refusal(command),
                Some(super::UNREADABLE_REFUSAL),
                "{command}"
            );
        }
        assert_eq!(super::unreadable_refusal("cat <<< 'hello'"), None);
        assert!(super::UNREADABLE_REFUSAL.contains("${ ..; }"));
    }

    #[test]
    fn fish_escaped_single_quote_cannot_hide_code() {
        for command in [
            r#"fish -c "echo 'a\\'b' ; pkill x \\'""#,
            r#"fish -c "echo 'a\\'b' ; killall x \\'""#,
        ] {
            assert_eq!(super::unreadable_refusal(command), None, "{command}");
            assert_eq!(
                super::broad_kill_refusal(command),
                Some(super::BROAD_KILL_REFUSAL),
                "{command}"
            );
        }
        assert_eq!(super::unreadable_refusal("fish -c 'echo hello'"), None);
    }

    #[test]
    fn fish_script_the_scan_cannot_read_is_unreadable() {
        for command in [
            r#"fish -c "echo 'a\\'b""#,
            r#"fish -c "echo \"\$(echo 'a\\'b')\"""#,
        ] {
            assert_eq!(
                super::unreadable_refusal(command),
                Some(super::UNREADABLE_REFUSAL),
                "{command}"
            );
        }
    }

    #[test]
    fn fish_escaped_quote_followed_by_an_argument_is_allowed() {
        let command = r#"fish -c "rg -F 'it\\'s' README.md""#;
        assert_eq!(super::unreadable_refusal(command), None);
        assert_eq!(super::broad_kill_refusal(command), None);
    }

    #[test]
    fn fish_quote_in_a_substitution_comment_is_allowed() {
        let command = "fish -c 'echo \"$(echo hi # Example \" inside a comment\n)\"'";
        assert_eq!(super::unreadable_refusal(command), None);
        assert_eq!(super::broad_kill_refusal(command), None);
    }

    #[test]
    fn fish_escaped_single_quote_in_data_is_allowed() {
        for command in [
            r#"fish -c "printf '%s' 'O\\'Reilly\\'s'""#,
            r#"fish -c "echo hi # it\\'s""#,
            r#"grep -F "O'Reilly" <<< $'O\'Reilly'"#,
        ] {
            assert_eq!(super::unreadable_refusal(command), None, "{command}");
            assert_eq!(super::broad_kill_refusal(command), None, "{command}");
        }
    }

    #[test]
    fn code_behind_an_escaped_fish_quote_is_refused() {
        let command = r#"fish -c "printf '%s' 'O\\'Reilly\\'s'; pkill x \\'""#;
        assert_eq!(
            super::broad_kill_refusal(command),
            Some(super::BROAD_KILL_REFUSAL)
        );
    }

    #[test]
    fn ansi_c_here_string_words_are_scanned_decoded() {
        use super::{LexItem, lex_with_data};
        let data = |script: &str| {
            lex_with_data(script)
                .into_iter()
                .find_map(|item| match item {
                    LexItem::Data(text) => Some(text),
                    _ => None,
                })
        };
        assert_eq!(data(r"cat <<< $'.np\x6dr\143'").as_deref(), Some(".npmrc"));
        assert_eq!(
            data(r"cat <<< a$'A\n\t\\\''b").as_deref(),
            Some("aA\n\t\\'b")
        );
        assert_eq!(data(r"cat <<< $'\q\x'").as_deref(), Some(r"\q\x"));
        for command in [r"cat <<< $'a", r"cat <<< $'a\'"] {
            assert_eq!(
                super::unreadable_refusal(command),
                Some(super::UNREADABLE_REFUSAL),
                "{command}"
            );
        }
    }
    use super::*;

    fn refused(command: &str) -> bool {
        broad_kill_refusal(command).is_some()
    }

    /// Refused for the kill the lexer saw in it, not as unreadable.
    fn kill_refused(command: &str) -> bool {
        broad_kill_refusal(command) == Some(BROAD_KILL_REFUSAL)
    }

    #[test]
    fn the_1227_command_is_refused() {
        assert!(refused(
            r#"tail -5 /tmp/w1226/shard-other-04.log; pkill -f "run-rsid-test-shards.sh shard" ; sleep 2; systemd-run --user --collect --unit w1226-shards bash -c 'true'"#
        ));
    }

    #[test]
    fn pattern_and_name_killers_are_refused_in_any_command_position() {
        for command in [
            "pkill cargo",
            "pkill -9 -f rsi-rolling-land",
            "/usr/bin/pkill -u $USER rsid",
            "killall cargo",
            "killall5 -9",
            "sudo pkill x",
            "FOO=1 timeout 5 pkill x",
            "nice -n 5 killall x",
            "true && pkill x",
            "true || pkill x",
            "{ pkill x; }",
            "(pkill x)",
            "echo $(pkill x)",
            "echo `pkill x`",
            "bash -c 'pkill -f shard'",
            "sh -c \"sleep 1; killall cargo\"",
            "foo | xargs pkill",
            // A flag cluster ending in a value flag must not hide the program.
            "env -iu NAME pkill x",
            "env -iC /tmp pkill x",
            "sudo -iu root killall x",
        ] {
            assert!(refused(command), "{command}");
        }
    }

    #[test]
    fn kill_of_every_process_or_fed_by_pgrep_is_refused() {
        for command in [
            "kill -9 -1",
            "kill -TERM -1",
            "kill -s KILL -1",
            "kill -- -1",
            "kill $(pgrep -f run-rsid-test-shards)",
            "pgrep -f cargo | xargs kill",
            "pgrep -f cargo | xargs -r kill -9",
            "kill -9 `pidof cargo`",
        ] {
            assert!(refused(command), "{command}");
        }
    }

    #[test]
    fn systemctl_glob_or_slice_stops_are_refused_but_exact_units_are_allowed() {
        for command in [
            "systemctl --user stop 'seed-job-*'",
            "systemctl --user stop seed-job-*.service",
            "systemctl --user -t service stop 'rsi-scoped-test-*'",
            "systemctl --user kill --signal=KILL 'seed-job-?'",
            "systemctl --user stop seed-build.slice",
            "sudo systemctl --user restart 'rsi-*'",
        ] {
            assert!(refused(command), "{command}");
        }
        for command in [
            "systemctl --user stop seed-job-0123.service",
            "systemctl --user stop seed-job-0123 seed-scoped-test-0123",
            "systemctl --user status 'seed-job-*'",
            "systemctl --user list-units 'seed-job-*'",
        ] {
            assert!(!refused(command), "{command}");
        }
        // #9517: a unit of the old harness is not a seed agent's to stop, even named exactly.
        for command in [
            "systemctl --user stop rsi-scoped-test-0123",
            "systemctl --user stop rsid.service",
            "systemctl --user kill rsi-worker-0123.scope",
            "systemctl --user restart rsi-job-0123.service",
        ] {
            assert!(refused(command), "{command}");
        }
    }

    #[test]
    fn exact_pid_kills_and_pattern_text_are_allowed() {
        for command in [
            "kill 12345",
            "kill -9 12345",
            "kill -1 12345",
            "kill -TERM $child",
            "kill %1",
            "sleep 100 & pid=$!; kill $pid",
            "systemctl --user stop w1227-tests.service",
            "pgrep -af run-rsid-test-shards",
            "grep -n pkill scripts/cargo-slot",
            "echo 'do not pkill -f anything'",
            "git log --grep=\"killall\"",
            "rg 'kill -9 -1' docs/",
            "cargo test -p rsi-common kill_guard",
            "# pkill is refused\necho ok",
        ] {
            assert!(!refused(command), "{command}");
        }
    }

    /// #2288: Bash runs `$(..)` and backticks inside double quotes.
    #[test]
    fn substitutions_inside_double_quotes_are_scanned_recursively() {
        for command in [
            r#"echo "$(pkill x)""#,
            r#"printf '%s' "$(pkill -f shard)""#,
            r#"echo "`killall cargo`""#,
            r#"echo "a $(echo "b $(pkill x)") c""#,
            r#"echo "$(echo "x")"; pkill y"#,
            // A quote inside the body must not end the outer word early.
            r#"echo "$(echo '"')"; pkill y"#,
            r#"echo "$(echo "a)" && pkill x)""#,
            r#"echo "`echo \`pkill x\``""#,
            r#"kill "$(pgrep -f x)""#,
            r#"echo "$( (pkill x) )""#,
            r#"bash -c 'echo "$(pkill x)"'"#,
            r#"FOO="$(pkill x)" true"#,
        ] {
            assert!(refused(command), "{command}");
        }
    }

    #[test]
    fn quoted_text_that_only_looks_like_a_substitution_is_allowed() {
        for command in [
            r#"echo "pkill x""#,
            r#"echo "(pkill x)""#,
            r#"echo "\$(pkill x)""#,
            r#"echo "\`pkill x\`""#,
            r#"echo '$(pkill x)'"#,
            r#"echo "$(date +%F)" "$((1 + 2))" "`hostname`""#,
            r#"git commit -m "fix it's $(date)" && echo done"#,
            r#"echo "$(echo "a")" | wc -c"#,
        ] {
            assert!(!refused(command), "{command}");
        }
    }

    #[test]
    fn heredoc_data_is_allowed_with_shell_quote_removal_and_multiple_bodies() {
        for command in [
            "python3 <<'PY'\npkill = 'comment text'\nPY",
            "cat <<EOF\npkill x\nkillall y\nEOF\necho done",
            "cat <<\\EOF\n$(pkill x)\nEOF",
            "cat <<E'OF' # pkill comment\n$(pkill x)\nEOF",
            "cat <<-EOF\n\tpkill x\n\tEOF\necho done",
            "cat <<A <<'B B'\npkill x\nA\nkillall y\nB B",
            "cat <<EOF\n\\$(pkill x)\nEOF",
            "cat <<EOF\n$(printf '(')\npkill is data\nEOF",
            "cat <<''\npkill is data\n\necho done",
            "cat <<EOF\n$(( pkill ))\nEOF",
            "cat <<<'pkill x'",
        ] {
            assert!(!refused(command), "{command}");
        }
    }

    #[test]
    fn executable_commands_after_or_inside_unquoted_heredocs_are_refused() {
        for command in [
            "cat <<'EOF'\npkill is data\nEOF\npkill x",
            "cat <<-EOF\n\tpkill is data\n\tEOF\nsudo pkill x",
            "cat <<EOF; pkill x\ntext\nEOF",
            "cat <<EOF\n$(pkill x)\nEOF",
            "cat <<EOF\n`killall x`\nEOF",
            "cat <<EOF\n$(echo $(pkill x))\nEOF",
            "cat <<EOF\n$(( $(pkill x) + 1 ))\nEOF",
        ] {
            assert!(refused(command), "{command}");
        }
    }

    /// #7355: a reserved word before the command is not the program.
    #[test]
    fn a_reserved_word_before_the_command_does_not_hide_it() {
        for command in [
            "if true; then pkill -f rsid; fi",
            "while :; do killall x; done",
            "until false; do pkill x; done",
            "if x; then :; elif y; then pkill x; else :; fi",
            "if x; then :; else killall x; fi",
            "if x; then kill -9 -1; fi",
            "if pkill x; then :; fi",
        ] {
            assert!(refused(command), "{command}");
        }
        assert!(!refused("if true; then kill 123; fi"));
    }

    #[test]
    fn command_word_skips_leading_reserved_words_only() {
        let words = |text: &str| -> Vec<String> { text.split(' ').map(String::from).collect() };
        let then = words("then pkill -f x");
        assert_eq!(command_word(&then).map(|(p, _)| p), Some("pkill"));
        let nested = words("do if sudo killall x");
        assert_eq!(command_word(&nested).map(|(p, _)| p), Some("killall"));
        let path = words("./do pkill");
        assert_eq!(command_word(&path).map(|(p, _)| p), Some("do"));
        let argument = words("echo then do");
        assert_eq!(command_word(&argument).map(|(p, _)| p), Some("echo"));
        assert_eq!(command_word(&words("then")), None);
    }

    /// A compact picture of [`lex_scopes`]: `[words]` for a command, `(`,
    /// `$(`, `"$(` and `<$(` for the four kinds of scope, `)` for an exit,
    /// `[UNREADABLE]` for the [`unreadable`] command.
    fn lexed(script: &str) -> String {
        let items: Vec<String> = lex_scopes(script)
            .iter()
            .map(|item| match item {
                LexItem::Command(words) if words == &[UNREADABLE] => "[UNREADABLE]".to_string(),
                LexItem::Command(words) => format!("[{}]", words.join(" ")),
                LexItem::Enter(ScopeKind::Subshell) => "(".to_string(),
                LexItem::Enter(ScopeKind::Substitution) => "$(".to_string(),
                LexItem::Enter(ScopeKind::QuotedSubstitution) => "\"$(".to_string(),
                LexItem::Enter(ScopeKind::InputSubstitution) => "<$(".to_string(),
                LexItem::Exit => ")".to_string(),
                LexItem::Data(_)
                | LexItem::Stdin(_)
                | LexItem::StdinUnbound
                | LexItem::StdinNull
                | LexItem::StatementWords(_) => unreachable!(),
            })
            .collect();
        items.join(" ")
    }

    /// #7591: Bash runs the substitutions of a here-string word and of an
    /// unquoted heredoc body. Each is lexed as a child scope behind the
    /// command it feeds; the text around it stays data.
    #[test]
    fn here_string_and_heredoc_body_substitutions_are_input_scopes() {
        for (script, expected) in [
            // (1) A double-quoted here-string word.
            (r#"cat <<< "$(pkill -f x)""#, "[cat] <$( [pkill -f x] )"),
            (r#"cat <<< "$(<f)""#, "[cat] <$( [<f] )"),
            (r#"cat <<<"`pkill x`""#, "[cat] <$( [pkill x] )"),
            // (2) An unquoted one is a substitution, not a subshell.
            ("cat <<< $(<f)", "[cat] <$( [<f] )"),
            ("tee x <<<$(<f)", "[tee x] <$( [<f] )"),
            ("cat <<< `<f`", "[cat] <$( [<f] )"),
            (r#"cat <<< a$(b)"$(c)"'$(d)'"#, "[cat] <$( [b] ) <$( [c] )"),
            // (3) An unquoted heredoc body.
            (
                "cat <<EOF\n$(<f)\nEOF\necho done",
                "[cat] <$( [<f] ) [echo done]",
            ),
            (
                "cat <<EOF\n`a` $(b; c)\nEOF",
                "[cat] <$( [a] ) <$( [b] [c] ) []",
            ),
            // The word is data: it is no word of the command.
            ("cat <<< 'pkill x' -n", "[cat -n]"),
            (r#"cat <<<"pkill x""#, "[cat]"),
            (r#"cat <<< "\$(pkill x)""#, "[cat]"),
            // Arithmetic runs only the substitutions inside it; `$((a) )` is
            // a command substitution that starts with a subshell.
            ("cat <<< $((1 + 2))", "[cat]"),
            (r#"cat <<< "$(( $(a) + 1 ))""#, "[cat] <$( [a] )"),
            ("cat <<EOF\n$((a) )\nEOF", "[cat] <$( [] ( [a] ) [] ) []"),
            // The scope waits for the end of its simple command and stays in
            // that command's own scope, so the words around an unquoted
            // substitution keep their places next to its `Enter` and `Exit`.
            (
                r#"cat <<< "$(a)" $(b) c; d"#,
                "[cat] $( [b] ) [c] <$( [a] ) [d]",
            ),
            (r#"cat <<< "$(a)" `b` c"#, "[cat] $( [b] ) [c] <$( [a] )"),
            (
                r#"cat "$(q)" <<< "$(a)""#,
                "\"$( [q] ) [cat $(q)] <$( [a] )",
            ),
            (
                r#"echo $(cat <<< "$(a)") b"#,
                "[echo] $( [cat] <$( [a] ) ) [b]",
            ),
            (
                r#"(cat <<< "$(a)"; b) <<< "$(c)""#,
                "[] ( [cat] <$( [a] ) [b] ) [] <$( [c] )",
            ),
        ] {
            assert_eq!(lexed(script), expected, "{script}");
        }
    }

    /// #7591: a here-string or heredoc-body substitution is a child scope of
    /// [`scoped_commands`] too, so its `cd` does not reach the next command.
    #[test]
    fn input_substitutions_are_child_scopes_of_scoped_commands() {
        let command =
            |text: &str| Scoped::Command(text.split(' ').map(String::from).collect::<Vec<_>>());
        assert_eq!(
            scoped_commands("cat <<< \"$(cd /x && ls)\"; pwd"),
            vec![
                command("cat"),
                Scoped::Enter,
                command("cd /x"),
                command("ls"),
                Scoped::Exit,
                command("pwd"),
            ]
        );
        assert_eq!(
            scoped_commands("cat <<EOF\n$(cd /x)\nEOF\npwd"),
            vec![
                command("cat"),
                Scoped::Enter,
                command("cd /x"),
                Scoped::Exit,
                command("pwd"),
            ]
        );
        assert_eq!(
            simple_commands("cat <<< 'cd /x' <<< \"pkill y\""),
            vec![vec!["cat".to_string()]]
        );
    }

    /// #7591: the here-string forms that ran a pattern kill unseen.
    #[test]
    fn substitutions_in_here_strings_are_refused() {
        for command in [
            r#"cat <<< "$(pkill -f x)""#,
            r#"cat <<<"$(pkill x)""#,
            r#"cat <<< "`killall cargo`""#,
            "cat <<< $(pkill x)",
            "cat <<<$(pkill x)",
            "cat <<< `pkill x`",
            r#"cat <<< a"$(pkill x)"b"#,
            r#"cat <<< "$(echo "$(pkill x)")""#,
            r#"cat <<< "$(( $(pkill x) + 1 ))""#,
            r#"echo $(cat <<< "$(pkill x)")"#,
            r#"echo "$(cat <<< "$(pkill x)")""#,
            r#"xargs kill <<< "$(pgrep -f x)""#,
            r#"bash -c 'cat <<< "$(pkill x)"'"#,
            // A here-string does not hide what follows it.
            "cat <<< x; pkill y",
            r#"cat <<< "$(date)" && pkill y"#,
            "echo `cat <<< x`; pkill y",
            // `$((cmd) )` and `$((cmd); (cmd))` are command substitutions.
            "cat <<EOF\n$((pkill x) )\nEOF",
            "cat <<< $((pkill x); (true))",
        ] {
            assert!(refused(command), "{command}");
        }
    }

    #[test]
    fn here_string_data_is_allowed() {
        for command in [
            "cat <<< 'text'",
            "cat <<<'pkill x'",
            r#"cat <<< "pkill x""#,
            r#"cat <<< "\$(pkill x)""#,
            "cat <<< '$(pkill x)'",
            r#"cat <<< "$(( pkill ))""#,
            "cat <<< $((1 + 2))",
            r#"cat <<< "$(date)" && echo done"#,
            "git commit -m \"$(cat <<'EOF'\nfix: x\n\npkill is data\nEOF\n)\"",
        ] {
            assert!(!refused(command), "{command}");
        }
    }

    /// #1137 shape A: a `<<` inside arithmetic or `${..}` is a shift or
    /// plain text, so the lines behind it are still commands. The expression
    /// is lexed as commands, and a newline in it begins no heredoc body.
    #[test]
    fn a_shift_in_an_expression_opens_no_heredoc() {
        for (script, expected) in [
            (
                "echo $((1<<3))\npkill x",
                "[echo] $( [] ( [1<<3] ) [] ) [] [pkill x]",
            ),
            (
                "(( x = 1 << 3 ))\npkill y",
                "[] ( [] ( [x = 1 << 3] ) [] ) [] [pkill y]",
            ),
            (
                "echo \"$((1<<3))\"\npkill x",
                "\"$( [] ( [1<<3] ) [] ) [echo $((1<<3))] [pkill x]",
            ),
            ("echo ${x:1<<2}\npkill y", "[echo ${x:1<<2}] [pkill y]"),
            ("echo ${x:-<<EOF}\npkill y", "[echo ${x:-<<EOF}] [pkill y]"),
            // `${ cmd; }` holds commands, so its `<<` is a heredoc.
            // #1144: Bash 5.2 sees no heredoc in it, so it is unreadable.
            (
                "x=${ cat <<EOF\nit's\nEOF\n}; pkill y",
                "[x=] [cat] [] [UNREADABLE] [] [pkill y]",
            ),
            ("echo $[a[1]<<3]\npkill y", "[echo $[a[1]<<3]] [pkill y]"),
            // A command substitution inside the expression holds commands
            // again, and its heredoc is one.
            (
                "echo $(( $(cat <<E\n4\nE\n) << 1 ))",
                "[echo] $( [] ( [] $( [cat] [] ) [<< 1] ) [] ) []",
            ),
            // The body of the heredoc before it begins behind the line that
            // ends the expression.
            (
                "cat <<EOF; (( x = 1 +\n2 ))\nbody\nEOF\npkill y",
                "[cat] [] ( [] ( [x = 1 +] [2] ) [] ) [] [pkill y]",
            ),
            // Outside an expression `<<` is a heredoc, whatever its word.
            ("cat <<3\npkill x\n3\necho done", "[cat] [echo done]"),
            (
                "( (cat <<EOF\npkill x\nEOF\n) )",
                "[] ( [] ( [cat] [] ) [] ) []",
            ),
            // `$((cmd) )` is a command substitution to Bash. It is lexed as
            // commands without its heredoc: nothing in it is hidden.
            (
                "echo $((cat <<EOF\nhi\nEOF\n) )",
                "[echo] $( [] ( [cat <<EOF] [hi] [EOF] [] ) [] ) []",
            ),
        ] {
            assert_eq!(lexed(script), expected, "{script}");
        }
    }

    /// #1137 shape A: the forms that ran a pattern kill unseen.
    #[test]
    fn commands_after_an_arithmetic_shift_are_refused() {
        for command in [
            "echo $((1<<3))\npkill x",
            "(( x = 1 << 3 ))\npkill y",
            "echo \"$((1<<3))\"\npkill x",
            "x=$(( y <<= 2 ))\nkillall z",
            "echo $((1 <<- 3))\npkill x",
            "for ((i = 0; i < 1 << 3; i++)); do :; done\npkill x",
            "if (( 1 << 2 > 3 )); then :; fi\npkill x",
            "echo $(( $(echo 1) << 3 ))\npkill y",
            "echo ${x:1<<2}\npkill y",
            "echo $[1<<3]\npkill y",
            "cat <<< $((1<<3))\npkill y",
            "cat <<EOF\n$((1<<3))\nEOF\npkill y",
            "cat <<EOF; echo $((1 +\n2))\nbody\nEOF\npkill y",
            "bash -c 'echo $((1<<3))\npkill x'",
        ] {
            assert!(kill_refused(command), "{command}");
        }
    }

    #[test]
    fn arithmetic_shifts_and_real_heredocs_stay_allowed() {
        for command in [
            "echo $((1<<3))",
            "echo $((1<<3))\necho done",
            "(( x = 1 << 3 )); echo $x",
            "x=$((1<<3)); y=$(( x << 1 ))\necho $x $y",
            "cat <<EOF\npkill x\nkillall y\nEOF\necho $((1<<3))",
            "echo $((1<<3))\ncat <<EOF\npkill is data\nEOF",
            // Bash does read these `<<` as heredocs.
            "cat <<3\npkill is data\n3",
            "let x=1<<3\npkill is data\n3",
            "( (cat <<EOF\npkill is data\nEOF\n) ); echo done",
            // A command substitution inside an expression has heredocs.
            "echo $(( $(cat <<EOF\npkill is data\nEOF\n) << 1 ))",
            "echo ${x:-$(cat <<EOF\npkill is data\nEOF\n)}",
        ] {
            assert!(!refused(command), "{command}");
        }
    }

    /// #1137 shape B: a `$(..)` ends where the lexer's own run over it ends,
    /// so a heredoc, a comment or a quote inside it hides nothing behind its
    /// `)`.
    #[test]
    fn a_substitution_ends_where_its_heredocs_and_comments_let_it() {
        for (script, expected) in [
            (
                "git commit -m \"$(cat <<'EOF'\nfix: don't\nEOF\n)\" && pkill x",
                "\"$( [cat] [] ) [git commit -m $(cat <<'EOF'\nfix: don't\nEOF\n)] [] [pkill x]",
            ),
            (
                "echo \"$(echo hi # it's\n)\"; pkill x",
                "\"$( [echo hi] [] ) [echo $(echo hi # it's\n)] [pkill x]",
            ),
            // Inside `$(..)` Bash ends a heredoc at `EOF)` too, and what
            // follows the delimiter on that line is commands.
            (
                "x=$(cat <<EOF\nfoo\nEOF)\npkill x",
                "[x=] $( [cat] [] ) [] [pkill x]",
            ),
            (
                "x=$( (cat <<EOF\nfoo\nEOF) )\npkill x",
                "[x=] $( [] ( [cat] [] ) [] ) [] [pkill x]",
            ),
            (
                "x=$(cat <<EOF\nfoo\nEOF echo a)",
                "[x=] $( [cat] [echo a] ) []",
            ),
            // A newline inside the substitution begins no body of a heredoc
            // of the command around it.
            (
                "cat <<EOF $(echo a\necho b)\nbody\nEOF\npkill x",
                "[cat] $( [echo a] [echo b] ) [] [pkill x]",
            ),
            // A `#` right behind a substitution goes on with the word.
            (
                "echo $(date)#tag; pkill x",
                "[echo] $( [date] ) [#tag] [pkill x]",
            ),
            (
                "echo `date`#tag; pkill x",
                "[echo] $( [date] ) [#tag] [pkill x]",
            ),
            // Inside `${..}` a `#` is an operator, and in `$'..'` a
            // backslash protects the quote.
            ("echo ${x/ #/y}; pkill z", "[echo ${x/ #/y}] [pkill z]"),
            ("echo $'it\\'s' $(date)", "[echo it's] $( [date] ) []"),
        ] {
            assert_eq!(lexed(script), expected, "{script}");
        }
    }

    /// #1137 shape B: the commit form, where a quote in the message hid the
    /// rest of the command line, and its neighbours.
    #[test]
    fn commands_after_a_heredoc_inside_a_substitution_are_refused() {
        for command in [
            "git commit -m \"$(cat <<'EOF'\nfix: don't\nEOF\n)\" && pkill x",
            "git commit -m \"$(cat <<'EOF'\nsay \"hi\nEOF\n)\" && pkill x",
            "git commit -m \"$(cat <<EOF\nfix: don't\nEOF\n)\" && pkill x",
            "git commit -m \"$(cat <<EOF\nsay \"hi\nEOF\n)\" && pkill x",
            "git commit -m \"$(cat <<'EOF'\nfix: don't\nEOF\n)\"\npkill x",
            "git commit -m \"$(cat <<-'EOF'\n\tfix: don't\n\tEOF\n)\" && pkill x",
            "git commit -m \"$(cat <<'EOF'\nfix: don't\nEOF)\" && pkill x",
            "git commit -m \"$(cat <<'A' <<'B'\na'\nA\nb\"\nB\n)\" && pkill x",
            "bash -c 'git commit -m \"$(cat <<EOF\nit'\\''s\nEOF\n)\" && pkill x'",
            // The substitutions of an unquoted body still run.
            "git commit -m \"$(cat <<EOF\n$(pkill x)\nEOF\n)\"",
            // The same heredoc in a here-string word and in a heredoc body.
            "cat <<< \"$(cat <<'EOF'\nit's\nEOF\n)\"; pkill x",
            "cat <<X\n$(cat <<'EOF'\nit's\nEOF\n)\nX\npkill x",
            // A comment inside the substitution.
            "echo \"$(echo hi # it's\n)\"; pkill x",
            // `EOF)` ends the heredoc inside `$(..)`.
            "x=$(cat <<EOF\nfoo\nEOF)\npkill x",
            "x=$( (cat <<EOF\nfoo\nEOF) )\npkill x",
            "x=$(cat <<EOF\nfoo\nEOF pkill y)",
            // A heredoc of the outer command does not swallow the inside.
            "cat <<EOF $(echo a\npkill x)\nbody\nEOF",
            // No comment begins right behind a substitution, in `${..}` or
            // behind `\'` in `$'..'`.
            "echo \"$(echo $(date)#tag)\"; pkill x",
            "echo $(date)#tag; pkill x",
            "echo `date`#tag; pkill x",
            "echo \"$(echo ${x/ #/y})\"; pkill z",
            "echo \"$(printf $'it\\'s')\"; pkill x",
            // Behind an unquoted `$(..)` the rest of a `case` is commands.
            "x=$(case a in a) pkill x;; esac)",
        ] {
            assert!(kill_refused(command), "{command}");
        }
    }

    #[test]
    fn a_heredoc_inside_a_substitution_with_nothing_after_it_is_allowed() {
        for command in [
            "git commit -m \"$(cat <<'EOF'\nfix: don't\nEOF\n)\"",
            "git commit -m \"$(cat <<'EOF'\nfix: don't pkill, \"killall\" (kill -9 -1)\n\npkill is data\nEOF\n)\"",
            "git commit -m \"$(cat <<'EOF'\nfix: don't\nEOF\n)\" && echo done",
            "git commit -m \"$(cat <<EOF\nfix: don't\nEOF\n)\"; git log -1",
            "git commit -m \"$(cat <<'EOF'\nfix: don't\nEOF)\"",
            "git commit -m \"$(cat <<'EOF'\n)\npkill is data\nEOF\n)\"",
            "gh pr create --body \"$(cat <<'EOF'\n## Summary\n- it's `pkill`-free\nEOF\n)\"",
            "x=$(cat <<EOF\npkill is data\nEOF)\necho done",
            "cat <<EOF\npkill x\nkillall y\nEOF",
            "echo \"$(echo $(date)#tag)\" \"$(printf $'it\\'s')\"",
            "x=$(case a in a) echo 1;; *) echo 2;; esac); echo done",
            "case $x in a) echo 1;; esac; echo \"$(date)\"",
            // `case` as an argument begins no `case` statement.
            "echo \"$(grep -c case f)\" \"$(echo case)\"",
        ] {
            assert!(!refused(command), "{command}");
        }
    }

    /// #1137: where the lexer cannot read a `$(..)` it puts out the
    /// [`unreadable`] command in it instead of guessing. Behind that command
    /// come the words of an unclosed one, each with the words after it, for
    /// the guards that do not ask for it.
    #[test]
    fn a_substitution_the_lexer_cannot_read_is_marked() {
        for (script, expected) in [
            // No closing `)`.
            (
                "echo $(echo a",
                "[echo] $( [echo a] [UNREADABLE] [echo a] [a] ) []",
            ),
            // A heredoc that never ends takes the rest of the text.
            (
                "echo \"$(cat <<EOF\nfoo\n)\"; pkill x",
                "\"$( [cat] [] [UNREADABLE] [cat EOF foo pkill x] [EOF foo pkill x] [foo pkill x] \
                 [pkill x] [x] ) [echo $(cat <<EOF\nfoo\n)\"; pkill x)]",
            ),
            // So does a comment that holds the `)`.
            (
                "echo \"$(date # now)\"; pkill x",
                "\"$( [date] [] [UNREADABLE] [date # now pkill x] [# now pkill x] [now pkill x] \
                 [pkill x] [x] ) [echo $(date # now)\"; pkill x)]",
            ),
            // A heredoc whose `$(..)` closes before its body begins: Bash
            // 5.2 and later read the body behind the line, earlier ones run
            // those lines. They are lexed as commands.
            (
                "x=$(cat <<EOF)\npkill is data\nEOF\necho done",
                "[x=] $( [cat] [UNREADABLE] ) [] [pkill is data] [EOF] [echo done]",
            ),
            // The `)` of a `case` pattern reads as the closing one. Inside
            // double quotes the rest would be text, so any `case` there is
            // unreadable; unquoted, the rest is lexed as commands.
            (
                "echo \"$(case a in a) pkill x;; esac)\"",
                "\"$( [case a in a] ) [UNREADABLE] [echo $(case a in a) pkill x;; esac)]",
            ),
            (
                "echo \"$(case a in (a) :;; b|esac) pkill x;; esac)\"",
                "\"$( [case a in] ( [a] ) [:] [] [b] [esac] ) [UNREADABLE] \
                 [echo $(case a in (a) :;; b|esac) pkill x;; esac)]",
            ),
            (
                "x=$(case a in a) pkill x;; esac)",
                "[x=] $( [case a in a] ) [pkill x] [] [esac] ) []",
            ),
        ] {
            assert_eq!(lexed(script), expected, "{script}");
        }
    }

    /// #1137: a command with a `$(..)` the lexer cannot read is refused and
    /// told why, whatever else it holds.
    #[test]
    fn a_command_with_an_unreadable_substitution_is_refused() {
        for command in [
            "echo $(echo a",
            "echo \"$(echo a\"",
            "echo \"$(cat <<EOF\nfoo\n)\" && echo done",
            "echo \"$(cat <<EOF\nfoo\n)\"; echo done\nEOF",
            "echo \"$(date # now)\"; echo done",
            "echo \"$(echo ${x:-a)\"; echo done",
            "x=$(cat <<EOF)\necho data\nEOF\necho done",
            "x=\"$(cat <<EOF)\"\necho data\nEOF",
            "cat <<< $((1+2",
            "bash -c 'echo $(echo a'",
            "echo \"$(case a in a) echo 1;; esac)\"; echo done",
            "echo \"$(case a in (a) echo 1;; esac)\"; echo done",
            "echo \"$(case a in (a) :;; b|esac) pkill x;; esac)\"",
            "echo \"$(if true; then case a in a) echo 1;; esac; fi)\"",
            "echo \"$(coproc case a in a) echo 1;; esac)\"",
            "echo \"$(coproc job case a in a) echo 1;; esac)\"",
            "echo \"$(if true; then coproc case a in a) echo 1;; esac; fi)\"",
            "echo \"$(while :; do coproc job case a in a) echo 1;; esac; done)\"",
            "echo \"$(echo $(case a in a) echo 1;; esac); echo b)\"",
            "cat <<< \"$(case a in a) echo 1;; esac)\"",
            "cat <<EOF\n$(case a in a) echo 1;; esac)\nEOF",
        ] {
            assert_eq!(
                broad_kill_refusal(command),
                Some(UNREADABLE_REFUSAL),
                "{command}"
            );
            assert_eq!(
                unreadable_refusal(command),
                Some(UNREADABLE_REFUSAL),
                "{command}"
            );
        }
    }

    /// #1144: the unreadable verdict alone, for a caller that runs the other
    /// guards without the kill guard. It holds whatever kill stands before
    /// the `$(..)`, and it is no kill guard: a command the lexer can read is
    /// passed, a kill too.
    #[test]
    fn the_unreadable_verdict_stands_without_the_kill_guard() {
        let killed_first = "pkill x; echo $(echo a";
        assert!(kill_refused(killed_first));
        assert_eq!(unreadable_refusal(killed_first), Some(UNREADABLE_REFUSAL));
        for command in [
            "echo $(echo a)",
            "echo \"$(date)\"",
            "echo '$(echo a'",
            "x=$(case a in a) echo 1;; esac)",
            "case \"$(uname)\" in Linux) echo l;; esac",
            "cat <<'EOF'\n$(echo a\nEOF",
            "pkill x",
            "bash -c 'pkill -f shard'",
            "kill $(pgrep -f x)",
        ] {
            assert_eq!(unreadable_refusal(command), None, "{command}");
        }
    }

    /// #7888: a backtick substitution the lexer cannot read is refused, and the refusal names backticks and the fix.
    #[test]
    fn an_unreadable_backtick_substitution_is_refused_with_text_naming_backticks() {
        let command = "node -e \"const s=`$(echo a`\"";
        assert_eq!(broad_kill_refusal(command), Some(UNREADABLE_REFUSAL));
        assert!(UNREADABLE_REFUSAL.contains("backtick"));
        assert!(UNREADABLE_REFUSAL.contains("node file.js"));
    }

    /// #7888: a backtick inside single quotes is literal text, as the shell reads it.
    #[test]
    fn backticks_inside_single_quotes_are_literal() {
        for command in [
            "node -e 'const s=`a(b)`;'",
            "node -e 'const s=`a(b)`; console.log(`x ${s} (y)`)'",
            "node -e 'console.log(`a`, `b(`)'",
        ] {
            assert_eq!(broad_kill_refusal(command), None, "{command}");
            assert_eq!(unreadable_refusal(command), None, "{command}");
        }
    }

    /// #1147: a `-c` flag cluster (`bash -lc`, `sh -ec`) runs a script the kill guard and the unreadable verdict read.
    #[test]
    fn the_script_of_a_shell_flag_cluster_is_read_like_a_plain_c_script() {
        for command in [
            "bash -lc 'echo \"$(case a in a) aws sts get-session-token;; esac)\"'",
            "sh -ec 'echo $(echo a'",
            "zsh -xc \"bash -lc 'echo \\$(echo a'\"",
        ] {
            assert_eq!(
                broad_kill_refusal(command),
                Some(UNREADABLE_REFUSAL),
                "{command}"
            );
            assert_eq!(
                unreadable_refusal(command),
                Some(UNREADABLE_REFUSAL),
                "{command}"
            );
        }
        for command in [
            "bash -lc 'pkill x'",
            "sh -ec 'killall y'",
            "bash -lc \"sh -ec 'pkill -f shard'\"",
        ] {
            assert_eq!(
                broad_kill_refusal(command),
                Some(BROAD_KILL_REFUSAL),
                "{command}"
            );
        }
        for command in [
            "bash -lc 'echo ok'",
            "sh -ec 'kill 1234'",
            "bash -lc 'echo \"$(date)\"'",
        ] {
            assert_eq!(broad_kill_refusal(command), None, "{command}");
            assert_eq!(unreadable_refusal(command), None, "{command}");
        }
    }

    /// #1152: `eval` runs its joined arguments as a script of the same shell, read by the kill guard and the unreadable verdict.
    #[test]
    fn the_script_eval_runs_is_read_as_part_of_its_shell() {
        for command in [
            "eval 'pkill -f shard'",
            "eval pkill x",
            "bash -lc \"eval 'killall y'\"",
            "eval 'pkill -f \"run-rsid-test-shards.sh shard\"'",
            "eval pkill -f shard",
            "echo start; eval 'killall cargo' && echo done",
            "command eval 'kill -9 -1'",
            "eval \"kill $(pgrep -f shard)\"",
            "eval 'pgrep -f shard | xargs kill'",
            "eval 'systemctl --user stop seed-job-*'",
            "eval \"eval 'pkill x'\"",
            "if true; then eval 'pkill x'; fi",
            "pgrep -f shard | while read p; do eval \"kill $p\"; done",
            "eval 'pgrep -f shard' | xargs kill",
            "pids=$(pgrep -f shard); eval \"eval 'kill $pids'\"",
        ] {
            assert_eq!(
                broad_kill_refusal(command),
                Some(BROAD_KILL_REFUSAL),
                "{command}"
            );
        }
        let script = "echo \"$(case a in a) echo 1;; esac)\"";
        for command in [
            format!("eval '{script}'"),
            format!(
                "bash -lc \"eval '{}'\"",
                script.replace('"', "\\\"").replace('$', "\\$")
            ),
            format!("eval 'echo ok; {script}'"),
        ] {
            assert_eq!(
                broad_kill_refusal(&command),
                Some(UNREADABLE_REFUSAL),
                "{command}"
            );
            assert_eq!(
                unreadable_refusal(&command),
                Some(UNREADABLE_REFUSAL),
                "{command}"
            );
        }
        for command in [
            "eval \"$(ssh-agent -s)\"",
            "eval 'echo ok'",
            "eval 'kill 1234'",
            "eval \"$(direnv export bash)\"",
            "eval 'echo \"pkill -f shard\"'",
            "eval",
            "bash -lc \"eval 'kill 1234'\"",
            "echo eval pkill x",
            "eval 'pgrep -af shard'",
            "sleep 100 & pid=$!; eval \"kill $pid\"",
        ] {
            assert_eq!(broad_kill_refusal(command), None, "{command}");
            assert_eq!(unreadable_refusal(command), None, "{command}");
        }
    }

    /// #7731: Bash's `eval` drops one leading `--`; the command behind it is the one the guard classifies.
    #[test]
    fn eval_is_read_behind_its_option_terminator() {
        for command in [
            "eval -- 'pkill -f x'",
            "eval -- pkill x",
            "command eval -- 'killall y'",
            "bash -lc \"eval -- 'pkill x'\"",
            "eval -- 'kill -9 -1'",
            "eval -- 'pgrep -f x | xargs kill'",
            "eval -- \"eval -- 'pkill x'\"",
        ] {
            assert_eq!(
                broad_kill_refusal(command),
                Some(BROAD_KILL_REFUSAL),
                "{command}"
            );
        }
        for command in [
            "eval -- 'echo $(echo a'",
            "bash -c \"eval -- 'echo \\$(echo a'\"",
        ] {
            assert_eq!(
                broad_kill_refusal(command),
                Some(UNREADABLE_REFUSAL),
                "{command}"
            );
            assert_eq!(
                unreadable_refusal(command),
                Some(UNREADABLE_REFUSAL),
                "{command}"
            );
        }
        for command in [
            "eval -- 'printf ok'",
            "eval --",
            "eval -- 'kill 1234'",
            "eval -- \"$(ssh-agent -s)\"",
            "eval -- -- pkill x",
        ] {
            assert_eq!(broad_kill_refusal(command), None, "{command}");
            assert_eq!(unreadable_refusal(command), None, "{command}");
        }
    }

    /// #7731: a shell's script is the first operand behind its options, and `-c` counts only inside the option clusters before it.
    #[test]
    fn a_shell_script_is_found_at_its_option_and_operand_boundaries() {
        for command in [
            "bash -o posix -c 'pkill -f x'",
            "bash +o posix -c 'pkill -f x'",
            "bash -O extglob -c 'killall x'",
            "bash -eo pipefail -c 'pkill x'",
            "bash --rcfile /dev/null -c 'pkill x'",
            "bash --init-file /dev/null -lc 'pkill x'",
            "bash --rcfile -lc -c 'pkill -f x'",
            "bash --init-file -c -c 'pkill -f x'",
            "bash --norc --noprofile -c 'pkill x'",
            "bash -c -l 'pkill x'",
            "bash -c -- 'pkill x'",
            "bash -c 'pkill x' arg0 -x",
            "sh -ec 'pkill x' -- y",
            "bash -s -c 'pkill x'",
        ] {
            assert_eq!(
                broad_kill_refusal(command),
                Some(BROAD_KILL_REFUSAL),
                "{command}"
            );
        }
        for command in [
            "bash --rcfile -lc -c 'echo $(echo a'",
            "bash -o posix -c 'echo $(echo a'",
        ] {
            assert_eq!(
                broad_kill_refusal(command),
                Some(UNREADABLE_REFUSAL),
                "{command}"
            );
            assert_eq!(
                unreadable_refusal(command),
                Some(UNREADABLE_REFUSAL),
                "{command}"
            );
        }
        for command in [
            "bash -- /dev/null -lc \"Today's build\"",
            "bash /dev/null -lc \"Today's build\"",
            "bash script.sh -c 'pkill x'",
            "bash -s -- -c 'pkill x'",
            "bash - -c 'pkill x'",
            "bash -o posix script.sh -c \"Today's build\"",
            "bash -o posix -c 'echo ok'",
            "bash --rcfile -lc -c 'echo ok'",
        ] {
            assert_eq!(broad_kill_refusal(command), None, "{command}");
            assert_eq!(unreadable_refusal(command), None, "{command}");
        }
    }

    /// #7731: sh and dash are read by the same option grammar as bash, by program name, path or wrapper.
    #[test]
    fn sh_and_dash_are_read_by_the_option_grammar_too() {
        for command in [
            "sh -o posix -c 'pkill -f x'",
            "dash --rcfile -lc -c 'pkill -f x'",
            "/bin/sh -c -l 'pkill x'",
            "env dash -eo pipefail -c 'pkill x'",
        ] {
            assert_eq!(
                broad_kill_refusal(command),
                Some(BROAD_KILL_REFUSAL),
                "{command}"
            );
        }
        for command in [
            "sh -- /dev/null -lc \"Today's build\"",
            "dash script.sh -c 'pkill x'",
            "/usr/bin/bash /dev/null -lc \"Today's build\"",
        ] {
            assert_eq!(broad_kill_refusal(command), None, "{command}");
            assert_eq!(unreadable_refusal(command), None, "{command}");
        }
    }

    /// #7731: a shell whose option grammar is not read keeps the word after any `-c`, so an option argument before `-c` cannot hide the script.
    #[test]
    fn a_shell_without_a_read_grammar_keeps_the_word_after_any_command_flag() {
        for command in [
            "fish -C init -c 'pkill -f x'",
            "fish -C init -c 'killall x'",
            "fish -d 3 -c 'pkill x'",
            "fish -p file -lc 'pkill x'",
            "env fish -C init -c 'pkill -f x'",
            "/usr/bin/fish -C init -c 'pkill -f x'",
            "bash -c \"fish -C init -c 'pkill -f x'\"",
            "ksh -o posix -c 'pkill x'",
            "zsh -o posix -c 'pkill x'",
            "zsh +o posix -lc 'pkill x'",
            "zsh script.sh -c 'pkill x'",
        ] {
            assert_eq!(
                broad_kill_refusal(command),
                Some(BROAD_KILL_REFUSAL),
                "{command}"
            );
        }
        for command in ["fish -c 'echo $(echo a'", "fish -C init -c 'echo $(echo a'"] {
            assert_eq!(
                broad_kill_refusal(command),
                Some(UNREADABLE_REFUSAL),
                "{command}"
            );
            assert_eq!(
                unreadable_refusal(command),
                Some(UNREADABLE_REFUSAL),
                "{command}"
            );
        }
        for command in [
            "fish -c 'printf ok'",
            "fish -C init -c 'printf ok'",
            "ksh -c 'printf ok'",
            "zsh -lc 'printf ok'",
            "fish script.fish",
        ] {
            assert_eq!(broad_kill_refusal(command), None, "{command}");
            assert_eq!(unreadable_refusal(command), None, "{command}");
        }
    }

    /// #7731: `kill -0` signals nothing, so it never pairs with a `pgrep`; a kill that delivers a signal still does.
    #[test]
    fn a_liveness_probe_does_not_pair_with_a_pgrep() {
        for command in [
            "pid=$$; pgrep -x rsi-no-match; eval 'kill -0 \"$pid\"'",
            "pgrep -x x; kill -0 $pid",
            "pgrep -x x; kill -s 0 $pid",
            "pgrep -x x; kill -n 0 $pid",
            "pgrep -x x; kill -0 -- $pid",
            "pgrep -x x | xargs kill -0",
            "kill -0 $(pgrep -x x)",
        ] {
            assert_eq!(broad_kill_refusal(command), None, "{command}");
        }
        for command in [
            "pgrep x | xargs kill",
            "pgrep -f x; eval 'kill $pid'",
            "pgrep -f x; kill -0 $pid; kill $pid",
            "pgrep -x x; kill -0 -s 9 $pid",
            "pgrep -x x; kill -s 0 -9 $pid",
            "pgrep -x x; kill -s 9 $pid",
            "pgrep -x x; kill -0 -- -$pid",
            "kill -0 -1",
        ] {
            assert_eq!(
                broad_kill_refusal(command),
                Some(BROAD_KILL_REFUSAL),
                "{command}"
            );
        }
    }

    /// #1137: each `$(..)` is one nested run of the lexer. Past
    /// [`MAX_SUBSTITUTION_DEPTH`] the nesting is not followed, the stack
    /// holds, and the command is refused as unreadable.
    #[test]
    fn deep_substitution_nesting_is_bounded_and_refused() {
        for depth in [MAX_SUBSTITUTION_DEPTH + 8, 20_000] {
            for (open, close) in [("$(", ")"), ("\"$(", ")\""), ("$((", "))")] {
                let command = format!("{}echo x{}", open.repeat(depth), close.repeat(depth));
                for command in [format!("cat <<< {command}"), command] {
                    assert_eq!(
                        broad_kill_refusal(&command),
                        Some(UNREADABLE_REFUSAL),
                        "{open} nested {depth} deep"
                    );
                    assert_eq!(
                        unreadable_refusal(&command),
                        Some(UNREADABLE_REFUSAL),
                        "{open} nested {depth} deep"
                    );
                }
            }
        }
        // The words past the limit are still put out, each with its arguments.
        let deep = format!(
            "{}cat ~/.npmrc{}",
            "$(".repeat(MAX_SUBSTITUTION_DEPTH + 1),
            ")".repeat(MAX_SUBSTITUTION_DEPTH + 1)
        );
        let words = |text: &str| text.split(' ').map(String::from).collect::<Vec<_>>();
        assert!(simple_commands(&deep).contains(&words("cat ~/.npmrc")));
        // At the limit the quoting is still followed: a quoted word is data.
        let nested =
            |depth: usize| format!("{}echo 'pkill x'{}", "$(".repeat(depth), ")".repeat(depth));
        assert_eq!(broad_kill_refusal(&nested(MAX_SUBSTITUTION_DEPTH)), None);
    }

    /// #1144: an unquoted backtick body is read to its closing backtick first, then lexed alone.
    #[test]
    fn a_backtick_body_is_read_before_it_is_lexed() {
        for (script, expected) in [
            (
                "x=`cat <<'EOF'\nfoo\nEOF`; pkill x",
                "[x=] $( [cat] [] ) [] [pkill x]",
            ),
            (
                "`cat <<EOF`\npkill x\nEOF",
                "[] $( [cat] ) [] [pkill x] [EOF]",
            ),
            (
                r"echo `echo \`pkill x\``",
                "[echo] $( [echo] $( [pkill x] ) [] ) []",
            ),
            (
                r"echo `cat <<< \`pkill x\``",
                "[echo] $( [cat] <$( [pkill x] ) ) []",
            ),
            (
                r#"echo "`echo \"it's\"`" done"#,
                r#""$( [echo it's] ) [echo `echo "it's"` done]"#,
            ),
        ] {
            assert_eq!(lexed(script), expected, "{script}");
        }
    }

    /// #1144 item 1 and hub #7674 part 2: the backtick forms that ran a pattern kill unseen.
    #[test]
    fn commands_behind_or_inside_backticks_are_refused() {
        for command in [
            "x=`cat <<'EOF'\nfoo\nEOF`; pkill x",
            "x=`cat <<EOF\nfoo\nEOF`; pkill x",
            "x=`cat <<-EOF\n\tfoo\n\tEOF`; pkill x",
            "x=`cat <<'EOF'\nfoo\nEOF`\npkill x",
            "`cat <<EOF`\npkill x\nEOF",
            "echo `cat <<EOF`\npkill x\nEOF",
            r"echo `echo \`pkill x\``",
            r"echo `echo \`echo \\\`pkill x\\\`\``",
            r"echo `cat <<< \`pkill x\``",
            r#"echo `cat <<< "\`pkill x\`"`"#,
            "echo `cat <<< x`; pkill y",
            "x=$(echo `echo )`)\npkill y",
            r#"echo "`echo \"it's\"`"; pkill x"#,
        ] {
            assert!(kill_refused(command), "{command}");
        }
    }

    /// #1144 item 2: Bash 5.3 runs `${ cmd; }` and `${| cmd; }` in this shell, with no scope.
    #[test]
    fn a_function_substitution_holds_commands_of_this_shell() {
        for (script, expected) in [
            ("echo ${ pkill x; }", "[echo] [pkill x] [] []"),
            ("echo ${| pkill x; } b", "[echo] [] [pkill x] [] [b]"),
            ("x=${ echo a; }b; pkill y", "[x=] [echo a] [] [b] [pkill y]"),
            (
                "echo \"${ pkill x; }\"",
                "[pkill x] [] [UNREADABLE] [echo ${ pkill x; }]",
            ),
            (
                "x=${ cat <<EOF\nfoo\nEOF}\npkill x\n}",
                "[x=] [cat] [] [UNREADABLE] [] [pkill x] [] []",
            ),
        ] {
            assert_eq!(lexed(script), expected, "{script}");
        }
    }

    /// #1144 item 2: the function substitution forms, and where Bash 5.2 reads them otherwise.
    #[test]
    fn commands_in_a_function_substitution_are_refused() {
        for command in [
            "echo ${ pkill x; }",
            "echo ${| pkill x; }",
            "echo ${|pkill x; }",
            "x=${ pkill x;}",
            "echo ${\tpkill x; }",
            "echo ${\npkill x\n}",
            "echo ${ { pkill x; }; }",
            "echo ${ if true; then pkill x; fi }",
            "echo ${ true; }; pkill x",
            "echo ${ true; }\npkill x",
            "echo ${ true; }}; pkill x",
        ] {
            assert!(kill_refused(command), "{command}");
        }
        for command in [
            "echo \"${ pkill x; }\"",
            "echo \"${|pkill x; }\"",
            "cat <<< \"${ pkill x; }\"",
            "cat <<< ${ pkill x; }",
            "cat <<EOF\n${ pkill x; }\nEOF",
        ] {
            assert!(refused(command), "{command}");
        }
        for command in [
            "echo \"${ date; }\"",
            "cat <<< \"${ date; }\"",
            "cat <<EOF\n${ date; }\nEOF",
            "echo ${ cat <<EOF }\npkill x\nEOF\n}",
            "false && echo ${ true # }; pkill x\n}",
            "echo ${ date",
        ] {
            assert_eq!(
                broad_kill_refusal(command),
                Some(UNREADABLE_REFUSAL),
                "{command}"
            );
        }
    }

    /// #1144 item 3: where an assignment may stand, Bash reads `name[..]` as an arithmetic subscript.
    #[test]
    fn an_assignment_subscript_opens_no_heredoc() {
        for (script, expected) in [
            ("a[1<<2]=5\npkill x", "[a[1<<2]=5] [pkill x]"),
            (
                "x=$(true) a[1<<2]=5\npkill x",
                "[x=] $( [true] ) [a[1<<2]=5] [pkill x]",
            ),
            ("echo a[1<<2]\npkill x\n2]", "[echo a[1] []"),
            (
                "$(true) a[1<<2]=5\npkill x\n2]=5",
                "[] $( [true] ) [a[1] []",
            ),
        ] {
            assert_eq!(lexed(script), expected, "{script}");
        }
        for command in [
            "a[1<<2]=5\npkill x",
            "a[1<<2]+=5\npkill x",
            "a[1<<2]\npkill x",
            "x=1 a[1<<2]=5\npkill x",
            "x=$(true) a[1<<2]=5\npkill x",
            "a[\"k\"]=1 b[1<<2]=5\npkill x",
            "if true; then a[1<<2]=5\npkill x\nfi",
            "! a[1<<2]=5\npkill x",
            "(a[1<<2]=5\npkill x)",
            "echo ok; a[1<<2]=5\npkill x",
            "x=$((1<<2))\npkill -f y",
            "(( n <<= 1 ))\npkill y",
        ] {
            assert!(kill_refused(command), "{command}");
        }
    }

    /// #1144: an assignment with a subscript or `+=` before the program is skipped like `name=`.
    #[test]
    fn subscripted_and_appending_assignments_do_not_hide_the_program() {
        for command in [
            "a[0]=1 pkill x",
            "a[1<<2]=5 pkill x",
            "a[b[1]]=2 pkill x",
            "x+=1 pkill y",
            "a[0]+=1 b=2 sudo pkill x",
        ] {
            assert!(kill_refused(command), "{command}");
        }
        let words = |text: &str| -> Vec<String> { text.split(' ').map(String::from).collect() };
        let assigned = words("a[k]=1 x+=2 cat f");
        assert_eq!(command_word(&assigned).map(|(p, _)| p), Some("cat"));
        let program = words("a[k] x=1");
        assert_eq!(command_word(&program).map(|(p, _)| p), Some("a[k]"));
    }

    /// #1144 item 3: elsewhere the `<<` in `name[..]` opens a heredoc in Bash, so its body is data.
    #[test]
    fn a_subscript_where_no_assignment_stands_opens_a_heredoc() {
        for command in [
            "echo a[1<<2]\npkill is data\n2]",
            "declare a[1<<2]=5\npkill is data\n2]=5",
            "\"a\"=1 b[1<<2]=5\npkill is data\n2]=5",
            "$(true) a[1<<2]=5\npkill is data\n2]=5",
            "x=$(true)a[1<<2]=5\npkill is data\n2]=5",
            "x=1 <<EOF a[1<<2]=5\nbody\nEOF\npkill is data\n2]=5",
            "x=1 <<< w a[1<<2]=5\npkill is data\n2]=5",
            "echo $((1<<2))",
        ] {
            assert!(!refused(command), "{command}");
        }
    }

    /// #1144 item 4: Bash reads `<(..)` and `>(..)` like `$(..)`, so `EOF)` ends a heredoc in them.
    #[test]
    fn a_heredoc_in_a_process_substitution_ends_at_its_parenthesis() {
        for (script, expected) in [
            (
                "cat <(cat <<EOF\nfoo\nEOF) && pkill x",
                "[cat <] ( [cat] [] ) [] [] [pkill x]",
            ),
            (
                "(cat <<EOF\nfoo\nEOF)\npkill x\nEOF\n)",
                "[] ( [cat] [] ) []",
            ),
        ] {
            assert_eq!(lexed(script), expected, "{script}");
        }
        for command in [
            "cat <(cat <<EOF\nfoo\nEOF) && pkill x",
            "echo >(cat <<EOF\nfoo\nEOF) && pkill x",
            "cat a<(cat <<EOF\nfoo\nEOF)\npkill x",
            "cat <(cat <<'EOF'\nit's\nEOF) && pkill x",
            "cat <(cat <<EOF\nfoo\nEOF cmd)\npkill x",
            "diff <(cat <<EOF\nfoo\nEOF\n) <(cat <<EOF\nbar\nEOF) && pkill x",
        ] {
            assert!(kill_refused(command), "{command}");
        }
        for command in [
            "(cat <<EOF\nfoo\nEOF)\npkill is data\nEOF\n)",
            "diff <(sort a) <(sort b) && echo done",
            "cat <(cat <<EOF\npkill is data\nEOF\n)",
        ] {
            assert!(!refused(command), "{command}");
        }
    }

    /// #1144 item 5: Bash refuses a quote that the text leaves open, and a misread quote looks the same.
    #[test]
    fn a_quote_left_open_is_unreadable() {
        for command in [
            "echo 'abc; pkill x",
            "echo \"abc; pkill x",
            "echo $'abc; pkill x",
            "echo `echo 'abc`; pkill x",
            "bash -c 'echo \"abc; pkill x'",
        ] {
            assert_eq!(
                broad_kill_refusal(command),
                Some(UNREADABLE_REFUSAL),
                "{command}"
            );
        }
    }

    /// #1144: ordinary commands next to the new forms stay allowed.
    #[test]
    fn ordinary_commands_around_the_1144_forms_stay_allowed() {
        for command in [
            "cat <<EOF\npkill x\nit's\nEOF\necho done",
            "git commit -m \"$(cat <<'EOF'\nfix: don't pkill\nEOF\n)\"",
            "git commit -m \"$(cat <<'EOF'\nfix: don't pkill\nEOF\n)\" && git log -1",
            "cat <<< 'text'",
            "cat <<<'pkill x'",
            "echo 'it'\\''s' \"it's\" $'it\\'s'",
            "echo `date` \"`hostname`\" `echo \\`date\\``",
            r#"echo "`echo \"it's\"`""#,
            "echo ${x:-a} ${#x} ${x/ #/y} $[1<<2] $((1<<2))",
            "echo ${ date; } done",
            "x=${| REPLY=v; }; echo $x",
            "a[1]=5 b[2]=6; echo ${a[1]}",
            "arr[i<<1]=x; echo ${arr[@]}",
            "# it's a comment\necho done",
        ] {
            assert!(!refused(command), "{command}");
        }
    }

    /// #1144: a backtick body is one nested run deeper, bounded like `$(..)`.
    #[test]
    fn a_backtick_body_counts_toward_the_nesting_bound() {
        let nested =
            |depth: usize| format!("{}echo `echo x`{}", "$(".repeat(depth), ")".repeat(depth));
        assert_eq!(
            broad_kill_refusal(&nested(MAX_SUBSTITUTION_DEPTH - 1)),
            None
        );
        assert_eq!(
            broad_kill_refusal(&nested(MAX_SUBSTITUTION_DEPTH)),
            Some(UNREADABLE_REFUSAL)
        );
    }

    fn marks(script: &str) -> Vec<(String, bool)> {
        quoted_commands(script)
            .into_iter()
            .flat_map(|(words, whole)| words.into_iter().zip(whole))
            .collect()
    }

    #[test]
    fn a_word_is_whole_quoted_only_as_one_pure_quoted_segment() {
        for (script, word) in [
            ("x '.*'", ".*"),
            ("x \".*\"", ".*"),
            ("x ''", ""),
            ("x '.*$'", ".*$"),
            ("x \".*\\.rs\"", ".*.rs"),
        ] {
            assert_eq!(
                marks(script).last(),
                Some(&(word.to_string(), true)),
                "{script}"
            );
        }
    }

    #[test]
    fn a_word_with_anything_besides_one_quoted_segment_is_not_whole_quoted() {
        for script in [
            "x .*",
            "x .*$\"\"",
            "x $'.*'",
            "x $\".*\"",
            "x '.*'.env",
            "x .env'.*'",
            "x '.*'\"\"",
            "x \"\"'.*'",
            "x '.*''x'",
            "x \".*$HOME\"",
            "x \".*${HOME}\"",
            "x \".*$(echo y)\"",
            "x \".*`echo y`\"",
            "x '.*'$(echo y)",
            "x $(echo y)'.*'",
            "x '.*'`echo y`",
            "x `echo y`'.*'",
            "x '.*'\\.rs",
            "x \\'.*'",
            "x '.*'{a,b}",
            "x '.*'>out",
            "x '.*",
            "x \".*",
        ] {
            let last = marks(script)
                .into_iter()
                .find(|(word, _)| word.contains(".*"));
            assert!(
                last.is_some_and(|(_, whole)| !whole),
                "{script}: {:?}",
                marks(script)
            );
        }
    }

    #[test]
    fn a_forged_mark_in_the_script_is_not_a_mark() {
        let script = format!("x {QUOTED_OPEN}.*{QUOTED_CLOSE}");
        assert!(marks(&script).iter().all(|(_, whole)| !whole), "{script}");
        let ansi = format!("x $'{QUOTED_OPEN}.*{QUOTED_CLOSE}'");
        assert!(marks(&ansi).iter().all(|(_, whole)| !whole), "{ansi}");
    }

    #[test]
    fn marking_leaves_the_command_structure_of_the_lexer_alone() {
        for script in [
            "grep '.*' f; cat 'a b' | wc -l",
            "echo \"$(cat '.*')\" 'x'",
            "if 'case' x; then echo '.*'; fi",
            "bash -c 'grep \".*\" f' && echo `date`",
            "cat <<EOF\n'.*'\nEOF\nrg '.*'",
        ] {
            let plain: Vec<Vec<String>> = simple_commands(script);
            let marked: Vec<Vec<String>> = quoted_commands(script)
                .into_iter()
                .map(|(w, _)| w)
                .collect();
            assert_eq!(plain, marked, "{script}");
        }
    }
}
