//! The one classifier for an operator to-do's command lines (#6018, #6056,
//! #6059, #6863): what `rsi todo run` will do with each line. The runner
//! (`crates/rsi/src/todo_run.rs`) plans its run with [`plan_commands`], and
//! `AgentOperatorTodoUpsert` validation calls the same function, so a line the
//! runner would refuse is refused when the item is written, not when the
//! operator presses run.

/// One approved line, as rsi will carry it out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// A blank or comment-only line: nothing to do.
    Noop,
    /// A plain `cd <path>`: rsi changes its tracked directory, no shell involved.
    Cd(String),
    /// Any other line: its own `sh -c '<line>'` process, in the tracked directory.
    Shell(String),
}

/// Words that, in command position, change shell state the operator would
/// expect to carry to the next line (rule 3, #6056).
const STATE_WORDS: &[&str] = &[
    "cd", "pushd", "popd", "export", "unset", "alias", "unalias", "source", ".", "set", "shopt",
    "umask", "ulimit", "eval", "readonly", "declare", "typeset", "local",
];

/// Words after which the next word is still a command word.
const PREFIX_WORDS: &[&str] = &[
    "!", "{", "}", "if", "then", "else", "elif", "do", "while", "until", "time", "command",
    "builtin",
];

#[derive(Debug, PartialEq, Eq)]
enum Tok {
    /// A word after quote removal; `dynamic` when it holds `$`, a backtick or a
    /// glob character, so its value is not the text the shell will see.
    Word { value: String, dynamic: bool },
    /// An unquoted `;`, `&`, `|`, `(`, `)`, `<` or `>`.
    Op(char),
}

fn is_dynamic(c: char) -> bool {
    matches!(c, '$' | '`' | '*' | '?' | '[')
}

/// Split one line the way a shell does, only far enough to find command words.
/// `None` for an unterminated quote.
fn tokenize(line: &str) -> Option<Vec<Tok>> {
    let mut toks = Vec::new();
    let mut word: Option<String> = None;
    let mut dynamic = false;
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            c if c.is_whitespace() => flush(&mut toks, &mut word, &mut dynamic),
            ';' | '&' | '|' | '(' | ')' | '<' | '>' => {
                flush(&mut toks, &mut word, &mut dynamic);
                toks.push(Tok::Op(c));
            }
            '#' if word.is_none() => break,
            '\'' => {
                let w = word.get_or_insert_with(String::new);
                loop {
                    match chars.next()? {
                        '\'' => break,
                        q => {
                            dynamic |= is_dynamic(q);
                            w.push(q);
                        }
                    }
                }
            }
            '"' => {
                let w = word.get_or_insert_with(String::new);
                loop {
                    match chars.next()? {
                        '"' => break,
                        '\\' => match chars.next()? {
                            e @ ('$' | '`' | '"' | '\\') => {
                                dynamic |= matches!(e, '$' | '`');
                                w.push(e);
                            }
                            e => {
                                w.push('\\');
                                w.push(e);
                            }
                        },
                        q => {
                            dynamic |= matches!(q, '$' | '`');
                            w.push(q);
                        }
                    }
                }
            }
            '\\' => {
                let w = word.get_or_insert_with(String::new);
                if let Some(e) = chars.next() {
                    dynamic |= is_dynamic(e);
                    w.push(e);
                }
            }
            c => {
                dynamic |= is_dynamic(c);
                word.get_or_insert_with(String::new).push(c);
            }
        }
    }
    flush(&mut toks, &mut word, &mut dynamic);
    Some(toks)
}

/// #9461: the static words of one simple command line, quoting removed; `None`
/// #9461: when the line holds a shell operator or a word the shell expands.
pub(crate) fn plain_words(line: &str) -> Option<Vec<String>> {
    tokenize(line.trim())?
        .into_iter()
        .map(|tok| match tok {
            Tok::Word {
                value,
                dynamic: false,
            } => Some(value),
            _ => None,
        })
        .collect()
}

fn flush(toks: &mut Vec<Tok>, word: &mut Option<String>, dynamic: &mut bool) {
    if let Some(value) = word.take() {
        toks.push(Tok::Word {
            value,
            dynamic: *dynamic,
        });
        *dynamic = false;
    }
}

fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty()
            && !name.starts_with(|c: char| c.is_ascii_digit())
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// The first command word of `toks` that would change shell state, or a
/// function definition. A conservative word-level scan: `(cd x && make)` counts.
fn state_change(toks: &[Tok]) -> Option<String> {
    let mut command_position = true;
    let mut skip_redirect_target = false;
    for (i, tok) in toks.iter().enumerate() {
        match tok {
            Tok::Op('<' | '>') => skip_redirect_target = true,
            Tok::Op(_) => {
                command_position = true;
                skip_redirect_target = false;
            }
            Tok::Word { .. } if skip_redirect_target => skip_redirect_target = false,
            Tok::Word { value, .. } if command_position => {
                if is_assignment(value) || PREFIX_WORDS.contains(&value.as_str()) {
                    continue;
                }
                if value == "function" {
                    return Some("a function definition".to_string());
                }
                if STATE_WORDS.contains(&value.as_str()) {
                    return Some(format!("`{value}`"));
                }
                if matches!(toks.get(i + 1), Some(Tok::Op('(')))
                    && matches!(toks.get(i + 2), Some(Tok::Op(')')))
                {
                    return Some("a function definition".to_string());
                }
                command_position = false;
            }
            Tok::Word { .. } => {}
        }
    }
    None
}

