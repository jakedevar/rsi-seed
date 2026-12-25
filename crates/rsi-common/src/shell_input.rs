// #1266: shell input the command guards read: here-string and heredoc text, ANSI-C decoding, xargs options.

pub(crate) fn unquote_word(raw: &str) -> (String, bool) {
    let mut out = Vec::new();
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                for inner in chars.by_ref() {
                    if inner == '\'' {
                        break;
                    }
                    push_char(&mut out, inner);
                }
            }
            '$' if chars.peek() == Some(&'\'') => {
                chars.next();
                let mut body = String::new();
                while let Some(inner) = chars.next() {
                    if inner == '\'' {
                        break;
                    }
                    body.push(inner);
                    if inner == '\\' {
                        body.extend(chars.next());
                    }
                }
                out.extend(decode_ansi_c_bytes(&body));
            }
            '$' if chars.peek() == Some(&'"') => {}
            '"' => double_quoted(&mut chars, &mut out),
            '\\' => match chars.next() {
                Some('\n') | None => {}
                Some(escaped) => push_char(&mut out, escaped),
            },
            _ => push_char(&mut out, c),
        }
    }
    into_text(out)
}

fn double_quoted(chars: &mut std::iter::Peekable<std::str::Chars<'_>>, out: &mut Vec<u8>) {
    while let Some(inner) = chars.next() {
        match inner {
            '"' => return,
            '\\' => match chars.peek().copied() {
                Some('\n') => {
                    chars.next();
                }
                Some(escaped @ ('$' | '`' | '"' | '\\')) => {
                    chars.next();
                    push_char(out, escaped);
                }
                _ => push_char(out, '\\'),
            },
            _ => push_char(out, inner),
        }
    }
}

fn push_char(out: &mut Vec<u8>, c: char) {
    let mut buffer = [0u8; 4];
    out.extend_from_slice(c.encode_utf8(&mut buffer).as_bytes());
}

pub(crate) fn decode_ansi_c(body: &str) -> (String, bool) {
    into_text(decode_ansi_c_bytes(body))
}

// #1266: the bytes as text, and whether they were UTF-8: a raw byte such as `\xff` has no text, and a guard must not read a stand-in for it.
fn into_text(bytes: Vec<u8>) -> (String, bool) {
    match String::from_utf8(bytes) {
        Ok(text) => (text, true),
        Err(error) => (
            String::from_utf8_lossy(error.as_bytes()).into_owned(),
            false,
        ),
    }
}

fn decode_ansi_c_bytes(body: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let mut chars = body.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            push_char(&mut out, c);
            continue;
        }
        let Some(escape) = chars.next() else {
            out.push(b'\\');
            break;
        };
        match escape {
            'a' => out.push(7),
            'b' => out.push(8),
            'e' | 'E' => out.push(27),
            'f' => out.push(12),
            'n' => out.push(b'\n'),
            'r' => out.push(b'\r'),
            't' => out.push(b'\t'),
            'v' => out.push(11),
            '\\' | '\'' | '"' | '?' => push_char(&mut out, escape),
            '0'..='7' => {
                let mut value = escape.to_digit(8).unwrap_or(0);
                for _ in 0..2 {
                    let Some(digit) = chars.peek().and_then(|next| next.to_digit(8)) else {
                        break;
                    };
                    chars.next();
                    value = value * 8 + digit;
                }
                if value as u8 == 0 {
                    return out;
                }
                out.push(value as u8);
            }
            'x' => {
                let value = hex_digits(&mut chars, 2);
                match value {
                    Some(value) if value as u8 == 0 => return out,
                    Some(value) => out.push(value as u8),
                    None => out.extend_from_slice(b"\\x"),
                }
            }
            'u' | 'U' => {
                let width = if escape == 'u' { 4 } else { 8 };
                match hex_digits(&mut chars, width) {
                    None => {
                        out.push(b'\\');
                        push_char(&mut out, escape);
                    }
                    Some(0) => return out,
                    Some(value) => match char::from_u32(value) {
                        Some(decoded) => push_char(&mut out, decoded),
                        None => out.push(0xff),
                    },
                }
            }
            'c' => match chars.next() {
                Some(control) if !control.is_ascii() => out.push(0xff),
                Some(control) if (control as u8) & 0x1f == 0 => return out,
                Some(control) => out.push((control as u8) & 0x1f),
                None => out.extend_from_slice(b"\\c"),
            },
            other => {
                out.push(b'\\');
                push_char(&mut out, other);
            }
        }
    }
    out
}

