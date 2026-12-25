// #1307: a zsh script is read as Bash, so zsh-only expansions that run code are not proven safe; the guards refuse them as unreadable.

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ZshReading {
    AsWritten,
    Hides,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Ctx {
    Code,
    Inert,
    Comment,
}

enum Frame {
    Code {
        depth: usize,
        end: Option<char>,
    },
    SingleQuote,
    AnsiQuote,
    DoubleQuote,
    Arith {
        depth: usize,
    },
    Heredoc {
        delim: Vec<char>,
        dash: bool,
        quoted: bool,
    },
}

pub(crate) fn reading(script: &str) -> ZshReading {
    let chars: Vec<char> = script.chars().collect();
    let contexts = contexts(&chars);
    if (0..chars.len()).any(|at| construct_at(&chars, &contexts, at)) {
        return ZshReading::Hides;
    }
    ZshReading::AsWritten
}

fn construct_at(chars: &[char], contexts: &[Ctx], at: usize) -> bool {
    let ctx = contexts[at];
    match chars[at] {
        _ if ctx == Ctx::Comment => false,
        '=' => process_substitution_at(chars, at),
        '$' => flags_or_glob_substitution_at(chars, at),
        '(' => ctx == Ctx::Code && qualifier_group_at(chars, at),
        'n' | 'r' => ctx == Ctx::Code && modifier_at(chars, at),
        _ => false,
    }
}

fn mark_next_inert(out: &mut [Ctx], at: usize) {
    if let Some(slot) = out.get_mut(at + 1) {
        *slot = Ctx::Inert;
    }
}

fn heredoc_ends_at(chars: &[char], at: usize, delim: &[char], dash: bool) -> Option<usize> {
    if at != 0 && chars[at - 1] != '\n' {
        return None;
    }
    let line_end = chars[at..]
        .iter()
        .position(|c| *c == '\n')
        .map_or(chars.len(), |len| at + len);
    let line = &chars[at..line_end];
    let line = if dash {
        let tabs = line.iter().take_while(|c| **c == '\t').count();
        &line[tabs..]
    } else {
        line
    };
    (line == delim).then_some(line_end)
}

// #1307: quotes, comments, arithmetic and heredoc bodies hold text that is never a glob qualifier or a command word, so only `$` and `=(` forms are read there.
fn contexts(chars: &[char]) -> Vec<Ctx> {
    let mut out = vec![Ctx::Code; chars.len()];
    let mut stack = vec![Frame::Code {
        depth: 0,
        end: None,
    }];
    let mut pending: Vec<(Vec<char>, bool, bool)> = Vec::new();
    let mut at = 0;
    while at < chars.len() {
        let c = chars[at];
        let next = chars.get(at + 1).copied();
        if let Some(Frame::Heredoc { delim, dash, .. }) = stack.last()
            && let Some(line_end) = heredoc_ends_at(chars, at, delim, *dash)
        {
            stack.pop();
            at = line_end;
            continue;
        }
        let Some(frame) = stack.last_mut() else {
            break;
        };
        match frame {
            Frame::SingleQuote => {
                out[at] = Ctx::Inert;
                if c == '\'' {
                    stack.pop();
                }
            }
            Frame::AnsiQuote => {
                out[at] = Ctx::Inert;
                if c == '\\' {
                    mark_next_inert(&mut out, at);
                    at += 1;
                } else if c == '\'' {
                    stack.pop();
                }
            }
            Frame::Heredoc { quoted: true, .. } => out[at] = Ctx::Inert,
            Frame::DoubleQuote | Frame::Heredoc { .. } => {
                out[at] = Ctx::Inert;
                let is_quote = matches!(frame, Frame::DoubleQuote);
                if c == '\\' {
                    mark_next_inert(&mut out, at);
                    at += 1;
                } else if c == '"' && is_quote {
                    stack.pop();
                } else if c == '$' && next == Some('(') {
                    at = push_substitution(chars, &mut out, &mut stack, at);
                } else if c == '`' {
                    stack.push(Frame::Code {
                        depth: 0,
                        end: Some('`'),
                    });
                }
            }
            Frame::Arith { depth } => {
                out[at] = Ctx::Inert;
                if c == '(' {
                    *depth += 1;
                } else if c == ')' {
                    if *depth > 0 {
                        *depth -= 1;
                    } else {
                        stack.pop();
                        mark_next_inert(&mut out, at);
                        at += 1;
                    }
                } else if c == '$' && next == Some('(') {
                    at = push_substitution(chars, &mut out, &mut stack, at);
                } else if c == '`' {
                    stack.push(Frame::Code {
                        depth: 0,
                        end: Some('`'),
                    });
                }
            }
            Frame::Code { depth, end } => {
                let prev = at.checked_sub(1).map(|before| chars[before]);
                match c {
                    '\\' => {
                        out[at] = Ctx::Inert;
                        mark_next_inert(&mut out, at);
                        at += 1;
                    }
                    '\'' => stack.push(Frame::SingleQuote),
                    '"' => stack.push(Frame::DoubleQuote),
                    '$' if next == Some('\'') => {
                        stack.push(Frame::AnsiQuote);
                        at += 1;
                    }
                    '$' if next == Some('(') => {
                        at = push_substitution(chars, &mut out, &mut stack, at);
                    }
                    '`' => {
                        if *end == Some('`') {
                            stack.pop();
                        } else {
                            stack.push(Frame::Code {
                                depth: 0,
                                end: Some('`'),
                            });
                        }
                    }
                    '#' if prev
                        .is_none_or(|p| p.is_whitespace() || matches!(p, ';' | '|' | '&')) =>
                    {
                        while at < chars.len() && chars[at] != '\n' {
                            out[at] = Ctx::Comment;
                            at += 1;
                        }
                        continue;
                    }
                    '(' if next == Some('(')
                        && prev.is_none_or(|p| {
                            p.is_whitespace() || matches!(p, ';' | '|' | '&' | '{')
                        })
                        && is_arith(chars, at) =>
                    {
                        out[at] = Ctx::Inert;
                        out[at + 1] = Ctx::Inert;
                        stack.push(Frame::Arith { depth: 0 });
                        at += 1;
                    }
                    '(' => *depth += 1,
                    ')' => {
                        if *depth > 0 {
                            *depth -= 1;
                        } else if *end == Some(')') {
                            stack.pop();
                        }
                    }
                    '<' if next == Some('<') && chars.get(at + 2) != Some(&'<') => {
                        if let Some((delim, dash, quoted, past)) = heredoc_header(chars, at) {
                            pending.push((delim, dash, quoted));
                            at = past;
                            continue;
                        }
                    }
                    '\n' if !pending.is_empty() => {
                        for (delim, dash, quoted) in pending.drain(..).rev() {
                            stack.push(Frame::Heredoc {
                                delim,
                                dash,
                                quoted,
                            });
                        }
                    }
                    _ => {}
                }
            }
        }
        at += 1;
    }
    out
}

fn push_substitution(chars: &[char], out: &mut [Ctx], stack: &mut Vec<Frame>, at: usize) -> usize {
    if chars.get(at + 2) == Some(&'(') && is_arith(chars, at + 1) {
        out[at + 1] = Ctx::Inert;
        out[at + 2] = Ctx::Inert;
        stack.push(Frame::Arith { depth: 0 });
        return at + 2;
    }
    stack.push(Frame::Code {
        depth: 0,
        end: Some(')'),
    });
    at + 1
}

fn matching(chars: &[char], open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (offset, c) in chars[open..].iter().enumerate() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(open + offset);
                }
            }
            _ => {}
        }
    }
    None
}

