//! #1139: a credential file name built by an expansion, a bracket class or a brace list.

use std::collections::HashMap;
use std::ops::Range;

use super::{CREDENTIAL_FILES, ends_sed_file_command};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum NameText {
    ShellWord,
    ProgramText,
    ToolText,
}

const MAX_VARIANTS: usize = 64;
const MAX_VALUES: usize = 16;
const MIN_PINNED: usize = 2;
const MIN_PINNED_INSIDE_RUN: usize = 3;
const MAX_PINNING_CLASS_WIDTH: u32 = 3;
const MIN_BARE_PREFIX: usize = 3;
/// #1158: the directories pip and Composer keep a credential file in, for a glob inside them.
const CREDENTIAL_HOMES: &[&str] = &[
    "pip/pip.conf",
    "pip/pip.ini",
    ".pip/pip.conf",
    ".config/pip/pip.conf",
    ".config/composer/auth.json",
];
const SHELL_WORD_SEPARATORS: &[char] = &['=', ':', ',', '{', '}', '<', '>', '"', '\'', '@', '$'];
const PARAMETER_VALUE_OPERATORS: &[&str] = &[":-", ":=", ":+", "-", "=", "+"];

enum Token {
    Char(char),
    Class(Class),
    AnyChar,
    AnyRun,
    Expansion {
        any: bool,
        values: Vec<String>,
        origin: Origin,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Origin {
    Word,
    Written,
    Output,
}

struct Class {
    negated: bool,
    items: Vec<ClassItem>,
}

#[derive(Clone, Copy)]
enum ClassItem {
    Char(char),
    Range(char, char),
    Named(fn(&char) -> bool),
}

#[derive(Clone, Copy)]
enum Elem<'a> {
    Char {
        c: char,
        origin: Origin,
        expansion: usize,
    },
    Class(&'a Class),
    AnyChar,
    AnyRun,
    AnyString,
}

impl Elem<'_> {
    fn is_special(&self) -> bool {
        match self {
            Elem::Char { origin, .. } => *origin != Origin::Word,
            Elem::Class(_) | Elem::AnyString => true,
            Elem::AnyChar | Elem::AnyRun => false,
        }
    }

    fn is_pinned(&self) -> bool {
        match self {
            Elem::Char { .. } => true,
            Elem::Class(class) => class.pins(),
            Elem::AnyChar | Elem::AnyRun | Elem::AnyString => false,
        }
    }

    fn takes_one_char(&self) -> bool {
        matches!(self, Elem::Char { .. } | Elem::Class(_) | Elem::AnyChar)
    }

    fn is_char(&self, wanted: char) -> bool {
        matches!(self, Elem::Char { c, .. } if *c == wanted)
    }

    fn is_glob(&self) -> bool {
        matches!(self, Elem::Class(_) | Elem::AnyChar | Elem::AnyRun)
    }

    fn names_own_char(&self, wanted: char) -> bool {
        match self {
            Elem::Char { c, origin, .. } => *c == wanted && *origin != Origin::Output,
            Elem::Class(class) => class.pins() && class.contains(wanted),
            Elem::AnyChar | Elem::AnyRun | Elem::AnyString => false,
        }
    }
}

impl Class {
    fn matches(&self, c: char, component_start: bool) -> bool {
        if c == '/' {
            return false;
        }
        if self.negated {
            return !(component_start && c == '.') && !self.contains(c);
        }
        self.contains(c)
    }

    fn contains(&self, c: char) -> bool {
        self.items.iter().any(|item| match item {
            ClassItem::Char(member) => *member == c,
            ClassItem::Range(low, high) => (*low..=*high).contains(&c),
            ClassItem::Named(test) => test(&c),
        })
    }