fn hex_digits(chars: &mut std::iter::Peekable<std::str::Chars<'_>>, most: usize) -> Option<u32> {
    let mut value = 0u32;
    let mut read = 0;
    while read < most {
        let Some(digit) = chars.peek().and_then(|next| next.to_digit(16)) else {
            break;
        };
        chars.next();
        value = value * 16 + digit;
        read += 1;
    }
    (read > 0).then_some(value)
}

pub(crate) fn unescape_heredoc_body(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    let mut chars = body.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.peek().copied() {
            Some('\n') => {
                chars.next();
            }
            Some(escaped @ ('\\' | '$' | '`')) => {
                chars.next();
                out.push(escaped);
            }
            _ => out.push('\\'),
        }
    }
    out
}

pub(crate) fn is_stdin_path(path: &str) -> bool {
    matches!(path, "-" | "/dev/stdin" | "/dev/fd/0" | "/proc/self/fd/0")
}

pub(crate) fn is_descriptor_prefix(word: &str, unquoted: bool) -> bool {
    if !unquoted {
        return false;
    }
    is_numbered_descriptor(word) || is_named_descriptor(word, false)
}

// #9270: `{name[sub]}` accepts quoted or substituted subscripts when `{name[` and `]}` stay unquoted.
pub(crate) fn is_descriptor_prefix_parts(
    word: &str,
    unquoted_prefix: usize,
    ended_unquoted: bool,
    dynamic: bool,
) -> bool {
    if unquoted_prefix == word.len() && !dynamic {
        return is_descriptor_prefix(word, true);
    }
    if !ended_unquoted {
        return false;
    }
    let Some(spec) = word
        .strip_prefix('{')
        .and_then(|rest| rest.strip_suffix('}'))
    else {
        return false;
    };
    let name_end = spec
        .find(|c: char| c != '_' && !c.is_ascii_alphanumeric())
        .unwrap_or(spec.len());
    let name = &spec[..name_end];
    if name.is_empty() || name.starts_with(|c: char| c.is_ascii_digit()) {
        return false;
    }
    let rest = &spec[name_end..];
    unquoted_prefix >= 1 + name_end + 1
        && rest
            .strip_prefix('[')
            .and_then(|sub| sub.strip_suffix(']'))
            .is_some_and(|sub| !sub.is_empty() || dynamic)
}

fn is_numbered_descriptor(word: &str) -> bool {
    !word.is_empty() && word.bytes().all(|b| b.is_ascii_digit())
}