fn is_arith(chars: &[char], open: usize) -> bool {
    let Some(close) = matching(chars, open) else {
        return false;
    };
    chars.get(open + 1) == Some(&'(')
        && close >= open + 3
        && matching(chars, open + 1) == Some(close - 1)
}

// #1307: `<<[-] WORD` reads WORD with its quotes removed; the body starts after the next newline. #9315: a quote or backslash in WORD makes the body literal data.
fn heredoc_header(chars: &[char], at: usize) -> Option<(Vec<char>, bool, bool, usize)> {
    let mut cursor = at + 2;
    let dash = chars.get(cursor) == Some(&'-');
    if dash {
        cursor += 1;
    }
    while matches!(chars.get(cursor), Some(' ' | '\t')) {
        cursor += 1;
    }
    let mut delim = Vec::new();
    let mut quoted = false;
    while let Some(&c) = chars.get(cursor) {
        if c.is_whitespace() || matches!(c, ';' | '|' | '&' | '(' | ')' | '<' | '>') {
            break;
        }
        if matches!(c, '\'' | '"' | '\\') {
            quoted = true;
        } else {
            delim.push(c);
        }
        cursor += 1;
    }
    (!delim.is_empty()).then_some((delim, dash, quoted, cursor))
}

fn is_word_start(prev: Option<char>) -> bool {
    let Some(prev) = prev else {
        return true;
    };
    prev.is_whitespace()
        || matches!(
            prev,
            ';' | '|' | '&' | '(' | ')' | '<' | '>' | '{' | '}' | '`' | '\'' | '"'
        )
}

