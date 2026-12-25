//! Neovim search patterns translated to the `regex` crate (#6585 S8).
//!
//! Follows `:h pattern` with the default 'magic': `\v` `\m` `\M` `\V`
//! switch the magic level, `\c` / `\C` the case, `\zs` / `\ze` set the match
//! start and end. The buffer is searched as one text joined with `\n`, so
//! `\n` and `\_x` match across lines while `.`, `\s` and collections do not.
//! What the `regex` crate cannot express (back references, look-around,
//! `\%V`) is refused with an error instead of matching something else.

use regex::Regex;

/// A compiled search pattern.
#[derive(Debug, Clone)]
pub(super) struct Pattern {
    pub regex: Regex,
    /// Capture group of the match proper when the pattern has `\zs` / `\ze`.
    pub zs_group: Option<usize>,
    /// Capture group index of each `\(` group (`\1` is `groups[0]`).
    pub groups: Vec<usize>,
}

impl Pattern {
    /// Compile `pat`; `ignore_case` is the `:s` `i` flag (`\c` and `\C`
    /// in the pattern win). `tilde` is the previous substitute string `~`
    /// stands for.
    pub(super) fn compile(pat: &str, ignore_case: bool, tilde: &str) -> Result<Self, String> {
        let mut t = Translator {
            chars: pat.chars().collect(),
            i: 0,
            magic: Magic::Magic,
            ignore_case,
            out: String::new(),
            groups: Vec::new(),
            next_group: 1,
            depth: 0,
            zs: None,
            ze: None,
            tilde,
        };
        t.run()?;
        let mut body = std::mem::take(&mut t.out);
        let mut zs_group = None;
        if t.zs.is_some() || t.ze.is_some() {
            // Wrap the match proper in a group of its own; the groups the
            // pattern opens after `\zs` move up by one.
            let (zs, ze) = (t.zs.unwrap_or((0, 0)), t.ze.unwrap_or((body.len(), 0)));
            for g in &mut t.groups {
                if *g > zs.1 {
                    *g += 1;
                }
            }
            zs_group = Some(zs.1 + 1);
            body = format!(
                "{}({}){}",
                &body[..zs.0],
                &body[zs.0..ze.0.max(zs.0)],
                &body[ze.0.max(zs.0)..]
            );
        }
        let flags = if t.ignore_case { "(?m)(?i)" } else { "(?m)" };
        let regex = Regex::new(&format!("{flags}{body}")).map_err(|e| {
            let first = e.to_string();
            format!(
                "E383: Invalid search string: {pat} ({})",
                first.lines().last().unwrap_or("")
            )
        })?;
        Ok(Self {
            regex,
            zs_group,
            groups: t.groups,
        })
    }

    /// The match proper of `caps` (the `\zs`..`\ze` group, else the whole)
    /// and where the whole match starts.
    pub(super) fn span(&self, caps: &regex::Captures<'_>) -> (usize, usize, usize) {
        let whole = caps.get(0).expect("group 0");
        match self.zs_group.and_then(|g| caps.get(g)) {
            Some(m) => (m.start(), m.end(), whole.start()),
            None => (whole.start(), whole.end(), whole.start()),
        }
    }
}

