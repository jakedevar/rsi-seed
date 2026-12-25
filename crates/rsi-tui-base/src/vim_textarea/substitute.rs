//! Ex commands of the engine's `:` line (#6585 S8): `:[range]s/pat/rep/
//! [flags] [count]`, `:&`, `:&&`, `:~`, `:[range]` (go to a line) and
//! `:noh`, ported from neovim's `ex_cmds.c` `do_sub` and `ex_docmd.c` ranges.
//! The normal-mode `&` and `g&` repeat a substitute through here. Flags: `&`
//! `e` `g` `i` `I` `n` `r` (and `p` `#` `l`, which print nothing here); `c`
//! needs an interactive prompt and is refused. A command the engine does not
//! know is left in [`VimState::pending_ex`] for the surface (the file viewer
//! runs `:w`, `:q` and its other commands from there).

use super::edit_ops::replace_rows;
use super::marks;
use super::motions::move_cursor_to;
use super::pattern::Pattern;
use super::range::first_non_blank;
use super::search::{Hay, add_history, not_found, row_hits, split_pattern, with_globals};
use super::state::VimState;
use crate::textarea_cursor::CursorPos;
use ratatui_textarea::TextArea;

/// Run one `:` command line.
pub(super) fn execute_ex(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    text: &str,
) -> Result<(), String> {
    let n = textarea.lines().len();
    let cur = textarea.cursor_pos().0;
    let cmd = text.trim_start_matches([' ', ':']);
    let (range, rest) = parse_range(cmd, cur, n, &|name| marks::mark_row(state, name))?;
    let rest = rest.trim_start();
    let name_len = rest.chars().take_while(char::is_ascii_alphabetic).count();
    let name = &rest[..name_len];
    if rest.is_empty() {
        // `:N`: go to the line, keeping the column ('nostartofline'). As
        // in neovim it leaves `''` alone.
        if let Some((_, last)) = range {
            let col = textarea.cursor_pos().1;
            let len = textarea.lines()[last].chars().count();
            move_cursor_to(textarea, last, col.min(len.saturating_sub(1)));
        }
        return Ok(());
    }
    let (line1, line2) = range.unwrap_or((cur, cur));
    if mark_command(state, rest, name, line2)? {
        return Ok(());
    }
    if !name.is_empty() && "nohlsearch".starts_with(name) && name.len() >= 3 {
        with_globals(|g| g.no_hl = true);
        return Ok(());
    }
    let sub = if let Some(args) = rest.strip_prefix('&') {
        // `:&&` keeps the flags; `:&` drops them.
        let keep = args.starts_with('&');
        Sub::repeat(&args[usize::from(keep)..], keep, false)?
    } else if let Some(args) = rest.strip_prefix('~') {
        Sub::repeat(args, false, true)?
    } else if !name.is_empty() && "substitute".starts_with(name) {
        let after = &rest[name_len..];
        match after.chars().next() {
            Some(d) if !d.is_alphanumeric() && !matches!(d, '\\' | '"' | '|' | ' ' | '&') => {
                Sub::parse(&after[d.len_utf8()..], d)?
            }
            _ => Sub::repeat(after, false, false)?,
        }
    } else {
        state.pending_ex = Some(text.to_string());
        return Ok(());
    };
    let before = textarea.lines().to_vec();
    substitute(textarea, state, sub, line1, line2, n)?;
    if textarea.lines() != before.as_slice() {
        // `'[` / `']`: the range's first and last line; `'.`: the last
        // substituted line (neovim's `do_sub`, #6585 S11).
        let added = textarea.lines().len() as isize - n as isize;
        let last = (line2 as isize + added).max(line1 as isize) as usize;
        marks::set_changed(state, (line1, 0), (last, 0));
        marks::set_last_change(state, (textarea.cursor_pos().0, 0));
    }
    Ok(())
}