fn process_substitution_at(chars: &[char], at: usize) -> bool {
    let prev = at.checked_sub(1).map(|before| chars[before]);
    chars.get(at + 1) == Some(&'(') && is_word_start(prev)
}

fn flags_or_glob_substitution_at(chars: &[char], at: usize) -> bool {
    match chars.get(at + 1) {
        Some('~') => true,
        Some('{') => matches!(chars.get(at + 2), Some('(' | '~')),
        _ => false,
    }
}

// #1307: `(#q..)` is always a qualifier list; a bare trailing `(..)` is one only when it holds no `|` (zsh BARE_GLOB_QUAL), else it is an alternation like `*.(jpeg|png)`.
fn qualifier_group_at(chars: &[char], at: usize) -> bool {
    let Some(before) = at.checked_sub(1) else {
        return false;
    };
    let prev = chars[before];
    if is_word_start(Some(prev)) || matches!(prev, '$' | '=') {
        return false;
    }
    let group = group_text(chars, at);
    if group.windows(2).any(|pair| pair == ['#', 'q']) {
        return true;
    }
    let close = at + 1 + group.len();
    let trailing = chars.get(close + 1).is_none_or(|c| is_word_end(*c));
    let alternation = has_bare_bar(group) && !pipe_delimited_e_qualifier(group);
    if !trailing || alternation {
        return false;
    }
    group.contains(&'+') || group.contains(&'e')
}

// #9315: zsh only treats an unquoted, unescaped `|` outside any substitution as alternation, so a `|` in quotes, after a backslash or inside `$(..)`, `${..}` or backticks stays inside an `e` string that runs code.
fn has_bare_bar(group: &[char]) -> bool {
    let mut at = 0;
    while let Some(&c) = group.get(at) {
        at += 1;
        match c {
            '|' => return true,
            '\\' => at += 1,
            '\'' => at = past_closer(group, at, '\'', false),
            '"' => at = past_closer(group, at, '"', true),
            '`' => at = past_closer(group, at, '`', true),
            '$' if group.get(at) == Some(&'\'') => at = past_closer(group, at + 1, '\'', true),
            '$' if group.get(at) == Some(&'(') => at = past_nested(group, at, '(', ')'),
            '$' if group.get(at) == Some(&'{') => at = past_nested(group, at, '{', '}'),
            _ => {}
        }
    }
    false
}

fn past_closer(group: &[char], mut at: usize, closer: char, escapes: bool) -> usize {
    while let Some(&c) = group.get(at) {
        at += 1;
        if escapes && c == '\\' {
            at += 1;
        } else if c == closer {
            break;
        }
    }
    at
}

fn past_nested(group: &[char], open: usize, opener: char, closer: char) -> usize {
    let mut depth = 0usize;
    for (offset, c) in group[open..].iter().enumerate() {
        if *c == opener {
            depth += 1;
        } else if *c == closer {
            depth -= 1;
            if depth == 0 {
                return open + offset + 1;
            }
        }
    }
    group.len()
}

// #9326: `(e|cmd|)` is a qualifier list only when every char before the `e` and after its closing `|` lexes as a qualifier, so `*.(vue|ts|js)` and `*.(crate|lock|toml)` stay alternations; an `e` with an unmatched delimiter is plain text.
fn pipe_delimited_e_qualifier(group: &[char]) -> bool {
    let mut at = 0;
    let mut found = false;
    while let Some(&c) = group.get(at) {
        at += 1;
        if c == ':' {
            return found;
        }
        if c != 'e' {
            let Some(next) = qualifier_end(group, at, c) else {
                return false;
            };
            at = next;
            continue;
        }
        let Some((next, delimiter)) = delimited_end(group, at) else {
            return false;
        };
        found |= delimiter == '|';
        at = next;
    }
    found
}

