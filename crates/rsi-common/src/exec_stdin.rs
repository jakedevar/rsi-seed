// #1268: a bare `exec` that takes input, and the heredoc bodies that end at the end of the text.

use crate::kill_guard::{
    RESERVED_WORDS, is_assignment, reads_stdin_script_words, stmt_scan_command,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StmtWord {
    pub text: String,
    pub literal: String,
    pub dynamic: bool,
}

impl StmtWord {
    pub(crate) fn plain(text: String) -> Self {
        Self {
            literal: text.clone(),
            text,
            dynamic: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StatementToken {
    Word(StmtWord),
    Redirect { input: bool, takes_target: bool },
}

// #9270: strip every unquoted redirection and its target word before option or operand parsing.
pub(crate) fn strip_redirections(tokens: &[StatementToken]) -> Vec<&StmtWord> {
    let mut words = Vec::new();
    let mut at = 0;
    while let Some(token) = tokens.get(at) {
        at += 1;
        match token {
            StatementToken::Word(word) => words.push(word),
            StatementToken::Redirect { takes_target, .. } => {
                if *takes_target && matches!(tokens.get(at), Some(StatementToken::Word(_))) {
                    at += 1;
                }
            }
        }
    }
    words
}

// #9270: fallback redirection stripper for wrapped raw word lists where lex-time tokens are unavailable.
pub(crate) fn strip_raw_redirections(args: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    let mut skip_next = false;
    for word in args {
        if skip_next {
            skip_next = false;
            continue;
        }
        let Some(at) = word.find(['<', '>']) else {
            out.push(word.clone());
            continue;
        };
        let (prefix, rest) = word.split_at(at);
        if !prefix.is_empty() && !crate::shell_input::is_descriptor_prefix(prefix, true) {
            out.push(prefix.to_string());
        }
        let mut tail = rest;
        let mut takes_target = false;
        while !tail.is_empty() {
            let after_op = tail.trim_start_matches(['<', '>', '|', '&']);
            if after_op.is_empty() {
                takes_target = true;
                break;
            }
            match after_op.find(['<', '>']) {
                Some(next_op) => tail = &after_op[next_op..],
                None => {
                    takes_target = false;
                    break;
                }
            }
        }
        skip_next = takes_target;
    }
    out
}

fn is_subsequence(needle: &str, haystack: &str) -> bool {
    let mut hay = haystack.chars();
    needle.chars().all(|c| hay.any(|h| h == c))
}

fn could_be_exec(word: &StmtWord) -> bool {
    is_subsequence(&word.literal, "exec")
}

fn could_vanish_or_wrap(word: &StmtWord) -> bool {
    word.literal.is_empty()
        || ["command", "builtin", "time", "!"]
            .iter()
            .any(|wrapper| is_subsequence(&word.literal, wrapper))
}

#[derive(Clone, Copy, Default)]
struct BareExecState {
    in_prefix: bool,
    in_time_wrapper: bool,
    in_command_wrapper: bool,
    in_builtin_wrapper: bool,
    exec_opt: bool,
    exec_opt_maybe_arg: bool,
    exec_opt_need_arg: bool,
    exec_post_dashdash: bool,
}

impl BareExecState {
    fn is_accepting(self) -> bool {
        self.exec_opt
            || self.exec_opt_maybe_arg
            || self.exec_opt_need_arg
            || self.exec_post_dashdash
    }

    fn is_dead(self) -> bool {
        !self.in_prefix
            && !self.in_time_wrapper
            && !self.in_command_wrapper
            && !self.in_builtin_wrapper
            && !self.is_accepting()
    }

    fn step_prefix(word: &StmtWord, allow_assignments_and_reserved: bool, next: &mut Self) {
        if !word.dynamic {
            if word.text == "exec" {
                next.exec_opt = true;
            } else if word.text == "command" {
                next.in_command_wrapper = true;
            } else if word.text == "builtin" {
                next.in_builtin_wrapper = true;
            } else if allow_assignments_and_reserved && word.text == "time" {
                next.in_time_wrapper = true;
            } else if allow_assignments_and_reserved
                && (is_assignment(&word.text)
                    || RESERVED_WORDS.contains(&word.text.as_str())
                    || word.text == "!")
            {
                next.in_prefix = true;
            }
            return;
        }
        if allow_assignments_and_reserved && is_assignment(&word.text) {
            next.in_prefix = true;
            return;
        }
        if could_be_exec(word) {
            next.exec_opt = true;
        }
        if could_vanish_or_wrap(word) {
            next.in_prefix = true;
        }
    }

    fn step(self, word: &StmtWord) -> Self {
        let mut next = Self::default();
        if self.in_prefix {
            Self::step_prefix(word, true, &mut next);
        }
        if self.in_time_wrapper {
            if word.dynamic {
                if word.literal.is_empty() || word.literal.starts_with('-') {
                    next.in_time_wrapper = true;
                }
                Self::step_prefix(word, true, &mut next);
            } else if word.text == "--" {
                next.in_prefix = true;
            } else if word.text == "-p" {
                next.in_time_wrapper = true;
            } else {
                Self::step_prefix(word, true, &mut next);
            }
        }
        if self.in_command_wrapper || self.in_builtin_wrapper {
            if word.dynamic {
                if could_be_exec(word) {
                    next.exec_opt = true;
                }
                if word.literal.is_empty() || word.literal.starts_with('-') {
                    next.in_command_wrapper |= self.in_command_wrapper;
                    next.in_builtin_wrapper |= self.in_builtin_wrapper;
                }
                if could_vanish_or_wrap(word) {
                    next.in_prefix = true;
                }
            } else if word.text == "--" {
                next.in_prefix = true;
            } else if word.text.starts_with('-') {
                if self.in_command_wrapper && !word.text.contains(['v', 'V']) {
                    next.in_command_wrapper = true;
                }
                if self.in_builtin_wrapper {
                    next.in_builtin_wrapper = true;
                }
            } else {
                Self::step_prefix(word, false, &mut next);
            }
        }
        if self.exec_opt_need_arg {
            next.exec_opt = true;
        }
        if self.exec_opt || self.exec_opt_maybe_arg {
            if word.dynamic {
                next.exec_opt_maybe_arg = true;
            } else if word.text == "--" {
                next.exec_post_dashdash = true;
            } else if word.text.len() > 1 && word.text.starts_with('-') {
                let cluster = &word.text[1..];
                if cluster.find('a').is_some_and(|i| i + 1 == cluster.len()) {
                    next.exec_opt_need_arg = true;
                } else {
                    next.exec_opt = true;
                }
            } else if self.exec_opt_maybe_arg {
                next.exec_opt = true;
            }
        }
        if self.exec_post_dashdash && word.dynamic {
            next.exec_post_dashdash = true;
        }
        next
    }
}

// #9270: linear-time NFA check whether a statement's lex-time tokens can run a bare `exec` after stripping redirections.
pub(crate) fn is_bare_exec(tokens: &[StatementToken]) -> bool {
    let mut state = BareExecState {
        in_prefix: true,
        ..BareExecState::default()
    };
    for word in strip_redirections(tokens) {
        state = state.step(word);
        if state.is_dead() {
            return false;
        }
    }
    state.is_accepting()
}

pub(crate) fn reads_input(words: &[StmtWord]) -> bool {
    let texts: Vec<String> = words.iter().map(|word| word.text.clone()).collect();
    let (program_at, xargs_at) = stmt_scan_command(words, &texts);
    let xargs_reads = xargs_at.first().is_some_and(|at| {
        crate::shell_input::xargs_options(&texts[at + 1..])
            .arg_files
            .is_empty()
    });
    xargs_reads
        || program_at.is_some_and(|index| {
            let word = texts[index].as_str();
            let program = word.rsplit('/').next().unwrap_or(word);
            reads_stdin_script_words(program, &words[index + 1..])
        })
}

pub(crate) fn eof_body_unbindable(body: &str, quoted: bool) -> bool {
    let text = body.strip_suffix('\n').unwrap_or(body);
    let slashes = text.len() - text.trim_end_matches('\\').len();
    if slashes % 2 == 1 {
        return true;
    }
    if quoted {
        return leaves_quote_open(text);
    }
    leaves_quote_open(&crate::shell_input::unescape_heredoc_body(text))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Quote {
    Plain,
    Single,
    AnsiC,
    Double,
}

// #1268: Bash quoting rules: a backslash in double quotes escapes only `$`, a backtick, `"`, `\` and a newline; `#` begins a comment at a word start outside quotes.
fn leaves_quote_open(text: &str) -> bool {
    let mut chars = text.chars().peekable();
    let mut quote = Quote::Plain;
    let mut backtick = false;
    let mut word_start = true;
    while let Some(c) = chars.next() {
        match quote {
            Quote::Single => {
                if c == '\'' {
                    quote = Quote::Plain;
                }
            }
            Quote::AnsiC => match c {
                '\\' => {
                    chars.next();
                }
                '\'' => quote = Quote::Plain,
                _ => {}
            },
            Quote::Double => match c {
                '\\' => {
                    if matches!(chars.peek(), Some('$' | '`' | '"' | '\\' | '\n')) {
                        chars.next();
                    }
                }
                '"' => quote = Quote::Plain,
                '`' => backtick = !backtick,
                _ => {}
            },
            Quote::Plain => {
                match c {
                    '\\' => {
                        chars.next();
                    }
                    '\'' => quote = Quote::Single,
                    '"' => quote = Quote::Double,
                    '$' if chars.peek() == Some(&'\'') => {
                        chars.next();
                        quote = Quote::AnsiC;
                    }
                    '`' => backtick = !backtick,
                    '#' if word_start => {
                        for skipped in chars.by_ref() {
                            if skipped == '\n' {
                                break;
                            }
                        }
                        word_start = true;
                        continue;
                    }
                    _ => {}
                }
                word_start =
                    c.is_whitespace() || matches!(c, ';' | '&' | '|' | '(' | ')' | '<' | '>');
                continue;
            }
        }
        word_start = false;
    }
    quote != Quote::Plain || backtick
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain_word(text: &str) -> StatementToken {
        StatementToken::Word(StmtWord::plain(text.to_string()))
    }

    fn dynamic_word(text: &str, literal: &str) -> StatementToken {
        StatementToken::Word(StmtWord {
            text: text.to_string(),
            literal: literal.to_string(),
            dynamic: true,
        })
    }

    fn redirect(input: bool, takes_target: bool) -> StatementToken {
        StatementToken::Redirect {
            input,
            takes_target,
        }
    }

    #[test]
    fn bare_exec_strips_redirections_before_parsing_options() {
        assert!(is_bare_exec(&[
            plain_word("exec"),
            plain_word("-a"),
            redirect(true, true),
            plain_word("prog.sh"),
            plain_word("name"),
        ]));
        assert!(is_bare_exec(&[
            plain_word("command"),
            redirect(true, true),
            plain_word("prog.sh"),
            plain_word("-p"),
            plain_word("exec"),
        ]));
        assert!(is_bare_exec(&[
            plain_word("command"),
            redirect(true, true),
            plain_word("prog.sh"),
            plain_word("--"),
            plain_word("exec"),
        ]));
        assert!(is_bare_exec(&[
            dynamic_word("exec", "exec"),
            redirect(true, true),
            plain_word("prog.sh"),
        ]));
        assert!(is_bare_exec(&[
            dynamic_word("${x:+;}", ""),
            plain_word("exec"),
            redirect(true, true),
            plain_word("prog.sh"),
        ]));
        assert!(!is_bare_exec(&[
            plain_word("command"),
            plain_word("-v"),
            plain_word("exec"),
            redirect(true, true),
            plain_word("f"),
        ]));
        assert!(!is_bare_exec(&[
            plain_word("exec"),
            plain_word("-a"),
            plain_word("name"),
            plain_word("cat"),
            redirect(true, true),
            plain_word("f"),
        ]));
        assert!(is_bare_exec(&[
            plain_word("time"),
            plain_word("LC_ALL=C"),
            plain_word("exec"),
            redirect(true, true),
            plain_word("prog.sh"),
        ]));
        assert!(is_bare_exec(&[
            plain_word("time"),
            plain_word("-p"),
            plain_word("LC_ALL=C"),
            plain_word("exec"),
            redirect(true, true),
            plain_word("prog.sh"),
        ]));
        assert!(is_bare_exec(&[
            plain_word("time"),
            plain_word("--"),
            plain_word("LC_ALL=C"),
            plain_word("exec"),
            redirect(true, true),
            plain_word("prog.sh"),
        ]));
        assert!(!is_bare_exec(&[
            plain_word("builtin"),
            plain_word("LC_ALL=C"),
            plain_word("exec"),
            redirect(true, true),
            plain_word("prog.sh"),
        ]));
        assert!(!is_bare_exec(&[
            plain_word("time"),
            plain_word("-p"),
            plain_word("cat"),
            redirect(true, true),
            plain_word("f"),
        ]));
    }

    #[test]
    fn raw_redirection_stripper_handles_glued_and_chained_redirections() {
        let strip = |words: &[&str]| {
            let owned: Vec<String> = words.iter().map(ToString::to_string).collect();
            strip_raw_redirections(&owned)
        };
        assert_eq!(strip(&["--", "2>/dev/null"]), ["--"]);
        assert_eq!(strip(&["--", "2>", "1"]), ["--"]);
        assert_eq!(strip(&[">log1>", "log2"]), Vec::<String>::new());
        assert_eq!(strip(&["-o", ">/dev/null", "errexit"]), ["-o", "errexit"]);
        assert_eq!(strip(&[">/dev/null", "/dev/stdin"]), ["/dev/stdin"]);
        assert_eq!(strip(&["{fd[0]}<f", "cat"]), ["cat"]);
    }

    #[test]
    fn a_body_is_unbindable_only_where_its_end_hides_text() {
        for (body, quoted, unbindable) in [
            ("echo a\\\n", false, true),
            ("echo a\\\\\n", false, false),
            ("echo a\\\n", true, true),
            ("a\\\n", true, true),
            ("echo \"a\n", false, true),
            ("echo 'a\n", true, true),
            ("echo `a\n", false, true),
            ("echo $'it\\'s'\n", false, false),
            ("echo 'a' \"b\" `c`\n", false, false),
            ("echo it\\'s\n", false, false),
            ("echo \"it's\"\n", false, false),
            ("echo ok\n", false, false),
            ("\n", false, false),
            ("# it's\necho ok\n", true, false),
            ("# a\n# it's\necho ok\n", true, false),
            ("# it's\necho 'a\n", true, true),
            ("echo a#b 'c\n", true, true),
            ("echo \"a\\b\"\n", true, false),
            ("echo \"a\\\"\n", true, true),
            ("echo \\\\\\\"a\n", false, true),
        ] {
            assert_eq!(eof_body_unbindable(body, quoted), unbindable, "{body:?}");
        }
    }
}
