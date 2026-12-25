// #1270 (hub #8628 slice 3b): the file of an `xargs -a FILE` is the input of its command, so the guards read it like the text of a here-string.

use std::cell::Cell;
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::kill_guard::{StdinCommand, command_word, scan_command, unreadable_command};

// #1270: a file larger than this is unreadable to the guards.
pub(crate) const ARG_FILE_CAP: u64 = 64 * 1024;

// #1270: the bytes one guard call may read and build from arg files and their expansions in all, nested scripts included.
const WORK_LIMIT: usize = 8 * 1024 * 1024;

// #1270: the work one call to a guard entry point has spent past its budget: the guards read it as unreadable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OverBudget;

thread_local! {
    static WORK_LEFT: Cell<Option<usize>> = const { Cell::new(None) };
    #[cfg(test)]
    static TEST_LIMIT: Cell<usize> = const { Cell::new(WORK_LIMIT) };
}

// #1270: held by a guard entry point for the length of one call; outside one nothing is charged.
pub(crate) struct WorkGuard(Option<usize>);

impl WorkGuard {
    pub(crate) fn begin() -> Self {
        #[cfg(test)]
        let limit = TEST_LIMIT.with(Cell::get);
        #[cfg(not(test))]
        let limit = WORK_LIMIT;
        Self(WORK_LEFT.with(|left| left.replace(Some(limit))))
    }
}

impl Drop for WorkGuard {
    fn drop(&mut self) {
        WORK_LEFT.with(|left| left.set(self.0));
    }
}

// #1270: charges `bytes` to the budget of the running guard call; false once it is spent.
pub(crate) fn spend(bytes: usize) -> bool {
    WORK_LEFT.with(|left| match left.get() {
        None => true,
        Some(rest) if rest >= bytes => {
            left.set(Some(rest - bytes));
            true
        }
        Some(_) => {
            left.set(Some(0));
            false
        }
    })
}

#[cfg(test)]
pub(crate) fn set_test_limit(limit: usize) {
    TEST_LIMIT.with(|cell| cell.set(limit));
}

// #1270: programs that only read the file they name, so naming it does not make them its writer.
const READ_ONLY: &[&str] = &[
    "cat",
    "head",
    "tail",
    "wc",
    "ls",
    "stat",
    "file",
    "du",
    "grep",
    "egrep",
    "fgrep",
    "rg",
    "diff",
    "cmp",
    "echo",
    "printf",
    "test",
    "[",
    "[[",
    "less",
    "more",
    "md5sum",
    "sha1sum",
    "sha256sum",
    "realpath",
    "readlink",
    "basename",
    "dirname",
    "xargs",
];

// #1270: whether the guards read the file of an `xargs -a FILE`, and where the command runs: a caller with no working directory to give is `At(None)`.
#[derive(Clone, Copy)]
pub(crate) enum ArgFileScope<'a> {
    Legacy,
    At(Option<&'a Path>),
}

impl<'a> ArgFileScope<'a> {
    pub(crate) fn cwd(self) -> Option<&'a Path> {
        match self {
            ArgFileScope::Legacy => None,
            ArgFileScope::At(cwd) => cwd,
        }
    }

    // #1270: with `keep` false a command may run elsewhere than the caller says, so no working directory is known.
    pub(crate) fn within(self, keep: bool) -> Self {
        match self {
            ArgFileScope::At(_) if !keep => ArgFileScope::At(None),
            scope => scope,
        }
    }

    // #1270: a script run by another command (`bash -c`, `eval`) may run elsewhere than its text shows.
    pub(crate) fn nested(self) -> Self {
        match self {
            ArgFileScope::Legacy => ArgFileScope::Legacy,
            ArgFileScope::At(_) => ArgFileScope::At(None),
        }
    }
}

// #9277: the words of a command with its redirections stripped, as the lexer reports its statement; its raw words when the lexer reports none.
fn statement_words(command: &StdinCommand) -> Vec<String> {
    match command.stmt_words.as_deref() {
        Some(stmt_words) => stmt_words.iter().map(|word| word.text.clone()).collect(),
        None => command.words.clone(),
    }
}

// #9277: a command of the script as the writer check reads it: its raw words, which of them were quoted whole, and its words without redirections.
struct Writer {
    words: Vec<String>,
    whole: Vec<bool>,
    plain: Vec<String>,
    stripped: bool,
}