/// What one approved line is (rules 1 to 3 of #6056).
fn classify(line: &str) -> Result<Step, String> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return Ok(Step::Noop);
    }
    let Some(toks) = tokenize(trimmed) else {
        // An unterminated quote is a syntax error in `sh`: the line fails there.
        return Ok(Step::Shell(line.to_string()));
    };
    if toks.is_empty() {
        return Ok(Step::Noop);
    }
    if let [
        Tok::Word { value: cd, .. },
        Tok::Word {
            value: arg,
            dynamic,
        },
    ] = toks.as_slice()
        && cd == "cd"
    {
        if *dynamic
            || arg.is_empty()
            || arg.starts_with('-')
            || arg.starts_with("//")
            || trimmed.ends_with('\\')
        {
            return Err(
                "`cd` takes one plain directory word (no `-`, option, `$`, backtick, glob, empty word, leading `//` or trailing backslash)"
                    .into(),
            );
        }
        if arg.contains('~') {
            // Quoted or not, a `~` may mean HOME or a literal name depending on
            // quoting rsi no longer sees: rsi does not expand it (#6059).
            return Err("`cd` with a `~` is not supported: write the full path".into());
        }
        return Ok(Step::Cd(arg.clone()));
    }
    match state_change(&toks) {
        Some(what) => Err(format!(
            "it uses {what}, which would not carry to the next line"
        )),
        None => Ok(Step::Shell(line.to_string())),
    }
}

/// The steps for an item's commands, or why the whole run must be refused.
///
/// # Errors
/// The first line that is not a plain `cd` yet changes shell state, with its
/// number and text.
pub fn plan_commands(commands: &[String]) -> Result<Vec<Step>, String> {
    commands
        .iter()
        .enumerate()
        .map(|(i, line)| classify(line).map_err(|why| format!("line {} ({line}): {why}", i + 1)))
        .collect()
}

/// What to change in a refused line (#6863): the runner's reason names the
/// problem, this names the fix, so a manager that writes the item can repair it.
const REFUSED_LINE_FIX: &str = "each line runs in its own `sh -c`, so put a directory change on its own line as `cd /absolute/path` (a lone `cd` is applied for the lines after it; no `~`, `$VAR`, `-` or `cd X && cmd`), and give every other line a command that needs no shell state from an earlier line (use absolute paths or `git -C DIR`, and put `VAR=value` before the command it is for)";

/// The error an upsert is refused with when `rsi todo run` would refuse one of
/// `commands`: the `operator_todo_invalid_request` code, the line number and
/// text, why the runner refuses it and the fix.
///
/// # Errors
/// The refusal message for the first line [`plan_commands`] rejects.
pub fn check_runnable(commands: &[String]) -> Result<(), String> {
    plan_commands(commands).map(drop).map_err(|why| {
        format!(
            "{}: `rsi todo run` would refuse {why}; fix: {REFUSED_LINE_FIX}",
            crate::operator_todos::OPERATOR_TODO_INVALID_REQUEST
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(lines: &[&str]) -> Result<Vec<Step>, String> {
        plan_commands(&lines.iter().map(|l| (*l).to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn a_lone_cd_comments_and_plain_lines_are_planned() {
        assert_eq!(
            plan(&["cd /srv/rsi", "# note", "", "git push origin HEAD"]).unwrap(),
            [
                Step::Cd("/srv/rsi".into()),
                Step::Noop,
                Step::Noop,
                Step::Shell("git push origin HEAD".into()),
            ]
        );
    }

    #[test]
    fn lines_that_would_not_carry_state_are_refused_with_their_number() {
        for (lines, fragment) in [
            (&["true", "cd /a && make"][..], "line 2 (cd /a && make)"),
            (&["cd ~/rsi"], "`~`"),
            (&["cd $HOME"], "plain directory word"),
            (&["export A=1"], "`export`"),
            (&["f() { :; }"], "function definition"),
        ] {
            let why = plan(lines).unwrap_err();
            assert!(why.contains(fragment), "{lines:?} -> {why}");
        }
    }

    #[test]
    fn check_runnable_names_the_code_the_line_and_the_fix() {
        let err = check_runnable(&["cd ~/rsi && make".to_string()]).unwrap_err();
        assert!(
            err.starts_with("operator_todo_invalid_request: ")
                && err.contains("line 1 (cd ~/rsi && make)")
                && err.contains("fix: "),
            "{err}"
        );
        assert_eq!(check_runnable(&["cd /srv".into(), "make".into()]), Ok(()));
    }
}
