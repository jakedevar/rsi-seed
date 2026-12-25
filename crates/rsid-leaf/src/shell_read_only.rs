pub fn shell_quote(arg: &str) -> String {
    if !arg.is_empty()
        && arg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./=:@%+,".contains(c))
    {
        arg.to_string()
    } else {
        format!("'{}'", arg.replace('\'', "'\\''"))
    }
}

/// Split `text` into words, honouring single quotes, double quotes and
/// backslashes. `None` for an unterminated quote.
fn shell_words(text: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                in_word = true;
                loop {
                    match chars.next()? {
                        '\'' => break,
                        other => word.push(other),
                    }
                }
            }
            '"' => {
                in_word = true;
                loop {
                    match chars.next()? {
                        '"' => break,
                        '\\' => {
                            let escaped = chars.next()?;
                            if !matches!(escaped, '"' | '\\' | '$' | '`' | '\n') {
                                word.push('\\');
                            }
                            word.push(escaped);
                        }
                        other => word.push(other),
                    }
                }
            }
            '\\' => {
                in_word = true;
                word.push(chars.next()?);
            }
            c if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut word));
                    in_word = false;
                }
            }
            other => {
                in_word = true;
                word.push(other);
            }
        }
    }
    if in_word {
        words.push(word);
    }
    Some(words)
}

fn basename(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

/// A conservative read-only shell grammar: segments joined by `;`, `&&`,
/// `||`, `|` or newlines, each an allowed read-only command; no command
/// substitution, process substitution, backgrounding or output redirection
/// (other than to `/dev/null` or `2>&1`). A `bash -c`/`-lc` wrapper is
/// unwrapped once.
pub fn shell_command_is_read_only(command: &str) -> bool {
    if let Some(words) = shell_words(command)
        && words.len() == 3
        && matches!(basename(&words[0]), "bash" | "sh" | "zsh" | "dash")
        && matches!(words[1].as_str(), "-c" | "-lc" | "-cl")
    {
        return script_is_read_only(&words[2]);
    }
    script_is_read_only(command)
}

fn script_is_read_only(script: &str) -> bool {
    if script.contains('`') || script.contains("$(") || script.contains("<(") {
        return false;
    }
    let mut cleaned = script.to_string();
    for allowed in ["2>&1", "&>/dev/null", "2>/dev/null", ">/dev/null"] {
        cleaned = cleaned.replace(allowed, " ");
    }
    if cleaned.contains('>') {
        return false;
    }
    let cleaned = cleaned
        .replace("&&", "\n")
        .replace("||", "\n")
        .replace([';', '|'], "\n");
    if cleaned.contains('&') {
        return false;
    }
    let mut any = false;
    for segment in cleaned.lines() {
        let Some(words) = shell_words(segment) else {
            return false;
        };
        let words: Vec<&str> = words
            .iter()
            .map(String::as_str)
            .skip_while(|word| {
                word.split_once('=').is_some_and(|(name, _)| {
                    !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                })
            })
            .collect();
        let Some((program, args)) = words.split_first() else {
            continue;
        };
        if !segment_is_read_only(basename(program), args) {
            return false;
        }
        any = true;
    }
    any
}

fn segment_is_read_only(program: &str, args: &[&str]) -> bool {
    match program {
        "git" => git_is_read_only(args),
        // Only the print form `sed -n 'A,Bp' FILE...`.
        "sed" => {
            args.contains(&"-n")
                && args
                    .iter()
                    .find(|arg| !arg.starts_with('-'))
                    .is_some_and(|script| {
                        script.strip_suffix('p').is_some_and(|range| {
                            range
                                .chars()
                                .all(|c| c.is_ascii_digit() || c == ',' || c == '$')
                        })
                    })
        }
        "find" => !args.iter().any(|arg| {
            matches!(
                *arg,
                "-delete"
                    | "-exec"
                    | "-execdir"
                    | "-ok"
                    | "-okdir"
                    | "-fprint"
                    | "-fprint0"
                    | "-fprintf"
                    | "-fls"
            )
        }),
        "sort" => !args
            .iter()
            .any(|arg| arg.starts_with("-o") || arg.starts_with("--output")),
        "cat" | "head" | "tail" | "wc" | "ls" | "pwd" | "echo" | "printf" | "rg" | "grep"
        | "egrep" | "fgrep" | "diff" | "cmp" | "stat" | "file" | "true" | "test" | "[" | "date"
        | "which" | "uniq" | "cut" | "tr" | "jq" | "sha256sum" | "sha1sum" | "md5sum" | "du"
        | "df" | "readlink" | "realpath" | "basename" | "dirname" | "tree" | "cd" | "set"
        | "nl" | "column" => true,
        _ => false,
    }
}

fn git_is_read_only(args: &[&str]) -> bool {
    let mut rest = args;
    // Global options before the subcommand.
    loop {
        match rest.first().copied() {
            Some("-C" | "-c") => rest = rest.get(2..).unwrap_or(&[]),
            Some(option)
                if option == "--no-pager"
                    || option.starts_with("--git-dir=")
                    || option.starts_with("--work-tree=") =>
            {
                rest = &rest[1..]
            }
            _ => break,
        }
    }
    let Some((subcommand, args)) = rest.split_first() else {
        return false;
    };
    if args.iter().any(|arg| arg.starts_with("--output")) {
        return false;
    }
    match *subcommand {
        "status" | "diff" | "log" | "show" | "rev-parse" | "merge-base" | "ls-files"
        | "ls-tree" | "cat-file" | "describe" | "blame" | "shortlog" | "grep" | "rev-list"
        | "name-rev" | "for-each-ref" | "show-ref" | "whatchanged" => true,
        "branch" => args.iter().all(|arg| {
            matches!(
                *arg,
                "--show-current" | "--list" | "-a" | "-r" | "-v" | "-vv" | "--all" | "--remotes"
            )
        }),
        "remote" => args.iter().all(|arg| matches!(*arg, "-v" | "--verbose")),
        "stash" => matches!(args.first().copied(), Some("list" | "show")),
        "reflog" => matches!(args.first().copied(), None | Some("show")),
        // Fetch moves remote-tracking refs only; a `src:dst` refspec could
        // move a local branch.
        "fetch" => !args.iter().any(|arg| arg.contains(':')),
        _ => false,
    }
}