// #9270: Bash `{varname}` and `{name[subscript]}` automatic fd prefixes.
fn is_named_descriptor(word: &str, dynamic: bool) -> bool {
    let Some(spec) = word
        .strip_prefix('{')
        .and_then(|rest| rest.strip_suffix('}'))
    else {
        return false;
    };
    let name_end = spec
        .find(|c: char| c != '_' && !c.is_ascii_alphanumeric())
        .unwrap_or(spec.len());
    let name = &spec[..name_end];
    if name.is_empty() || name.starts_with(|c: char| c.is_ascii_digit()) {
        return false;
    }
    let rest = &spec[name_end..];
    if rest.is_empty() {
        return true;
    }
    rest.strip_prefix('[')
        .and_then(|sub| sub.strip_suffix(']'))
        .is_some_and(|sub| !sub.is_empty() || dynamic)
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct XargsOptions {
    pub arg_files: Vec<String>,
    pub replace: Option<String>,
    pub null: bool,
}

pub(crate) fn xargs_options(words: &[String]) -> XargsOptions {
    let mut options = XargsOptions::default();
    let mut index = 0;
    while let Some(word) = words.get(index) {
        let width = xargs_option_width(word);
        if width == 0 {
            break;
        }
        let value = words.get(index + 1).filter(|_| width == 2);
        record_xargs_option(&mut options, word, value);
        index += width;
    }
    options
}

fn record_xargs_option(options: &mut XargsOptions, word: &str, value: Option<&String>) {
    if let Some(long) = word.strip_prefix("--") {
        let (name, attached) = match long.split_once('=') {
            Some((name, attached)) => (name, Some(attached.to_string())),
            None => (long, None),
        };
        match name {
            abbreviated if is_arg_file_option(abbreviated) => options
                .arg_files
                .extend(attached.or_else(|| value.cloned())),
            "replace" => options.replace = Some(attached.unwrap_or_else(|| "{}".to_string())),
            abbreviated if abbreviated.len() >= 2 && "null".starts_with(abbreviated) => {
                options.null = true;
            }
            _ => {}
        }
        return;
    }
    let Some(cluster) = word.strip_prefix('-') else {
        return;
    };
    for (at, flag) in cluster.char_indices() {
        let rest = &cluster[at + flag.len_utf8()..];
        match flag {
            'a' => {
                options
                    .arg_files
                    .extend(non_empty(rest).or_else(|| value.cloned()));
                return;
            }
            'I' => {
                options.replace = non_empty(rest).or_else(|| value.cloned());
                return;
            }
            'i' => {
                options.replace = Some(non_empty(rest).unwrap_or_else(|| "{}".to_string()));
                return;
            }
            '0' => options.null = true,
            flag if XARGS_VALUE_FLAGS.contains(flag) => return,
            _ => {}
        }
    }
}

fn non_empty(text: &str) -> Option<String> {
    (!text.is_empty()).then(|| text.to_string())
}

const XARGS_VALUE_FLAGS: &str = "aIdELnPsJRS";

const XARGS_VALUE_LONG_OPTIONS: &[&str] = &[
    "--arg-file",
    "--delimiter",
    "--max-args",
    "--max-chars",
    "--max-procs",
    "--process-slot-var",
];

// #1270: GNU getopt reads any prefix of a long option no other option begins with as that option: `--a` and `--arg` are `--arg-file`.
fn is_arg_file_option(name: &str) -> bool {
    !name.is_empty() && "arg-file".starts_with(name)
}

pub(crate) fn xargs_option_width(word: &str) -> usize {
    if word == "--" {
        return 1;
    }
    if XARGS_VALUE_LONG_OPTIONS.contains(&word) {
        return 2;
    }
    if word.strip_prefix("--").is_some_and(is_arg_file_option) {
        return 2;
    }
    if word.starts_with("--") {
        return 1;
    }
    let Some(cluster) = word.strip_prefix('-').filter(|cluster| !cluster.is_empty()) else {
        return 0;
    };
    for (at, flag) in cluster.char_indices() {
        if !XARGS_VALUE_FLAGS.contains(flag) {
            continue;
        }
        let glued = at + flag.len_utf8() < cluster.len();
        return if glued { 1 } else { 2 };
    }
    1
}

// #1270: the `-c` script of a shell that `xargs -I` runs, once per input record with the replace string replaced (`xargs -a list -I{} bash -c {}` runs each line of `list` as a script; under `-0` each NUL-ended record). Built one at a time and each charged to the work budget, so a long list never builds them all.
pub(crate) fn xargs_scripts<'a>(
    words: &[String],
    script: &'a str,
    input: Option<&'a str>,
) -> impl Iterator<Item = Result<String, crate::arg_file::OverBudget>> + 'a {
    let (program_at, xargs_at) = crate::kill_guard::scan_command(words);
    let options = match (program_at, xargs_at.last(), input) {
        (Some(program_at), Some(&xargs_at), Some(_)) => {
            Some(xargs_options(&words[xargs_at + 1..program_at]))
        }
        _ => None,
    };
    let replace = options
        .as_ref()
        .and_then(|options| options.replace.clone())
        .filter(|replace| !replace.is_empty() && script.contains(replace.as_str()));
    let null = options.is_some_and(|options| options.null);
    let delimiter = if null { '\0' } else { '\n' };
    let input = input.filter(|_| replace.is_some()).unwrap_or("");
    replace.into_iter().flat_map(move |replace| {
        let hits = script.matches(replace.as_str()).count();
        input
            .split(delimiter)
            .map(move |record| if null { record } else { record.trim() })
            .filter(|record| !record.is_empty())
            .map(move |record| {
                // #9277: the replace string is copied once per occurrence, so the work is the script plus a record for each.
                let cost = script
                    .len()
                    .saturating_add(hits.saturating_mul(record.len()));
                if !crate::arg_file::spend(cost) {
                    return Err(crate::arg_file::OverBudget);
                }
                if null {
                    return Ok(script.replace(&replace, record));
                }
                Ok(script.replace(&replace, &unquote_word(record).0))
            })
    })
}