// #1270: gives each command with an `xargs -a FILE` the text of FILE as its input, and appends the unreadable command when a file cannot be read or may be written by the script itself.
pub(crate) fn bind(found: &mut Vec<StdinCommand>, scope: ArgFileScope<'_>) {
    let ArgFileScope::At(cwd) = scope else {
        return;
    };
    let writers: Vec<Writer> = found
        .iter()
        .map(|command| Writer {
            words: command.words.clone(),
            whole: command.whole.clone(),
            plain: statement_words(command),
            stripped: command.stmt_words.is_some(),
        })
        .collect();
    let plain: Vec<Vec<String>> = writers.iter().map(|writer| writer.plain.clone()).collect();
    let cwd = cwd.filter(|_| !crate::credential_guard::moves_shell_state(&plain));
    let mut unreadable = false;
    for (command, writer) in found.iter_mut().zip(&writers) {
        let mut texts = Vec::new();
        let cwd = cwd.filter(|_| !wrapper_changes_directory(&writer.plain));
        for file in arg_files(&writer.plain) {
            match read_arg_file(&file, cwd).filter(|_| !written_by_script(&writers, &file, cwd)) {
                Some(text) => texts.push(text),
                None => unreadable = true,
            }
        }
        if texts.is_empty() {
            continue;
        }
        let joined = texts.join("\n");
        command.stdin = Some(match command.stdin.take() {
            Some(own) => format!("{own}\n{joined}").into(),
            None => joined.into(),
        });
    }
    if unreadable {
        found.push(unreadable_command());
    }
}

// #1270: the files its `xargs` wrappers read; `-a -` and `-a /dev/stdin` read standard input, which is bound already.
// #1270: an `-a` with no value word behind it (`xargs -a $(cmd) cat`: the lexer leaves out the substitution) names a file the guard cannot see, so it reads as a word the shell expands.
fn arg_files(words: &[String]) -> Vec<String> {
    let (program_at, xargs_at) = scan_command(words);
    let words_end = program_at.unwrap_or(words.len());
    xargs_at
        .iter()
        .enumerate()
        .flat_map(|(nth, &at)| {
            let end = xargs_at.get(nth + 1).copied().unwrap_or(words_end);
            let options = &words[at + 1..end];
            let mut files = crate::shell_input::xargs_options(options).arg_files;
            files.extend(dangling_arg_file(options));
            files
        })
        .filter(|file| !crate::shell_input::is_stdin_path(file))
        .collect()
}

fn dangling_arg_file(options: &[String]) -> Option<String> {
    let last = options.last()?;
    let probe = [last.clone(), "probe".to_string()];
    let takes_value = crate::shell_input::xargs_option_width(last) == 2;
    let is_arg_file = !crate::shell_input::xargs_options(&probe)
        .arg_files
        .is_empty();
    (takes_value && is_arg_file).then(|| "$".to_string())
}

// #1270: a word the shell expands (variable, substitution, glob, brace, tilde) names no file the guard can open.
fn is_literal(file: &str) -> bool {
    !file.is_empty()
        && !file.contains([
            '$', '`', '*', '?', '[', '{', '~', '\0', '\u{FFFD}', '\n', '\\',
        ])
}

fn resolve(file: &str, cwd: Option<&Path>) -> Option<PathBuf> {
    let path = Path::new(file);
    if path.is_absolute() {
        return Some(path.to_path_buf());
    }
    cwd.map(|dir| dir.join(path))
}