/// `:[range]ma[rk] {a-z}`, `:[range]k{a-z}` (set the mark on the range's
/// last line, column 0) and `:delm[arks] {marks}` / `:delm!` (#6585 S11).
/// False when `rest` is not one of them.
fn mark_command(state: &mut VimState, rest: &str, name: &str, line: usize) -> Result<bool, String> {
    let set_arg = if name.len() >= 2 && "mark".starts_with(name) {
        Some(rest[name.len()..].trim())
    } else if rest.starts_with('k') && !"keepjumps".starts_with(name) {
        Some(rest[1..].trim())
    } else {
        None
    };
    if let Some(arg) = set_arg {
        let mut chars = arg.chars();
        return match (chars.next(), chars.next()) {
            (Some(m), None) if marks::set_mark(state, m, (line, 0)) => Ok(true),
            (None, _) => Err("E471: Argument required".to_string()),
            _ => Err("E191: Argument must be a letter or forward/backward quote".to_string()),
        };
    }
    if name.len() < 4 || !"delmarks".starts_with(name) {
        return Ok(false);
    }
    let arg = &rest[name.len()..];
    if let Some(after) = arg.strip_prefix('!') {
        if !after.trim().is_empty() {
            return Err("E474: Invalid argument".to_string());
        }
        for m in 'a'..='z' {
            marks::delete_mark(state, m);
        }
        return Ok(true);
    }
    let arg: Vec<char> = arg.chars().filter(|c| !c.is_whitespace()).collect();
    if arg.is_empty() {
        return Err("E471: Argument required".to_string());
    }
    let mut i = 0;
    while i < arg.len() {
        // `a-d` deletes a range of marks.
        if i + 2 < arg.len() && arg[i + 1] == '-' && arg[i].is_ascii_lowercase() {
            for m in arg[i]..=arg[i + 2] {
                marks::delete_mark(state, m);
            }
            i += 3;
        } else {
            marks::delete_mark(state, arg[i]);
            i += 1;
        }
    }
    Ok(true)
}

/// One address (`.`, `$`, `N`, then `+N` / `-N` offsets) of a range.
/// `marks` gives the row of a mark (`'a`, `'<`).
fn parse_address<'a>(
    s: &'a str,
    cur: usize,
    n: usize,
    marks: &dyn Fn(char) -> Option<usize>,
) -> Result<(Option<i64>, &'a str), String> {
    let mut rest = s;
    let mut line = match rest.chars().next() {
        Some('.') => {
            rest = &rest[1..];
            Some(cur as i64 + 1)
        }
        Some('$') => {
            rest = &rest[1..];
            Some(n as i64)
        }
        Some(c) if c.is_ascii_digit() => {
            let len = rest.chars().take_while(char::is_ascii_digit).count();
            let num = rest[..len].parse().map_err(|_| "E16: Invalid range")?;
            rest = &rest[len..];
            Some(num)
        }
        // `'x`: the line of mark x (`'<` / `'>` are the first and last line
        // of the last visual selection; #6585 S11 adds every other mark).
        Some('\'') => {
            let name = rest[1..].chars().next().ok_or("E20: Mark not set")?;
            let row = marks(name).ok_or("E20: Mark not set")?;
            rest = &rest[1 + name.len_utf8()..];
            Some(row.min(n.saturating_sub(1)) as i64 + 1)
        }
        _ => None,
    };
    while let Some(sign @ ('+' | '-')) = rest.chars().next() {
        rest = &rest[1..];
        let len = rest.chars().take_while(char::is_ascii_digit).count();
        let num: i64 = if len == 0 {
            1
        } else {
            rest[..len].parse().map_err(|_| "E16: Invalid range")?
        };
        rest = &rest[len..];
        let base = line.unwrap_or(cur as i64 + 1);
        line = Some(if sign == '+' { base + num } else { base - num });
    }
    Ok((line, rest))
}

/// `[range]`: `%`, one address, or two joined by `,` or `;` (0-based rows).
fn parse_range<'a>(
    s: &'a str,
    cur: usize,
    n: usize,
    marks: &dyn Fn(char) -> Option<usize>,
) -> Result<(Option<(usize, usize)>, &'a str), String> {
    if let Some(rest) = s.strip_prefix('%') {
        return Ok((Some((0, n - 1)), rest));
    }
    let (first, mut rest) = parse_address(s, cur, n, marks)?;
    let mut second = first;
    if let Some(after) = rest.strip_prefix([',', ';']) {
        let (addr, r) = parse_address(after, cur, n, marks)?;
        second = Some(addr.unwrap_or(cur as i64 + 1));
        rest = r;
    }
    let (Some(a), Some(b)) = (first.or(second), second) else {
        return Ok((None, rest));
    };
    let check = |l: i64| -> Result<usize, String> {
        if l < 0 || l > n as i64 {
            Err("E16: Invalid range".to_string())
        } else {
            Ok((l.max(1) - 1) as usize)
        }
    };
    let (a, b) = (check(a)?, check(b)?);
    Ok((Some((a.min(b), a.max(b))), rest))
}