    /// #1139: `[m]` picks a character, `[a-z]` is a glob that picks none.
    fn pins(&self) -> bool {
        let width: u32 = self
            .items
            .iter()
            .map(|item| match item {
                ClassItem::Char(_) => 1,
                ClassItem::Range(low, high) => u32::from(*high).saturating_sub(u32::from(*low)) + 1,
                ClassItem::Named(_) => MAX_PINNING_CLASS_WIDTH + 1,
            })
            .sum();
        !self.negated && width <= MAX_PINNING_CLASS_WIDTH
    }
}

fn is_dotfile_glob(span: &[Elem<'_>]) -> bool {
    let starts_with_dot = span.first().is_some_and(|first| match first {
        Elem::Class(class) => class.pins() && class.contains('.'),
        other => other.is_char('.'),
    });
    starts_with_dot
        && span.iter().all(|elem| {
            matches!(
                elem,
                Elem::Char {
                    origin: Origin::Word,
                    ..
                } | Elem::Class(_)
                    | Elem::AnyChar
                    | Elem::AnyRun
            )
        })
}

/// #1139: whether `word` can resolve into a credential file name with its first character and one more from its own text.
pub(super) fn builds_credential_file_name(word: &str, text: NameText) -> bool {
    if !word.contains(['$', '[', '`', '{']) {
        return false;
    }
    let tokens = tokenize(&word.to_lowercase());
    variants(&tokens)
        .iter()
        .any(|elems| elems_name_credential_file(elems, text))
}

/// #1158, #1160: whether a glob path, matched to a credential path component by component, names a literal directory, a literal file name or directory behind or among globbed directories, or a bare name's prefix.
pub(super) fn globs_credential_directory(word: &str, text: NameText) -> bool {
    if !word.contains(['*', '?', '[']) {
        return false;
    }
    let tokens = tokenize(&word.to_lowercase());
    variants(&tokens).iter().any(|elems| {
        elems
            .split(|elem| is_separator(elem, text))
            .any(|piece| piece_globs_credential_path(piece, text))
    })
}

fn piece_globs_credential_path(piece: &[Elem<'_>], text: NameText) -> bool {
    let start = piece
        .iter()
        .rposition(|elem| matches!(elem, Elem::AnyString))
        .map_or(0, |at| at + 1);
    let components: Vec<&[Elem<'_>]> = piece[start..]
        .split(|elem| elem.is_char('/'))
        .filter(|component| !component.is_empty())
        .collect();
    (0..components.len()).any(|first| path_globs_credential_file(&components[first..], text))
}

fn path_globs_credential_file(components: &[&[Elem<'_>]], text: NameText) -> bool {
    let glob = components
        .iter()
        .any(|component| component.iter().any(Elem::is_glob));
    let regex = text != NameText::ShellWord
        && components
            .iter()
            .any(|component| (0..component.len()).any(|at| is_regex_repetition(component, at)));
    if !glob || regex {
        return false;
    }
    let Some((file_name, directories)) = components.split_last() else {
        return false;
    };
    if directories.is_empty() {
        return text == NameText::ShellWord && globs_bare_credential_file(file_name);
    }
    credential_paths()
        .any(|(directory, name)| names_credential_path(directories, file_name, directory, name))
        || entry_paths().any(|(directory, name)| {
            anchors_credential_path(directories, file_name, directory, name)
        })
}

fn globs_bare_credential_file(file_name: &[Elem<'_>]) -> bool {
    let prefix = file_name
        .iter()
        .take_while(|elem| {
            matches!(
                elem,
                Elem::Char {
                    origin: Origin::Word | Origin::Written,
                    ..
                }
            )
        })
        .count();
    prefix >= MIN_BARE_PREFIX && bare_credential_files().any(|name| glob_matches(file_name, name))
}

fn entry_paths() -> impl Iterator<Item = (&'static str, &'static str)> {
    CREDENTIAL_FILES
        .iter()
        .chain(CREDENTIAL_HOMES)
        .filter_map(|entry| entry.rsplit_once('/'))
}

fn credential_paths() -> impl Iterator<Item = (&'static str, &'static str)> {
    entry_paths().flat_map(|(directory, name)| {
        std::iter::once(name)
            .chain(bare_credential_files())
            .map(move |name| (directory, name))
    })
}

fn bare_credential_files() -> impl Iterator<Item = &'static str> {
    CREDENTIAL_FILES
        .iter()
        .copied()
        .filter(|entry| !entry.contains('/') && !entry.starts_with('.'))
}

fn names_credential_path(
    directories: &[&[Elem<'_>]],
    file_name: &[Elem<'_>],
    directory: &str,
    name: &str,
) -> bool {
    if !glob_matches(file_name, name) {
        return false;
    }
    let entry: Vec<&str> = directory.split('/').collect();
    names_directories_literally(directories, &entry)
        || (names_literally(file_name, name) && names_first_directory(directories, &entry, true))
}

fn anchors_credential_path(
    directories: &[&[Elem<'_>]],
    file_name: &[Elem<'_>],
    directory: &str,
    name: &str,
) -> bool {
    let entry: Vec<&str> = directory.split('/').collect();
    glob_matches(file_name, name) && names_first_directory(directories, &entry, false)
}

fn names_directories_literally(directories: &[&[Elem<'_>]], entry: &[&str]) -> bool {
    let named: Vec<&[Elem<'_>]> = directories
        .iter()
        .copied()
        .filter(|component| !is_globstar(component))
        .collect();
    named.len() == entry.len()
        && named
            .iter()
            .zip(entry)
            .all(|(component, name)| names_literally(component, name))
}

fn names_first_directory(directories: &[&[Elem<'_>]], entry: &[&str], anchored: bool) -> bool {
    let globstars = directories
        .iter()
        .take_while(|component| is_globstar(component))
        .count();
    let (Some((first, rest)), Some((first_name, rest_names))) =
        (directories[globstars..].split_first(), entry.split_first())
    else {
        return false;
    };
    let names_first_char = first
        .first()
        .zip(first_name.chars().next())
        .is_some_and(|(elem, c)| elem.names_own_char(c));
    names_first_char
        && glob_matches(first, first_name)
        && directories_match(
            rest,
            rest_names,
            anchored || names_literally(first, first_name),
        )
}

fn directories_match(directories: &[&[Elem<'_>]], entry: &[&str], anchored: bool) -> bool {
    let Some((first, rest)) = directories.split_first() else {
        return anchored && entry.is_empty();
    };
    let Some((name, names)) = entry.split_first() else {
        return is_globstar(first) && directories_match(rest, entry, anchored);
    };
    if is_globstar(first) {
        return directories_match(rest, entry, anchored)
            || (glob_matches(first, name) && directories_match(directories, names, anchored));
    }
    glob_matches(first, name)
        && directories_match(rest, names, anchored || names_literally(first, name))
}

fn is_globstar(component: &[Elem<'_>]) -> bool {
    matches!(component, [Elem::AnyRun, Elem::AnyRun])
}

fn names_literally(component: &[Elem<'_>], name: &str) -> bool {
    component.len() == name.chars().count()
        && component
            .iter()
            .zip(name.chars())
            .all(|(elem, c)| elem.names_own_char(c))
}

fn glob_matches(file_name: &[Elem<'_>], name: &str) -> bool {
    let name: Vec<char> = name.chars().collect();
    let mut reachable = vec![false; name.len() + 1];
    reachable[0] = true;
    for elem in file_name {
        reachable = glob_step(*elem, &reachable, &name);
    }
    reachable[name.len()]
}

fn glob_step(elem: Elem<'_>, reachable: &[bool], name: &[char]) -> Vec<bool> {
    let mut next = vec![false; reachable.len()];
    for taken in (0..reachable.len()).filter(|&taken| reachable[taken]) {
        next[glob_ends(elem, name, taken)]
            .iter_mut()
            .for_each(|slot| *slot = true);
    }
    next
}

fn glob_ends(elem: Elem<'_>, name: &[char], taken: usize) -> Range<usize> {
    let run = match elem {
        Elem::AnyString => name.len() - taken,
        Elem::AnyRun => name[taken..]
            .iter()
            .enumerate()
            .take_while(|(offset, c)| glob_takes(**c, taken + offset == 0))
            .count(),
        Elem::Char { .. } | Elem::Class(_) | Elem::AnyChar => {
            let matched = name
                .get(taken)
                .is_some_and(|c| takes_one_char(elem, *c, taken == 0));
            return taken + 1..taken + 1 + usize::from(matched);
        }
    };
    taken..taken + run + 1
}

fn takes_one_char(elem: Elem<'_>, c: char, component_start: bool) -> bool {
    match elem {
        Elem::Char { c: wanted, .. } => wanted == c,
        Elem::Class(class) => class.matches(c, component_start),
        Elem::AnyChar => glob_takes(c, component_start),
        Elem::AnyRun | Elem::AnyString => false,
    }
}

fn tokenize(word: &str) -> Vec<Token> {
    let chars: Vec<char> = word.chars().collect();
    let mut tokens = Vec::new();
    let mut at = 0;
    while at < chars.len() {
        let (token, next) = next_token(&chars, at);
        tokens.push(token);
        at = next;
    }
    tokens
}

fn next_token(chars: &[char], at: usize) -> (Token, usize) {
    match chars[at] {
        '$' => dollar_token(chars, at),
        '`' => backtick_token(chars, at),
        '[' => class_token(chars, at),
        '{' => brace_token(chars, at),
        '*' => (Token::AnyRun, at + 1),
        '?' => (Token::AnyChar, at + 1),
        '\\' => escaped_token(chars, at),
        c => (Token::Char(c), at + 1),
    }
}

fn escaped_token(chars: &[char], at: usize) -> (Token, usize) {
    match chars.get(at + 1) {
        Some(&c @ ('[' | ']' | '*' | '?' | '$' | '{' | '}' | '`')) => (Token::Char(c), at + 2),
        _ => (Token::Char('/'), at + 1),
    }
}

fn dollar_token(chars: &[char], at: usize) -> (Token, usize) {
    let any = || Token::Expansion {
        any: true,
        values: Vec::new(),
        origin: Origin::Output,
    };
    match chars.get(at + 1) {
        Some('(') => enclosed_token(chars, at + 1, ('(', ')'), command_values, Origin::Output),
        Some('{') => enclosed_token(chars, at + 1, ('{', '}'), parameter_values, Origin::Written),
        Some('[') => enclosed_token(chars, at + 1, ('[', ']'), |_| Vec::new(), Origin::Output),
        Some(c) if c.is_ascii_alphabetic() || *c == '_' => {
            let end = chars[at + 1..]
                .iter()
                .position(|c| !(c.is_ascii_alphanumeric() || *c == '_'))
                .map_or(chars.len(), |length| at + 1 + length);
            (any(), end)
        }
        Some(c) if c.is_ascii_digit() || "@*#?-$!".contains(*c) => (any(), at + 2),
        _ => (Token::Char('$'), at + 1),
    }
}

fn enclosed_token(
    chars: &[char],
    open_at: usize,
    (open, close): (char, char),
    values: fn(&str) -> Vec<String>,
    origin: Origin,
) -> (Token, usize) {
    let close_at = closing(chars, open_at, open, close).unwrap_or(chars.len());
    let content: String = chars[open_at + 1..close_at].iter().collect();
    let token = Token::Expansion {
        any: true,
        values: values(&content),
        origin,
    };
    (token, (close_at + 1).min(chars.len()))
}

fn backtick_token(chars: &[char], at: usize) -> (Token, usize) {
    let close_at = chars[at + 1..]
        .iter()
        .position(|c| *c == '`')
        .map_or(chars.len(), |length| at + 1 + length);
    let content: String = chars[at + 1..close_at].iter().collect();
    let token = Token::Expansion {
        any: true,
        values: command_values(&content),
        origin: Origin::Output,
    };
    (token, (close_at + 1).min(chars.len()))
}

fn closing(chars: &[char], open_at: usize, open: char, close: char) -> Option<usize> {
    let mut depth = 0usize;
    for (index, &c) in chars.iter().enumerate().skip(open_at) {
        if c == open {
            depth += 1;
            continue;
        }
        if c != close {
            continue;
        }
        depth -= 1;
        if depth == 0 {
            return Some(index);
        }
    }
    None
}

fn command_values(content: &str) -> Vec<String> {
    let words: Vec<String> = content
        .split_whitespace()
        .map(unquoted)
        .filter(|word| !word.is_empty())
        .collect();
    if words.len() > MAX_VALUES {
        return Vec::new();
    }
    words
}

fn parameter_values(content: &str) -> Vec<String> {
    let body = content.trim_start_matches(['#', '!']);
    let rest = after_subscript(&body[parameter_name_length(body)..]);
    PARAMETER_VALUE_OPERATORS
        .iter()
        .find_map(|operator| rest.strip_prefix(operator))
        .map(|value| vec![unquoted(value)])
        .unwrap_or_default()
}

fn parameter_name_length(body: &str) -> usize {
    let name = body
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(body.len());
    if name > 0 {
        return name;
    }
    body.chars().next().map_or(0, char::len_utf8)
}

fn after_subscript(rest: &str) -> &str {
    let Some(subscript) = rest.strip_prefix('[') else {
        return rest;
    };
    subscript
        .find(']')
        .map_or(rest, |close| &subscript[close + 1..])
}

fn unquoted(word: &str) -> String {
    word.chars().filter(|c| !matches!(c, '\'' | '"')).collect()
}

fn class_token(chars: &[char], at: usize) -> (Token, usize) {
    let negated = matches!(chars.get(at + 1), Some('!' | '^'));
    let first = at + 1 + usize::from(negated);
    let mut index = first;
    let mut items = Vec::new();
    while let Some(&c) = chars.get(index) {
        if c == ']' && index > first {
            return (Token::Class(Class { negated, items }), index + 1);
        }
        let (item, next) = class_item(chars, index);
        items.push(item);
        index = next;
    }
    (Token::Char('['), at + 1)
}

fn class_item(chars: &[char], at: usize) -> (ClassItem, usize) {
    if let Some(named) = named_class(chars, at) {
        return named;
    }
    match chars.get(at + 1..at + 3) {
        Some(['-', end]) if *end != ']' => (ClassItem::Range(chars[at], *end), at + 3),
        _ => (ClassItem::Char(chars[at]), at + 1),
    }
}

fn named_class(chars: &[char], at: usize) -> Option<(ClassItem, usize)> {
    if chars.get(at..at + 2)? != ['[', ':'] {
        return None;
    }
    let close = (at + 2..chars.len().saturating_sub(1))
        .find(|&index| chars[index] == ':' && chars[index + 1] == ']')?;
    let name: String = chars[at + 2..close].iter().collect();
    Some((ClassItem::Named(named_class_test(&name)), close + 2))
}

fn named_class_test(name: &str) -> fn(&char) -> bool {
    match name {
        "alpha" | "upper" | "lower" => char::is_ascii_alphabetic,
        "alnum" => char::is_ascii_alphanumeric,
        "digit" => char::is_ascii_digit,
        "xdigit" => char::is_ascii_hexdigit,
        "space" | "blank" => char::is_ascii_whitespace,
        "punct" => char::is_ascii_punctuation,
        "cntrl" => char::is_ascii_control,
        _ => |_| true,
    }
}

fn brace_token(chars: &[char], at: usize) -> (Token, usize) {
    let literal = (Token::Char('{'), at + 1);
    let Some(close_at) = closing(chars, at, '{', '}') else {
        return literal;
    };
    let content: String = chars[at + 1..close_at].iter().collect();
    if content.contains(char::is_whitespace) {
        return literal;
    }
    let parts = top_level_parts(&content);
    if parts.len() > MAX_VALUES || (parts.len() < 2 && content.contains("..")) {
        let any = Token::Expansion {
            any: true,
            values: Vec::new(),
            origin: Origin::Written,
        };
        return (any, close_at + 1);
    }
    if parts.len() < 2 {
        return literal;
    }
    let token = Token::Expansion {
        any: false,
        values: parts.iter().map(|part| unquoted(part)).collect(),
        origin: Origin::Written,
    };
    (token, close_at + 1)
}

fn top_level_parts(content: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0;
    for (index, c) in content.char_indices() {
        match c {
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                parts.push(&content[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    parts.push(&content[start..]);
    parts
}

fn variants(tokens: &[Token]) -> Vec<Vec<Elem<'_>>> {
    let mut variants = vec![Vec::new()];
    for (expansion, token) in tokens.iter().enumerate() {
        let options = token_options(token, expansion);
        if let [only] = options.as_slice() {
            variants
                .iter_mut()
                .for_each(|variant| variant.extend_from_slice(only));
            continue;
        }
        if variants.len() * options.len() > MAX_VARIANTS {
            variants
                .iter_mut()
                .for_each(|variant| variant.push(Elem::AnyString));
            continue;
        }
        variants = variants
            .iter()
            .flat_map(|variant| {
                options
                    .iter()
                    .map(move |option| [variant.as_slice(), option.as_slice()].concat())
            })
            .collect();
    }
    variants
}

fn token_options(token: &Token, expansion: usize) -> Vec<Vec<Elem<'_>>> {
    match token {
        Token::Char(c) => vec![vec![Elem::Char {
            c: *c,
            origin: Origin::Word,
            expansion,
        }]],
        Token::Class(class) => vec![vec![Elem::Class(class)]],
        Token::AnyChar => vec![vec![Elem::AnyChar]],
        Token::AnyRun => vec![vec![Elem::AnyRun]],
        Token::Expansion {
            any,
            values,
            origin,
        } => {
            let mut options: Vec<Vec<Elem<'_>>> = values
                .iter()
                .map(|value| {
                    value
                        .chars()
                        .map(|c| Elem::Char {
                            c,
                            origin: *origin,
                            expansion,
                        })
                        .collect()
                })
                .collect();
            if *any || options.is_empty() {
                options.push(vec![Elem::AnyString]);
            }
            options
        }
    }
}

fn elems_name_credential_file(elems: &[Elem<'_>], text: NameText) -> bool {
    elems
        .split(|elem| is_separator(elem, text))
        .any(|piece| piece_names_credential_file(piece, text))
}

fn is_separator(elem: &Elem<'_>, text: NameText) -> bool {
    let Elem::Char { c, .. } = elem else {
        return false;
    };
    if text == NameText::ToolText {
        return !(c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/' | '~'));
    }
    SHELL_WORD_SEPARATORS.contains(c)
}

fn piece_names_credential_file(piece: &[Elem<'_>], text: NameText) -> bool {
    let trailing_slashes = piece
        .iter()
        .rev()
        .take_while(|elem| elem.is_char('/'))
        .count();
    let piece = &piece[..piece.len() - trailing_slashes];
    let longest = CREDENTIAL_FILES
        .iter()
        .map(|file| file.len())
        .max()
        .unwrap_or(0);
    let mut one_char = 0;
    let mut special = false;
    for start in (0..piece.len()).rev() {
        let elem = piece[start];
        one_char += usize::from(elem.takes_one_char());
        special |= elem.is_special();
        if one_char > longest || (text != NameText::ShellWord && is_regex_repetition(piece, start))
        {
            return false;
        }
        if special && elem.is_pinned() && start_names_credential_file(piece, start, text) {
            return true;
        }
    }
    false
}

fn start_names_credential_file(piece: &[Elem<'_>], start: usize, text: NameText) -> bool {
    CREDENTIAL_FILES.iter().any(|file| {
        let Some(minimum) = minimum_pinned(piece, start, file, text) else {
            return false;
        };
        let name: Vec<char> = file.chars().collect();
        best_pinned(&piece[start..], &name).is_some_and(|pinned| pinned >= minimum)
    })
}

fn is_regex_repetition(piece: &[Elem<'_>], at: usize) -> bool {
    matches!(piece.get(at..at + 2), Some([Elem::Class(_), Elem::AnyRun]))
}

fn minimum_pinned(piece: &[Elem<'_>], start: usize, file: &str, text: NameText) -> Option<usize> {
    let after_boundary =
        start == 0 || matches!(piece[start - 1], Elem::AnyString) || piece[start - 1].is_char('/');
    if after_boundary && is_dotfile_glob(&piece[start..]) {
        return Some(1);
    }
    if after_boundary {
        return Some(MIN_PINNED);
    }
    if text != NameText::ToolText {
        return None;
    }
    if file.starts_with('.') {
        return Some(MIN_PINNED_INSIDE_RUN);
    }
    literal_prefix(&piece[..start])
        .is_some_and(|prefix| ends_sed_file_command(&prefix))
        .then_some(MIN_PINNED_INSIDE_RUN)
}

fn literal_prefix(before: &[Elem<'_>]) -> Option<String> {
    let mut prefix = Vec::new();
    for elem in before.iter().rev() {
        let Elem::Char { c, .. } = elem else {
            return None;
        };
        if *c == '/' {
            break;
        }
        prefix.push(*c);
    }
    Some(prefix.into_iter().rev().collect())
}

const NEED_OWN: u8 = 1;
const NEED_FILE_NAME: u8 = 2;

#[derive(Clone, Copy)]
enum Pin {
    Unpinned,
    Output(usize),
    Own,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Step {
    at: usize,
    taken: usize,
    need: u8,
    first_output: Option<usize>,
}

fn best_pinned(span: &[Elem<'_>], name: &[char]) -> Option<usize> {
    let mut search = NameSearch {
        span,
        name,
        file_name_at: name
            .iter()
            .rposition(|c| *c == '/')
            .map_or(0, |slash| slash + 1),
        memo: HashMap::new(),
    };
    search.best(Step {
        at: 0,
        taken: 0,
        need: NEED_OWN | NEED_FILE_NAME,
        first_output: None,
    })
}

struct NameSearch<'s, 'a> {
    span: &'s [Elem<'a>],
    name: &'s [char],
    file_name_at: usize,
    memo: HashMap<Step, Option<usize>>,
}

impl NameSearch<'_, '_> {
    fn best(&mut self, step: Step) -> Option<usize> {
        if let Some(known) = self.memo.get(&step) {
            return *known;
        }
        let found = self.match_elem(step);
        self.memo.insert(step, found);
        found
    }

    fn match_elem(&mut self, step: Step) -> Option<usize> {
        let Some(&elem) = self.span.get(step.at) else {
            return (step.taken == self.name.len() && step.need == 0).then_some(0);
        };
        let component_start = self.component_start(step.taken);
        let next = self.name.get(step.taken).copied();
        match elem {
            Elem::Char {
                c,
                origin,
                expansion,
            } => {
                let pin = match origin {
                    Origin::Output => Pin::Output(expansion),
                    Origin::Word | Origin::Written => Pin::Own,
                };
                self.one_char(step, next == Some(c), pin)
            }
            Elem::Class(class) => {
                let matched = next.is_some_and(|n| class.matches(n, component_start));
                let pin = if class.pins() {
                    Pin::Own
                } else {
                    Pin::Unpinned
                };
                self.one_char(step, matched, pin)
            }
            Elem::AnyChar => {
                let matched = next.is_some_and(|n| glob_takes(n, component_start));
                self.one_char(step, matched, Pin::Unpinned)
            }
            Elem::AnyRun => self.run(step, true),
            Elem::AnyString => self.run(step, false),
        }
    }

    fn component_start(&self, taken: usize) -> bool {
        taken == 0 || self.name[taken - 1] == '/'
    }

    fn one_char(&mut self, step: Step, matched: bool, pin: Pin) -> Option<usize> {
        if !matched {
            return None;
        }
        let next = Step {
            at: step.at + 1,
            taken: step.taken + 1,
            ..step
        };
        let Some(pinned) = self.pinned_step(next, step.taken, pin) else {
            return self.best(next);
        };
        self.best(pinned).map(|rest| rest + 1)
    }

    fn pinned_step(&self, next: Step, name_at: usize, pin: Pin) -> Option<Step> {
        let file_name = u8::from(name_at >= self.file_name_at) * NEED_FILE_NAME;
        let (own, first_output) = match pin {
            Pin::Unpinned => return None,
            Pin::Own => (NEED_OWN, next.first_output),
            Pin::Output(expansion) => {
                let second = next.first_output.is_some_and(|first| first != expansion);
                (
                    u8::from(second) * NEED_OWN,
                    next.first_output.or(Some(expansion)),
                )
            }
        };
        Some(Step {
            need: next.need & !(own | file_name),
            first_output,
            ..next
        })
    }

    fn run(&mut self, step: Step, glob: bool) -> Option<usize> {
        let component_start = self.component_start(step.taken);
        let mut best = None;
        for end in step.taken..=self.name.len() {
            if glob
                && end > step.taken
                && !glob_takes(self.name[end - 1], component_start && end - 1 == step.taken)
            {
                break;
            }
            let need = step.need & !self.fills_file_name(step.taken, end, glob);
            best = best.max(self.best(Step {
                at: step.at + 1,
                taken: end,
                need,
                ..step
            }));
        }
        best
    }

    fn fills_file_name(&self, taken: usize, end: usize, glob: bool) -> u8 {
        let whole_file_name =
            !glob && taken > 0 && taken == self.file_name_at && end == self.name.len();
        u8::from(whole_file_name) * NEED_FILE_NAME
    }
}

fn glob_takes(c: char, component_start: bool) -> bool {
    c != '/' && !(component_start && c == '.')
}

#[cfg(test)]
mod tests {
    use super::{NameText, builds_credential_file_name, globs_credential_directory};

    fn builds(word: &str, text: NameText) -> bool {
        builds_credential_file_name(word, text)
    }

    #[test]
    fn expansions_classes_and_brace_lists_build_a_name() {
        for word in [
            ".np$(echo mrc)",
            ".np`echo mrc`",
            ".np${x}mrc",
            ".np$x",
            ".np[m]rc",
            "[.]npmrc",
            ".np[[:lower:]]rc",
            ".$(echo npmrc)",
            "$(echo .np)mrc",
            ".np{m,}rc",
            "${x:-.npmrc}",
            "--userconfig=.np$(echo mrc)",
            "head:.np$(echo mrc)",
            "~/.docker/conf$(echo ig.json)",
            "pip.co[n]f",
            "$home/.np[m]rc/",
        ] {
            assert!(builds(word, NameText::ShellWord), "{word}");
        }
    }

    #[test]
    fn a_name_needs_its_first_character_and_one_more_from_the_word() {
        for word in [
            ".$x",
            "$x.conf",
            "${name}.toml",
            "$x/config.json",
            "foo$(date)",
            ".{bash,zsh}rc",
            "[!.]npmrc",
            "src/[id].tsx",
            ".npmrc",
            ".np[m]rc.example",
            "$(dirname ~/.npmrc)",
            "`ls ~/.npmrc`",
            "~/$(echo .npmrc)",
            "~/.config/$x",
            ".co$x",
            "[a-z][a-z0-9]*",
            "[a-z_][a-z0-9_]*",
            "p[a-z]*",
        ] {
            assert!(!builds(word, NameText::ShellWord), "{word}");
        }
        for word in [
            ".n$x",
            "~/.docker/$(echo config.json)",
            "~/.docker/$x",
            "~/.cargo/$(ls)",
            "~/.config/gh/$x",
            "$(echo .np)$(echo mrc)",
            "`echo .np``echo mrc`",
            ".[!.]*",
            "[.][!.]*",
            "[.]?*",
            ".np[a-z]rc",
        ] {
            assert!(builds(word, NameText::ShellWord), "{word}");
        }
    }

    #[test]
    fn program_text_reads_a_class_repetition_as_a_regex() {
        assert!(builds(".n[a-z]*", NameText::ShellWord));
        assert!(!builds(".n[a-z]*", NameText::ProgramText));
        assert!(!builds("s/.[^.]*$//", NameText::ProgramText));
        assert!(builds(".np[m]rc", NameText::ProgramText));
    }

    #[test]
    fn tool_text_finds_a_name_inside_a_run() {
        assert!(builds("1r.np$(echo mrc)", NameText::ToolText));
        assert!(!builds("1r.np$(echo mrc)", NameText::ShellWord));
        assert!(builds("1rpip.co$(echo nf)", NameText::ToolText));
        assert!(builds("system(\"cat .np[m]rc\")", NameText::ToolText));
        assert!(!builds("x.n$y", NameText::ToolText));
        assert!(!builds("serverpip.co$x", NameText::ToolText));
        assert!(!builds("{print $1, $nf}", NameText::ToolText));
    }

    #[test]
    fn a_glob_behind_a_credential_directory_matches_its_files() {
        for word in [
            "~/.docker/*",
            "~/.docker/config.*",
            "~/.docker/c?nfig.json",
            "~/.docker/[!x]*",
            "~/.dock[e]r/*",
            "~/.cargo/*.toml",
            "~/.config/gh/*",
            "$home/.m2/*.xml",
            "${home}/.gradle/*",
            "vendor/composer/*",
            ".{docker,gem}/*",
            "~/.docker/**/*.json",
            "~/.docker/*/",
            "--config=~/.docker/*",
        ] {
            assert!(
                globs_credential_directory(word, NameText::ShellWord),
                "{word}"
            );
        }
        for word in [
            "~/.docker",
            "~/.docker/config.json",
            "~/.docker/$x",
            "~/.docker/*.txt",
            "~/.docker/.*",
            "~/.docker/contexts/*",
            "~/.config/*",
            "~/.cargo/registry/*",
            "my.docker/*",
            "$(echo ~/.docker)/*",
            "src/*",
            "*.conf",
            "*/*",
        ] {
            assert!(
                !globs_credential_directory(word, NameText::ShellWord),
                "{word}"
            );
        }
    }

    #[test]
    fn a_glob_in_the_directory_of_a_named_credential_file_matches_it() {
        for word in [
            "~/.config/*/hosts.yml",
            "~/.d*/config.json",
            "~/.*/credentials",
            "~/.config/pip/*",
            "pip.c*",
            "~/.config/g?/hosts.yml",
            "~/.[cd]*/config.json",
            "$home/.*/settings.xml",
            "~/.config/**/hosts.yml",
            "~/.*/*/hosts.yml",
            "~/.config/*/auth.json",
            "~/.pip/*",
            "cred*.toml",
            "${x}pip.*",
            "--config=~/.d*/config.json",
        ] {
            assert!(
                globs_credential_directory(word, NameText::ShellWord),
                "{word}"
            );
        }
        for word in [
            "*/*",
            "*/auth.json",
            "*/config.json",
            "*/credentials",
            "src/*/config.json",
            "~/.config/*/config.yml",
            "~/.config/*/hosts.yml.bak",
            "~/**/hosts.yml",
            "$x/hosts.yml",
            "pi*",
            "*.ini",
            "pipeline*",
            "src/pip/*.py",
            "$(echo ~/.d)*/config.json",
        ] {
            assert!(
                !globs_credential_directory(word, NameText::ShellWord),
                "{word}"
            );
        }
    }

    #[test]
    fn a_glob_in_the_directory_and_the_file_name_behind_a_named_directory_matches_it() {
        for word in [
            "~/.config/*/*",
            "~/.config/*/*.yml",
            "~/.config/*/hosts.y?l",
            "~/.config/*/*.json",
            "~/.config/*/*.conf",
            "~/.config/g*/*",
            "~/.config/c*/a*",
            "~/.config/*/[ah]*",
            "~/.config/**/*",
            "$home/.config/*/*",
            ".config/*/*",
            "~/.*/gh/*",
            "~/.c*/gh/*.yml",
            "--config=~/.config/*/*",
        ] {
            assert!(
                globs_credential_directory(word, NameText::ShellWord),
                "{word}"
            );
        }
        for word in [
            "*/*",
            "*/*.txt",
            "src/*/*",
            "src/*/*.rs",
            "~/*/*",
            "~/.config/*/*.toml",
            "~/.config/*/*.bak",
            "~/.config/*/.*",
            "~/.config/*/*/*",
            "~/.c*/*/*",
            "~/.*/*/*",
            "~/**/*",
            "~/.docker/*/*",
            "~/.cargo/*/*",
            "~/.config/gh/*/*",
            "$x/*/*",
        ] {
            assert!(
                !globs_credential_directory(word, NameText::ShellWord),
                "{word}"
            );
        }
        assert!(globs_credential_directory(
            "cat ~/.config/*/*",
            NameText::ProgramText
        ));
        assert!(!globs_credential_directory(
            "~/.config/[a-z]*/[a-z]*",
            NameText::ProgramText
        ));
    }

    #[test]
    fn program_text_reads_a_class_run_behind_a_credential_directory_as_a_regex() {
        assert!(globs_credential_directory(
            "~/.docker/[a-z]*",
            NameText::ShellWord
        ));
        assert!(!globs_credential_directory(
            "~/.docker/[a-z]*",
            NameText::ProgramText
        ));
        assert!(globs_credential_directory(
            "cat ~/.docker/*",
            NameText::ProgramText
        ));
        assert!(!globs_credential_directory(
            "~/.config/[a-z]*/hosts.yml",
            NameText::ProgramText
        ));
        assert!(globs_credential_directory(
            "~/.config/[a-z]*/hosts.yml",
            NameText::ShellWord
        ));
    }
}