pub(crate) fn xargs_items(text: &str) -> Vec<String> {
    text.split(|c: char| c.is_whitespace() || c == '\0')
        .filter(|item| !item.is_empty())
        .map(|item| unquote_word(item).0)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(text: &str) -> Vec<String> {
        text.split_whitespace().map(str::to_string).collect()
    }

    #[test]
    fn unquote_word_decodes_every_quoting_form() {
        for (raw, expected) in [
            (r"$'\x2edot'", ".dot"),
            (r"$'\056dot'", ".dot"),
            (concat!("$'\\", "u002edot'"), ".dot"),
            (concat!("$'\\", "U0000002edot'"), ".dot"),
            (r"$'a\nb'", "a\nb"),
            (r"$'it\'s'", "it's"),
            (r"$'\q'", r"\q"),
            ("'a b'", "a b"),
            (r#""a\$b""#, "a$b"),
            (r#""a\qb""#, r"a\qb"),
            (r"\.dot", ".dot"),
            (r"$'.d'ot", ".dot"),
            ("plain", "plain"),
        ] {
            assert_eq!(unquote_word(raw).0, expected, "{raw}");
        }
    }

    #[test]
    fn heredoc_bodies_lose_their_expansion_escapes() {
        assert_eq!(unescape_heredoc_body("a\\\nb\n"), "ab\n");
        assert_eq!(unescape_heredoc_body("\\$(x) \\\\ \\q"), "$(x) \\ \\q");
    }

    #[test]
    fn xargs_options_find_the_arg_files_and_the_replace_string() {
        let options = xargs_options(&words("-0 -a list -I {} -n 1"));
        assert_eq!(options.arg_files, ["list"]);
        assert_eq!(options.replace.as_deref(), Some("{}"));
        let options = xargs_options(&words("--arg-file=a -0 -afile2 --replace=@@"));
        assert_eq!(options.arg_files, ["a", "file2"]);
        assert_eq!(options.replace.as_deref(), Some("@@"));
        assert!(options.null);
        assert!(!xargs_options(&words("-a list -I {}")).null);
        for null in ["-0", "-0a f", "-t0", "--null", "--nu"] {
            assert!(xargs_options(&words(null)).null, "{null}");
        }
    }

    #[test]
    fn xargs_scripts_follow_the_record_delimiter() {
        let command = words("xargs -I{} bash -c {}");
        let scripts: Vec<String> = xargs_scripts(&command, "{}", Some("a b\nc\n"))
            .map(Result::unwrap)
            .collect();
        assert_eq!(scripts, ["a b", "c"]);
        let command = words("xargs -0 -I{} bash -c {}");
        let scripts: Vec<String> = xargs_scripts(&command, "{}", Some("a\nb\0c\0"))
            .map(Result::unwrap)
            .collect();
        assert_eq!(scripts, ["a\nb", "c"]);
        assert_eq!(xargs_scripts(&command, "x", Some("a\0")).count(), 0);
    }

    #[test]
    fn xargs_option_width_reads_value_options() {
        for (word, width) in [
            ("-a", 2),
            ("-afile", 1),
            ("-0", 1),
            ("-0a", 2),
            ("-I", 2),
            ("-I{}", 1),
            ("-i", 1),
            ("-n", 2),
            ("-n1", 1),
            ("--arg-file", 2),
            ("--arg-file=f", 1),
            ("--arg", 2),
            ("--a", 2),
            ("--arg=f", 1),
            ("--no-run-if-empty", 1),
            ("--", 1),
            ("kill", 0),
            ("-", 0),
        ] {
            assert_eq!(xargs_option_width(word), width, "{word}");
        }
    }

    #[test]
    fn descriptor_prefix_accepts_numbers_names_and_array_elements() {
        for word in [
            "0",
            "2",
            "10",
            "{fd}",
            "{_a1}",
            "{fd[0]}",
            "{fd[k]}",
            "{fd[a[0]]}",
        ] {
            assert!(is_descriptor_prefix(word, true), "{word}");
            assert!(!is_descriptor_prefix(word, false), "{word}");
        }
        for word in ["", "a", "1a", "{0fd}", "{fd[]}", "{fd[0]x}", "{a-b}", "fd"] {
            assert!(!is_descriptor_prefix(word, true), "{word}");
        }
        assert!(is_descriptor_prefix_parts("{fd[k]}", 4, true, false));
        assert!(is_descriptor_prefix_parts("{fd[]}", 4, true, true));
        assert!(!is_descriptor_prefix_parts("{fd}", 2, true, false));
        assert!(!is_descriptor_prefix_parts("{fd[k]}", 4, false, false));
        assert!(!is_descriptor_prefix_parts("2", 0, false, false));
    }
}