/// A parsed substitute.
struct Sub {
    pat: String,
    rep: String,
    flags: String,
    count: Option<usize>,
}

impl Sub {
    /// `s/pat/rep/flags count` after the first delimiter `d`.
    fn parse(args: &str, d: char) -> Result<Self, String> {
        let (pat, rest) = split_pattern(args, d);
        let (rep, tail) = match rest {
            Some(rest) => split_replacement(rest, d),
            None => (String::new(), ""),
        };
        let prev = with_globals(|g| g.replacement.clone()).unwrap_or_default();
        let rep = expand_tilde(&rep, &prev);
        let pat = if pat.is_empty() {
            with_globals(|g| g.last.clone()).ok_or("E35: No previous regular expression")?
        } else {
            with_globals(|g| add_history(&mut g.search_history, pat));
            pat.to_string()
        };
        with_globals(|g| {
            g.last = Some(pat.clone());
            g.subst = Some(pat.clone());
            g.replacement = Some(rep.clone());
            g.no_hl = false;
        });
        let (mut flags, count) = parse_flags(tail)?;
        if tail.trim_start().starts_with('&') {
            flags = format!("{}{flags}", with_globals(|g| g.sub_flags.clone()));
        }
        Ok(Self {
            pat,
            rep,
            flags,
            count,
        })
    }

    /// `:s [flags]`, `:&`, `:&&`, `:~`: the last substitute again; `keep`
    /// reuses its flags, `last_search` (`:~`, the `r` flag) the last used
    /// pattern instead of the last substitute one.
    fn repeat(args: &str, keep: bool, last_search: bool) -> Result<Self, String> {
        let (mut flags, count) = parse_flags(args.trim_start())?;
        let (subst, last, rep, old) = with_globals(|g| {
            (
                g.subst.clone(),
                g.last.clone(),
                g.replacement.clone(),
                g.sub_flags.clone(),
            )
        });
        let pat = if last_search || flags.contains('r') {
            last.ok_or("E35: No previous regular expression")?
        } else {
            subst.ok_or("E33: No previous substitute regular expression")?
        };
        if keep {
            flags = format!("{old}{flags}");
        }
        Ok(Self {
            pat,
            rep: rep.unwrap_or_default(),
            flags,
            count,
        })
    }
}

/// The replacement up to the closing delimiter (`\d` is a literal `d`), and
/// what follows it.
fn split_replacement(s: &str, d: char) -> (String, &str) {
    let mut rep = String::new();
    let mut chars = s.char_indices();
    while let Some((i, ch)) = chars.next() {
        if ch == d {
            return (rep, &s[i + d.len_utf8()..]);
        }
        if ch == '\\' {
            match chars.next() {
                Some((_, c)) if c == d => rep.push(c),
                Some((_, c)) => {
                    rep.push('\\');
                    rep.push(c);
                }
                None => rep.push('\\'),
            }
        } else {
            rep.push(ch);
        }
    }
    (rep, "")
}

/// `~` in a replacement is the previous replacement (`regtilde`).
fn expand_tilde(rep: &str, prev: &str) -> String {
    let mut out = String::new();
    let mut chars = rep.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '~' => out.push_str(prev),
            '\\' => {
                out.push('\\');
                if let Some(c) = chars.next() {
                    out.push(c);
                }
            }
            c => out.push(c),
        }
    }
    out
}

/// `[&][flags] [count]` after a substitute.
fn parse_flags(s: &str) -> Result<(String, Option<usize>), String> {
    let s = s.trim_start();
    let flag_len = s
        .char_indices()
        .take_while(|&(i, c)| "cegiInp#lr".contains(c) || (c == '&' && i == 0))
        .count();
    let (flags, rest) = s.split_at(flag_len);
    if flags.contains('c') {
        return Err("E?: the c (confirm) flag is not supported in RSI editors".to_string());
    }
    let rest = rest.trim();
    let count = if rest.is_empty() {
        None
    } else {
        let n: usize = rest
            .parse()
            .map_err(|_| format!("E488: Trailing characters: {rest}"))?;
        if n == 0 {
            return Err("E939: Positive count required".to_string());
        }
        Some(n)
    };
    let flags = flags.trim_start_matches('&').to_string();
    Ok((flags, count))
}