/// Escape `text` so it matches literally in a magic pattern (`*`, `:h
/// star`, `\V` aside).
pub(super) fn escape_magic(text: &str) -> String {
    let mut out = String::new();
    for ch in text.chars() {
        if matches!(ch, '\\' | '/' | '.' | '*' | '$' | '^' | '~' | '[') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Magic {
    VeryNo,
    No,
    Magic,
    Very,
}

struct Translator<'a> {
    chars: Vec<char>,
    i: usize,
    magic: Magic,
    ignore_case: bool,
    out: String,
    /// Regex group index of each `\(` in order.
    groups: Vec<usize>,
    next_group: usize,
    depth: usize,
    /// Output offset and groups opened so far at `\zs` / `\ze`.
    zs: Option<(usize, usize)>,
    ze: Option<(usize, usize)>,
    tilde: &'a str,
}

/// What one pattern item means once the magic level is applied.
enum Item {
    Lit(char),
    /// A special character (`.`, `*`, `(`, `<`, ...) or `\x` atom (`Esc`).
    Special(char),
    Esc(char),
}

impl Translator<'_> {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.i).copied()
    }

    fn next_item(&mut self) -> Option<Item> {
        let ch = self.peek()?;
        self.i += 1;
        if ch == '\\' {
            let Some(next) = self.peek() else {
                return Some(Item::Lit('\\'));
            };
            self.i += 1;
            // Characters whose special meaning a backslash turns on below
            // very magic, and off at very magic.
            let toggles = matches!(
                next,
                '(' | ')' | '|' | '+' | '=' | '?' | '{' | '@' | '<' | '>' | '%'
            );
            let nomagic_toggles = matches!(next, '.' | '*' | '[' | '~');
            let special = match self.magic {
                Magic::Very => false,
                Magic::Magic => toggles,
                Magic::No | Magic::VeryNo => toggles || nomagic_toggles,
            };
            if special {
                return Some(Item::Special(next));
            }
            if toggles || nomagic_toggles || !next.is_ascii_alphanumeric() && next != '_' {
                return Some(Item::Lit(next));
            }
            return Some(Item::Esc(next));
        }
        let special = match self.magic {
            Magic::Very => {
                !ch.is_ascii_alphanumeric() && ch != '_' && ch.is_ascii() && !ch.is_whitespace()
            }
            Magic::Magic => matches!(ch, '.' | '*' | '[' | '~' | '^' | '$'),
            Magic::No | Magic::VeryNo => matches!(ch, '^' | '$'),
        };
        Some(if special {
            Item::Special(ch)
        } else {
            Item::Lit(ch)
        })
    }

    fn push_lit(&mut self, ch: char) {
        self.out.push_str(&regex::escape(&ch.to_string()));
    }

    fn run(&mut self) -> Result<(), String> {
        // `^` is an anchor only at the start of the pattern or a branch,
        // `$` only at its end; `*` there is a literal.
        let mut at_start = true;
        while let Some(item) = self.next_item() {
            let was_start = at_start;
            at_start = false;
            match item {
                Item::Lit(ch) => self.push_lit(ch),
                Item::Special(ch) => match ch {
                    '^' if was_start || self.magic == Magic::Very => {
                        self.out.push('^');
                        at_start = true;
                    }
                    '$' if self.at_branch_end() || self.magic == Magic::Very => self.out.push('$'),
                    '^' | '$' => self.push_lit(ch),
                    '*' if was_start => self.push_lit('*'),
                    '.' => self.out.push('.'),
                    '*' => self.out.push('*'),
                    '+' => self.out.push('+'),
                    '=' | '?' => self.out.push('?'),
                    '~' => {
                        let tilde = self.tilde.to_string();
                        self.out.push_str(&regex::escape(&tilde));
                    }
                    '[' => self.collection(false)?,
                    '{' => self.brace()?,
                    '(' => {
                        self.groups.push(self.next_group);
                        self.next_group += 1;
                        self.depth += 1;
                        self.out.push('(');
                        at_start = true;
                    }
                    '%' if self.peek() == Some('(') => {
                        self.i += 1;
                        self.depth += 1;
                        self.out.push_str("(?:");
                        at_start = true;
                    }
                    ')' if self.depth > 0 => {
                        self.depth -= 1;
                        self.out.push(')');
                    }
                    '|' => {
                        self.out.push('|');
                        at_start = true;
                    }
                    '<' => self.out.push_str(r"\b{start}"),
                    '>' => self.out.push_str(r"\b{end}"),
                    _ => return Err(unsupported(ch)),
                },
                Item::Esc(ch) => self.escape(ch, was_start, &mut at_start)?,
            }
        }
        if self.depth > 0 {
            return Err("E54: Unmatched \\(".to_string());
        }
        Ok(())
    }

    /// True when the next item ends the pattern or a branch (`$` anchors).
    fn at_branch_end(&self) -> bool {
        let rest = &self.chars[self.i..];
        match rest {
            [] => true,
            ['\\', '|' | ')', ..] | ['\\', 'n', ..] => self.magic != Magic::Very,
            ['|' | ')', ..] => self.magic == Magic::Very,
            _ => false,
        }
    }

    fn escape(&mut self, ch: char, was_start: bool, at_start: &mut bool) -> Result<(), String> {
        let class = |c: char| -> Option<&'static str> {
            Some(match c {
                's' => "[ \t]",
                'S' => "[^ \t\n]",
                'd' => "[0-9]",
                'D' => "[^0-9\n]",
                'w' => "[0-9A-Za-z_]",
                'W' => "[^0-9A-Za-z_\n]",
                'a' => "[A-Za-z]",
                'A' => "[^A-Za-z\n]",
                'l' => "[a-z]",
                'L' => "[^a-z\n]",
                'u' => "[A-Z]",
                'U' => "[^A-Z\n]",
                'x' => "[0-9A-Fa-f]",
                'X' => "[^0-9A-Fa-f\n]",
                'o' => "[0-7]",
                'O' => "[^0-7\n]",
                'h' => "[A-Za-z_]",
                'H' => "[^A-Za-z_\n]",
                // 'iskeyword', 'isident', 'isfname', 'isprint' (defaults).
                'k' | 'i' => r"\w",
                'K' | 'I' => r"[A-Za-z_\p{L}]",
                'f' | 'F' => r"[\w/.\-+,#$%~=]",
                'p' | 'P' => r"[^\x00-\x1f\x7f]",
                _ => return None,
            })
        };
        match ch {
            'c' => self.ignore_case = true,
            'C' => self.ignore_case = false,
            'v' => self.magic = Magic::Very,
            'm' => self.magic = Magic::Magic,
            'M' => self.magic = Magic::No,
            'V' => self.magic = Magic::VeryNo,
            'n' => self.out.push_str(r"\n"),
            't' => self.out.push_str(r"\t"),
            'e' => self.out.push_str(r"\x1b"),
            'r' => self.out.push_str(r"\r"),
            'b' => self.out.push_str(r"\x08"),
            'z' => {
                let mark = (self.out.len(), self.next_group - 1);
                match self.peek() {
                    Some('s') if self.depth == 0 => self.zs = Some(mark),
                    Some('e') if self.depth == 0 => self.ze = Some(mark),
                    _ => return Err(unsupported('z')),
                }
                self.i += 1;
                *at_start = was_start;
            }
            '_' => match self.peek() {
                Some('.') => {
                    self.i += 1;
                    self.out.push_str("(?s:.)");
                }
                Some('[') => {
                    self.i += 1;
                    self.collection(true)?;
                }
                Some('^') => {
                    self.i += 1;
                    self.out.push('^');
                }
                Some('$') => {
                    self.i += 1;
                    self.out.push('$');
                }
                Some(c) if class(c).is_some() => {
                    self.i += 1;
                    let cls = class(c).unwrap_or_default();
                    self.out.push_str(&format!("(?:{cls}|\\n)"));
                }
                _ => return Err(unsupported('_')),
            },
            '1'..='9' => return Err("E486: back references (\\1) are not supported".to_string()),
            c => match class(c) {
                Some(cls) => self.out.push_str(cls),
                None => return Err(unsupported(c)),
            },
        }
        Ok(())
    }

    /// `\{n,m}`, `\{-n,m}` and friends (the opening brace is consumed).
    fn brace(&mut self) -> Result<(), String> {
        let mut spec = String::new();
        loop {
            match self.peek() {
                Some('}') => {
                    self.i += 1;
                    break;
                }
                Some('\\') if self.chars.get(self.i + 1) == Some(&'}') => {
                    self.i += 2;
                    break;
                }
                Some(c) if c.is_ascii_digit() || c == ',' || c == '-' => {
                    spec.push(c);
                    self.i += 1;
                }
                _ => return Err("E554: Syntax error in \\{...}".to_string()),
            }
        }
        let lazy = spec.starts_with('-');
        let spec = spec.trim_start_matches('-');
        let quant = match spec.split_once(',') {
            None if spec.is_empty() => "*".to_string(),
            None => format!("{{{spec}}}"),
            Some((lo, hi)) => format!("{{{},{hi}}}", if lo.is_empty() { "0" } else { lo }),
        };
        self.out.push_str(&quant);
        if lazy {
            self.out.push('?');
        }
        Ok(())
    }

    /// A `[...]` collection (the `[` is consumed); `with_nl` for `\_[`.
    /// Without a closing `]` the `[` is a literal, as in neovim.
    fn collection(&mut self, with_nl: bool) -> Result<(), String> {
        let start = self.i;
        let mut body = String::new();
        let negated = self.peek() == Some('^');
        if negated {
            self.i += 1;
        }
        let mut first = true;
        loop {
            let Some(ch) = self.peek() else {
                // No closing bracket: a literal `[`.
                self.i = start;
                self.push_lit('[');
                return Ok(());
            };
            self.i += 1;
            match ch {
                ']' if !first => break,
                '[' if self.peek() == Some(':') => {
                    let rest: String = self.chars[self.i..].iter().collect();
                    let Some(end) = rest.find(":]") else {
                        body.push_str(r"\[");
                        continue;
                    };
                    body.push('[');
                    body.push_str(&rest[..end + 2]);
                    self.i += rest[..end + 2].chars().count();
                }
                '\\' => match self.peek() {
                    Some(e @ ('e' | 't' | 'r' | 'n' | '\\' | ']' | '^' | '-' | 'b')) => {
                        self.i += 1;
                        body.push_str(match e {
                            'e' => r"\x1b",
                            't' => r"\t",
                            'r' => r"\r",
                            'n' => r"\n",
                            'b' => r"\x08",
                            '\\' => r"\\",
                            ']' => r"\]",
                            '^' => r"\^",
                            _ => r"\-",
                        });
                    }
                    _ => body.push_str(r"\\"),
                },
                '-' => body.push('-'),
                c => body.push_str(&regex::escape(&c.to_string()).replace('&', r"\&")),
            }
            first = false;
        }
        let nl = match (negated, with_nl) {
            (true, false) => r"\n",
            (false, true) => r"\n",
            _ => "",
        };
        let caret = if negated { "^" } else { "" };
        self.out.push_str(&format!("[{caret}{body}{nl}]"));
        Ok(())
    }
}