fn delimited_end(group: &[char], at: usize) -> Option<(usize, char)> {
    let delimiter = *group.get(at)?;
    let closer = match delimiter {
        '{' => '}',
        '[' => ']',
        '(' => ')',
        '<' => '>',
        other => other,
    };
    let len = group[at + 1..].iter().position(|c| *c == closer)?;
    Some((at + len + 2, delimiter))
}

fn digits_end(group: &[char], at: usize) -> Option<usize> {
    let len = group[at..]
        .iter()
        .take_while(|c| c.is_ascii_digit())
        .count();
    (len > 0).then_some(at + len)
}

fn signed_digits_end(group: &[char], at: usize) -> Option<usize> {
    let at = at + usize::from(matches!(group.get(at), Some('+' | '-')));
    digits_end(group, at)
}

fn unit_then_signed_digits_end(group: &[char], at: usize, units: &str) -> Option<usize> {
    let at = at + usize::from(group.get(at).is_some_and(|c| units.contains(*c)));
    signed_digits_end(group, at)
}

fn digits_or_delimited_end(group: &[char], at: usize) -> Option<usize> {
    digits_end(group, at).or_else(|| delimited_end(group, at).map(|(next, _)| next))
}

fn qualifier_end(group: &[char], at: usize, c: char) -> Option<usize> {
    match c {
        '/' | '.' | '@' | '=' | 'p' | '*' | 'r' | 'w' | 'x' | 'A' | 'I' | 'E' | 'R' | 'W' | 'X'
        | 's' | 'S' | 't' | 'U' | 'G' | 'N' | 'D' | 'n' | 'M' | 'T' | 'F' | '^' | '-' | ',' => {
            Some(at)
        }
        '%' => Some(at + usize::from(matches!(group.get(at), Some('b' | 'c')))),
        'a' | 'm' | 'c' => unit_then_signed_digits_end(group, at, "Mwhms"),
        'L' => unit_then_signed_digits_end(group, at, "kKmMpP"),
        'l' => signed_digits_end(group, at),
        'd' => digits_end(group, at),
        'u' | 'g' | 'f' => digits_or_delimited_end(group, at),
        'o' | 'O' => matches!(
            group.get(at),
            Some('n' | 'N' | 'L' | 'l' | 'a' | 'm' | 'c' | 'd')
        )
        .then_some(at + 1),
        '[' => Some(at + group[at..].iter().position(|c| *c == ']')? + 1),
        '+' => {
            let len = group[at..]
                .iter()
                .take_while(|c| c.is_alphanumeric() || **c == '_')
                .count();
            (len > 0).then_some(at + len)
        }
        _ => None,
    }
}

const MODIFIERS: [&str; 3] = ["noglob", "nocorrect", "repeat"];
const KEYWORDS: [&str; 7] = ["then", "do", "else", "if", "elif", "while", "until"];

fn is_word_end(c: char) -> bool {
    c.is_whitespace() || matches!(c, ';' | '|' | '&' | '(' | ')' | '<' | '>' | '{' | '}')
}

fn word_at(chars: &[char], at: usize) -> String {
    chars[at..]
        .iter()
        .take_while(|c| !is_word_end(**c))
        .collect()
}

fn precedes_a_command_word(chars: &[char], at: usize) -> bool {
    let mut before = at;
    while before > 0 && matches!(chars[before - 1], ' ' | '\t') {
        before -= 1;
    }
    let Some(last) = before.checked_sub(1).map(|index| chars[index]) else {
        return true;
    };
    if matches!(last, ';' | '|' | '&' | '(' | '{' | '`' | '\n') {
        return true;
    }
    let mut start = before;
    while start > 0 && !is_word_end(chars[start - 1]) {
        start -= 1;
    }
    KEYWORDS.contains(&word_at(chars, start).as_str())
}

fn modifier_at(chars: &[char], at: usize) -> bool {
    let prev = at.checked_sub(1).map(|before| chars[before]);
    if !prev.is_none_or(|p| is_word_end(p) || p == '`') {
        return false;
    }
    let word = word_at(chars, at);
    MODIFIERS.contains(&word.as_str()) && precedes_a_command_word(chars, at)
}

fn group_text(chars: &[char], open: usize) -> &[char] {
    match matching(chars, open) {
        Some(close) => &chars[open + 1..close],
        None => &chars[open + 1..],
    }
}

#[cfg(test)]
#[path = "zsh_script_tests.rs"]
mod tests;