/// Run `sub` over rows `line1..=line2` (`do_sub`).
fn substitute(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    sub: Sub,
    line1: usize,
    line2: usize,
    n: usize,
) -> Result<(), String> {
    let (line1, line2) = match sub.count {
        Some(count) => (line2, (line2 + count - 1).min(n - 1)),
        None => (line1, line2),
    };
    with_globals(|g| g.sub_flags = sub.flags.clone());
    let flag = |c| sub.flags.contains(c);
    let ignore_case = match (sub.flags.rfind('i'), sub.flags.rfind('I')) {
        (Some(i), Some(upper)) => i > upper,
        (Some(_), None) => true,
        _ => false,
    };
    let tilde = with_globals(|g| g.replacement.clone()).unwrap_or_default();
    let p = Pattern::compile(&sub.pat, ignore_case, &tilde)?;
    let lines: Vec<String> = textarea.lines().to_vec();
    let hay = Hay::new(&lines);
    // Each edit: the bytes it replaces and the text it puts there.
    let mut edits: Vec<(usize, usize, String, bool)> = Vec::new();
    let mut rows = 0;
    let mut consumed = 0;
    for row in line1..=line2 {
        if consumed > hay.line_end(row) {
            continue;
        }
        let mut prev_end = None;
        let mut subbed = false;
        for hit in row_hits(&p, &hay, row, Some(consumed)) {
            // An empty match where the previous one ended is skipped.
            if hit.bytes.0 == hit.bytes.1 && prev_end == Some(hit.bytes.0) {
                continue;
            }
            prev_end = Some(hit.bytes.1);
            let Some(caps) = p.regex.captures_at(&hay.text, hit.whole) else {
                continue;
            };
            let text = expand_replacement(&sub.rep, &caps, &p, &hay.text)?;
            edits.push((hit.bytes.0, hit.bytes.1, text, hit.end.row > hit.start.row));
            consumed = consumed.max(hit.bytes.1);
            subbed = true;
            if !flag('g') {
                break;
            }
        }
        rows += usize::from(subbed);
    }
    if edits.is_empty() {
        if flag('e') {
            return Ok(());
        }
        return Err(not_found(&sub.pat));
    }
    let plural =
        |k: usize, one: &str, many: &str| format!("{k} {}", if k == 1 { one } else { many });
    if flag('n') {
        state.message = Some(format!(
            "{} on {}",
            plural(edits.len(), "match", "matches"),
            plural(rows, "line", "lines")
        ));
        return Ok(());
    }
    let mut out = String::with_capacity(hay.text.len());
    let mut at = 0;
    let mut last_end = 0;
    let mut last_joined = false;
    for (start, end, text, joined) in &edits {
        out.push_str(&hay.text[at..*start]);
        out.push_str(text);
        at = *end;
        last_end = out.len();
        last_joined = *joined;
    }
    out.push_str(&hay.text[at..]);
    let new: Vec<String> = out.split('\n').map(str::to_string).collect();
    state.undo.note_change_start((line1, 0));
    replace_rows(textarea, 0, n - 1, &new);
    // The cursor goes to the line of the last substitute, on its first
    // non-blank; after a join, where the lines were joined.
    let row = out[..last_end].matches('\n').count();
    let col = if last_joined {
        out[..last_end]
            .rsplit('\n')
            .next()
            .unwrap_or("")
            .chars()
            .count()
    } else {
        first_non_blank(&new[row])
    };
    let len = new[row].chars().count();
    move_cursor_to(textarea, row, col.min(len.saturating_sub(1)));
    state.desired_col = None;
    if edits.len() > 2 {
        state.message = Some(format!(
            "{} on {}",
            plural(edits.len(), "substitution", "substitutions"),
            plural(rows, "line", "lines")
        ));
    }
    Ok(())
}

/// Case change state of `\u` `\l` (one character) and `\U` `\L` (until `\E`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Case {
    None,
    Upper,
    Lower,
}