fn unsupported(ch: char) -> String {
    format!("E486: \\{ch} is not supported in RSI search patterns")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn first(pat: &str, text: &str) -> Option<(usize, usize)> {
        let p = Pattern::compile(pat, false, "").ok()?;
        let caps = p.regex.captures(text)?;
        let (s, e, _) = p.span(&caps);
        Some((s, e))
    }

    #[test]
    fn magic_levels_follow_neovim() {
        for (pat, text, expected) in [
            ("o\\+", "foo", Some((1, 3))),
            ("o+", "fo+", Some((1, 3))),
            ("\\vo+", "foo", Some((1, 3))),
            ("(", "a(b", Some((1, 2))),
            ("\\v(a|b)", "xb", Some((1, 2))),
            ("a\\|b", "xb", Some((1, 2))),
            ("\\Va.c", "abc a.c", Some((4, 7))),
            ("\\Ma*", "a*", Some((0, 2))),
            ("a.c", "abc", Some((0, 3))),
            ("\\<bar\\>", "foo(bar)", Some((4, 7))),
            ("\\<bar\\>", "foobar", None),
            ("x\\{2}", "xxx", Some((0, 2))),
            ("x\\{-1,}", "xxx", Some((0, 1))),
            ("[a-c]\\+", "zabcz", Some((1, 4))),
            ("[^a]", "a\nb", Some((2, 3))),
            ("[]a]", "x]", Some((1, 2))),
            ("[[:digit:]]", "a1", Some((1, 2))),
            ("[unclosed", "a[unclosed", Some((1, 10))),
            ("^foo", "a foo", None),
            ("a^", "a^", Some((0, 2))),
            ("*a", "*a", Some((0, 2))),
            ("o$", "fo\nx", Some((1, 2))),
            ("o\\nx", "fo\nx", Some((1, 4))),
            ("o\\_sx", "fo\nx", Some((1, 4))),
            ("\\d\\+", "ab 42", Some((3, 5))),
            ("\\cFOO", "foo", Some((0, 3))),
            ("FOO", "foo", None),
            ("fo\\zso b", "foo bar", Some((2, 5))),
            ("bar\\ze foo", "foo bar foo", Some((4, 7))),
            ("\\(a\\)\\zsb", "ab", Some((1, 2))),
        ] {
            assert_eq!(first(pat, text), expected, "{pat:?} in {text:?}");
        }
    }

    #[test]
    fn unsupported_atoms_are_errors_and_groups_are_numbered() {
        for pat in ["\\(a\\)\\1", "a\\@=", "\\%V", "\\(a"] {
            assert!(Pattern::compile(pat, false, "").is_err(), "{pat}");
        }
        let p = Pattern::compile("\\(a\\)\\zs\\(b\\)", false, "").unwrap();
        assert_eq!(p.groups, vec![1, 3]);
        assert_eq!(p.zs_group, Some(2));
        let p = Pattern::compile("x~y", false, "Q").unwrap();
        assert!(p.regex.is_match("xQy"));
        assert_eq!(escape_magic("a.b*[c]"), "a\\.b\\*\\[c]");
    }
}