// #1270: the text of a regular file within the cap; `None` for a missing, unreadable, oversize or non-regular (FIFO, device, directory) file, a name the guard cannot resolve, or a relative name without a working directory.
fn read_arg_file(file: &str, cwd: Option<&Path>) -> Option<String> {
    if !is_literal(file) {
        return None;
    }
    let path = resolve(file, cwd)?;
    let metadata = std::fs::metadata(&path).ok()?;
    if !metadata.is_file() || metadata.len() > ARG_FILE_CAP || !spend(metadata.len() as usize) {
        return None;
    }
    let mut bytes = Vec::new();
    std::fs::File::open(&path)
        .ok()?
        .take(ARG_FILE_CAP + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > ARG_FILE_CAP {
        return None;
    }
    // #9297: a file whose stat length undercounts it (a Linux `/proc` file reports 0) is charged for the bytes read beyond that length.
    if !spend(bytes.len().saturating_sub(metadata.len() as usize)) {
        return None;
    }
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

// #1270: whether a command of the script may write the file, so that its content at check time proves nothing: a redirect whose target names it or cannot be read, or a program that is not read-only with an operand that names it. Matching by the final name part is conservative on purpose.
// #1270: a literal operand a command writes that resolves to the same file, through a symlink or `..`, is a writer too; a script whose aliases cannot be told within the budget is read as writing it.
fn written_by_script(commands: &[Writer], file: &str, cwd: Option<&Path>) -> bool {
    let Some(name) = Path::new(file).file_name().and_then(|name| name.to_str()) else {
        return true;
    };
    if commands
        .iter()
        .any(|command| redirects_to(command, name) || operand_writer(&command.plain, name))
    {
        return true;
    }
    let Some(target) = resolve(file, cwd).and_then(|path| std::fs::canonicalize(path).ok()) else {
        return false;
    };
    commands
        .iter()
        .flat_map(written_operands)
        .filter(|operand| is_literal(operand))
        .filter_map(|operand| resolve(&operand, cwd))
        .any(|path| !spend(ALIAS_COST) || std::fs::canonicalize(path).is_ok_and(|p| p == target))
}

// #1270: charged for each operand the alias check resolves against the file system.
const ALIAS_COST: usize = 512;

// #1270: the words a command writes to: its redirect targets, and every operand of a program that is not read-only.
fn written_operands(command: &Writer) -> Vec<String> {
    let mut operands = Vec::new();
    for (at, target) in redirect_targets(command) {
        match target {
            Some(target) => operands.push(target.trim().to_string()),
            None => operands.extend(command.words.get(at + 1).cloned()),
        }
    }
    if let Some((program, args)) = command_word(&command.plain)
        && !READ_ONLY.contains(&program)
    {
        operands.extend(args.iter().cloned());
    }
    operands
}

// #1270: an `env -C DIR` or `sudo -D DIR` in front of `xargs` runs it elsewhere than the caller's directory, which its words do not show.
fn wrapper_changes_directory(words: &[String]) -> bool {
    let (_, xargs_at) = scan_command(words);
    let Some(&first) = xargs_at.first() else {
        return false;
    };
    words[..first].iter().any(|word| {
        if let Some(long) = word.strip_prefix("--") {
            let name = long.split('=').next().unwrap_or_default();
            return !name.is_empty()
                && ["chdir", "chroot"]
                    .iter()
                    .any(|option| option.starts_with(name));
        }
        word.strip_prefix('-')
            .is_some_and(|cluster| cluster.contains(['C', 'D', 'R']))
    })
}

// #9297: the indices of the words the lexer dropped from the statement's own words, which are the redirection operators and their targets; `None` when the lexer gave no statement words or they are no subsequence of the raw words.
fn lexed_redirect_words(command: &Writer) -> Option<Vec<usize>> {
    if !command.stripped {
        return None;
    }
    let mut kept = command.plain.iter().peekable();
    let mut dropped = Vec::new();
    for (at, word) in command.words.iter().enumerate() {
        if kept.peek().is_some_and(|next| *next == word) {
            kept.next();
        } else {
            dropped.push(at);
        }
    }
    kept.peek().is_none().then_some(dropped)
}

// #9277: the redirections of a command by the index of their word and the target glued to it (`None` when the target is the next word); a word quoted whole (`'->'`, `'Result<T>'`) is an argument and holds none.
// #9297: when the lexer's own statement words are known, only the words it dropped can hold one, so `-e'->'` and `--pattern='Result<T>'` are arguments and `2>&1` is read as written.
fn redirect_targets(command: &Writer) -> Vec<(usize, Option<&str>)> {
    let dropped = lexed_redirect_words(command);
    command
        .words
        .iter()
        .enumerate()
        .filter(|(at, _)| match &dropped {
            Some(dropped) => dropped.contains(at),
            None => !command.whole.get(*at).copied().unwrap_or(false),
        })
        .filter_map(|(at, word)| {
            let last = word.rfind('>')?;
            let target = word[last + 1..].trim_start_matches(['|', '&']);
            Some((at, (!target.is_empty()).then_some(target)))
        })
        .collect()
}

fn redirects_to(command: &Writer, name: &str) -> bool {
    redirect_targets(command).into_iter().any(|(at, target)| {
        let Some(target) = target else {
            return command
                .words
                .get(at + 1)
                .is_none_or(|next| !is_literal(next) || next.contains(name));
        };
        !is_literal(target.trim()) || command.words[at].contains(name)
    })
}

fn operand_writer(words: &[String], name: &str) -> bool {
    let Some((program, args)) = command_word(words) else {
        return false;
    };
    !READ_ONLY.contains(&program) && args.iter().any(|arg| arg.contains(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(text: &str) -> Vec<String> {
        text.split_whitespace().map(str::to_string).collect()
    }

    fn writer(text: &str) -> Writer {
        let words = words(text);
        Writer {
            whole: vec![false; words.len()],
            plain: words.clone(),
            stripped: false,
            words,
        }
    }

    #[test]
    fn arg_files_follow_every_spelling_and_skip_standard_input() {
        for command in [
            "xargs -a list cat",
            "xargs -alist cat",
            "xargs --arg-file=list cat",
            "xargs --arg-file list cat",
            "xargs -0 -a list cat",
            "xargs --arg list cat",
            "xargs --arg=list cat",
        ] {
            assert_eq!(arg_files(&words(command)), ["list"], "{command}");
        }
        for command in ["xargs -a", "xargs --arg-file", "xargs -0a"] {
            assert_eq!(arg_files(&words(command)), ["$"], "{command}");
        }
        for command in ["xargs -a - cat", "xargs -a /dev/stdin cat", "xargs cat"] {
            assert!(arg_files(&words(command)).is_empty(), "{command}");
        }
    }

    #[test]
    fn a_written_name_is_found_by_redirect_or_by_a_program_that_is_not_read_only() {
        for command in [
            "echo x > list",
            "echo x >> list",
            "echo x >list",
            "echo x 2>list",
            "echo x > $out",
            "tee list",
            "cp a list",
            "bash -c 'echo x > list; cat list'",
        ] {
            assert!(
                written_by_script(&[writer(command)], "dir/list", None),
                "{command}"
            );
        }
        for command in [
            "cat list",
            "wc -l list",
            "echo x > other",
            "xargs -a list cat",
        ] {
            assert!(
                !written_by_script(&[writer(command)], "dir/list", None),
                "{command}"
            );
        }
    }
}