/// The replacement text for one match (`:h sub-replace-special`).
fn expand_replacement(
    rep: &str,
    caps: &regex::Captures<'_>,
    p: &Pattern,
    text: &str,
) -> Result<String, String> {
    let (s, e, _) = p.span(caps);
    let haystack_match = |g: usize| -> String {
        if g == 0 {
            return text[s..e].to_string();
        }
        p.groups
            .get(g - 1)
            .and_then(|&idx| caps.get(idx))
            .map_or(String::new(), |m| m.as_str().to_string())
    };
    let mut out = String::new();
    let mut one = Case::None;
    let mut all = Case::None;
    let push = |out: &mut String, text: &str, one: &mut Case, all: Case| {
        for ch in text.chars() {
            let case = if *one != Case::None {
                std::mem::replace(one, Case::None)
            } else {
                all
            };
            match case {
                Case::Upper => out.extend(ch.to_uppercase()),
                Case::Lower => out.extend(ch.to_lowercase()),
                Case::None => out.push(ch),
            }
        }
    };
    let mut chars = rep.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '&' => push(&mut out, &haystack_match(0), &mut one, all),
            '\\' => match chars.next() {
                Some(d @ '0'..='9') => {
                    push(
                        &mut out,
                        &haystack_match(d as usize - '0' as usize),
                        &mut one,
                        all,
                    );
                }
                Some('u') => one = Case::Upper,
                Some('l') => one = Case::Lower,
                Some('U') => all = Case::Upper,
                Some('L') => all = Case::Lower,
                Some('e' | 'E') => {
                    all = Case::None;
                    one = Case::None;
                }
                Some('r') => out.push('\n'),
                Some('n') => out.push('\0'),
                Some('t') => out.push('\t'),
                Some('=') => {
                    return Err("E?: \\= expressions are not supported in RSI editors".to_string());
                }
                Some(c) => push(&mut out, &c.to_string(), &mut one, all),
                None => out.push('\\'),
            },
            '\r' => out.push('\n'),
            c => push(&mut out, &c.to_string(), &mut one, all),
        }
    }
    Ok(out)
}

/// `&` (neovim's default mapping `:&&`) and `g&` (`:%s//~/&`). False when
/// nothing was substituted.
pub(super) fn repeat_substitute(
    textarea: &mut TextArea<'static>,
    state: &mut VimState,
    all_lines: bool,
) -> bool {
    let before: Vec<String> = textarea.lines().to_vec();
    let cmd = if all_lines { "%s//~/&" } else { "&&" };
    if let Err(message) = execute_ex(textarea, state, cmd) {
        state.message = Some(message);
    }
    textarea.lines() != before.as_slice()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_flags_and_replacements_parse_as_neovim_reads_them() {
        assert_eq!(
            parse_range("%s", 2, 5, &|_| None).unwrap(),
            (Some((0, 4)), "s")
        );
        assert_eq!(
            parse_range(".,$s", 1, 5, &|_| None).unwrap(),
            (Some((1, 4)), "s")
        );
        assert_eq!(
            parse_range(".+1s", 1, 5, &|_| None).unwrap(),
            (Some((2, 2)), "s")
        );
        assert_eq!(
            parse_range("3,2s", 0, 5, &|_| None).unwrap(),
            (Some((1, 2)), "s")
        );
        assert_eq!(parse_range("s", 0, 5, &|_| None).unwrap(), (None, "s"));
        assert!(parse_range("9s", 0, 5, &|_| None).is_err());
        // `'<,'>` after a visual selection of rows 1..=3; no selection yet
        // is E20. Any other mark names its line too (#6585 S11).
        let visual = |m| match m {
            '<' => Some(1),
            '>' => Some(3),
            'a' => Some(2),
            _ => None,
        };
        assert_eq!(
            parse_range("'<,'>s", 0, 5, &visual).unwrap(),
            (Some((1, 3)), "s")
        );
        assert_eq!(
            parse_range("'a,$s", 0, 5, &visual).unwrap(),
            (Some((2, 4)), "s")
        );
        assert!(parse_range("'b,$s", 0, 5, &visual).is_err());
        assert!(parse_range("'<,'>s", 0, 5, &|_| None).is_err());
        assert_eq!(parse_flags("&g 3").unwrap(), ("g".to_string(), Some(3)));
        assert!(parse_flags("gc").is_err());
        assert!(parse_flags("g x").is_err());
        assert_eq!(
            split_replacement("a\\/b\\1/gi", '/'),
            ("a/b\\1".to_string(), "gi")
        );
        assert_eq!(expand_tilde("[~]\\~", "x"), "[x]\\~");
    }
}
