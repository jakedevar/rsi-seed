//! #884 (hub #6172 part 2): redact AWS-shaped credential values before a
//! conversation event is persisted.
//!
//! The store's event writer (`rsid-store` `insert_event_in_transaction`, the
//! single writer of new `conversation_events` rows for every provider) passes
//! the event content through [`redact_aws_credentials`] and every string of
//! `tool_input` and `metadata` through [`redact_aws_credentials_in_json`]
//! (leaves, before serialization, so a JSON escape such as `\n` never hides a
//! key id). The pattern set is deliberately narrow so that ordinary tool
//! output (git SHAs, sha256 digests, base64 blobs, prose, source code) is
//! stored byte-identical:
//!
//! - an access key id `(?:AKIA|ASIA)[A-Z0-9]{16}` with no ASCII letter or digit
//!   on either side (a JSON escape such as `\n` or `'` before it counts as
//!   a boundary);
//! - a secret access key ONLY right after a secret-access-key label
//!   (`aws_secret_access_key`, `SecretAccessKey`, `secret-access-key`, an
//!   optional `aws` prefix, any case, see below) with `=`, `:` or `=>`, optionally
//!   quoted (JSON escaped quotes included), as in env, ini, JSON, YAML and
//!   `export` lines; the snake and kebab forms also take a bare blank, as in
//!   `aws configure set aws_secret_access_key VALUE`;
//! - a session token ONLY right after a session-token label
//!   (`aws_session_token`, `SessionToken`, `session-token`, ...), with the same
//!   separators.
//!
//! A labelled value of letters only that is not 40 characters long is a code
//! identifier (`sessionToken: SessionTokenProvider`) and is kept; a label it
//! runs into is still checked (#892). Any other labelled value, a
//! 40-character hex or letter string included, is redacted.
//!
//! #886: labels fold like the `(?i)` regexes (ASCII case plus U+017F for `s`
//! and U+212A for `k`), in the pre-check too. Redacted JSON object keys stay
//! distinct (`#N` suffix), so no value is lost. [`is_redaction_safe_cut`]
//! names the positions no match spans: a caller that keeps only part of a
//! long text (the store's tool-result cap) cuts there and redacts each kept
//! part alone, with the same result as redacting the whole first. It covers
//! these patterns only: the store redacts live session bearers (#1242) and
//! npm/Yarn registry auth values (#7345,
//! `credential_file_guard::redact_registry_credentials`) over the whole body
//! before any cut instead.
//!
//! Do not replace this with `daemon_handoff::redact_secrets`: its opaque-key
//! heuristic rewrites hashes and base64. Each marker starts with `[`, which no
//! pattern accepts, so redacting twice gives the same text as redacting once.

use regex::Regex;
use serde_json::Value;
use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::LazyLock;

/// Replaces an access key id.
pub const AWS_ACCESS_KEY_ID_MARKER: &str = "[REDACTED:aws-access-key-id]";
/// Replaces a labelled secret access key value.
pub const AWS_SECRET_ACCESS_KEY_MARKER: &str = "[REDACTED:aws-secret-access-key]";
/// Replaces a labelled session token value.
pub const AWS_SESSION_TOKEN_MARKER: &str = "[REDACTED:aws-session-token]";

/// The length of an AWS secret access key.
const SECRET_ACCESS_KEY_LEN: usize = 40;

/// U+017F LATIN SMALL LETTER LONG S: `(?i)` folds it onto `s`.
const LONG_S: char = '\u{17F}';
/// U+212A KELVIN SIGN: `(?i)` folds it onto `k`.
const KELVIN_K: char = '\u{212A}';

/// Unanchored: [`access_key_id_stands_alone`] checks both sides, because the
/// regex crate has no look-around and `\b` would miss `\nAKIA...`.
static ACCESS_KEY_ID_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:AKIA|ASIA)[A-Z0-9]{16}").expect("access key id regex compiles")
});

/// A label, its separator, then the value (`value`). Keep the label shapes in
/// step with [`label_starts_at`], the pre-check. A JSON-escaped `\/` stays
/// inside the value.
static LABELLED_VALUE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r#"(?i)(?:"#,
        // Any label form with `=`, `:` or `=>`.
        r#"(?:(?:aws[_-]?)?secret[_-]?access[_-]?key|(?:aws[_-]?)?session[_-]?token)"#,
        r#"["'\\]*[ \t]*[:=]>?[ \t]*["'\\]*"#,
        // Snake and kebab forms with a bare blank (`aws configure set NAME VALUE`).
        r#"|(?:(?:aws[_-])?secret[_-]access[_-]key|(?:aws[_-])?session[_-]token)[ \t]+["']?"#,
        r#")(?P<value>(?:[a-z0-9+=/]|\\/){16,})"#,
    ))
    .expect("labelled credential regex compiles")
});

/// A JSON object key that is a label on its own (`{"SecretAccessKey": "..."}`
/// as a parsed value, where the label and the value are separate leaves).
static LABEL_KEY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:aws[_-]?)?(?:secret[_-]?access[_-]?key|session[_-]?token)$")
        .expect("label key regex compiles")
});

/// A whole string that is a credential value: the value alphabet, at least 16
/// characters, and not a code identifier.
static WHOLE_VALUE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[A-Za-z0-9+=/]{16,}$").expect("credential value regex compiles")
});

/// `text` with every AWS-shaped access key id, labelled secret access key and
/// labelled session token replaced by its marker. Text that holds none is
/// returned borrowed, byte-identical.
pub fn redact_aws_credentials(text: &str) -> Cow<'_, str> {
    // #1242: this is the one primitive every stored column goes through, so
    // the daemon's live session bearers are redacted here too, by exact value
    // (`session_token_redaction`). Its marker starts with `[`, like the AWS
    // markers, so redacting twice still gives the same text.
    match crate::session_token_redaction::redact_session_tokens(text) {
        Cow::Borrowed(_) => redact_aws_shapes(text),
        Cow::Owned(scrubbed) => Cow::Owned(redact_aws_shapes(&scrubbed).into_owned()),
    }
}

fn redact_aws_shapes(text: &str) -> Cow<'_, str> {
    if !may_hold_credentials(text) {
        return Cow::Borrowed(text);
    }
    let labelled = redact_labelled_values(text);
    match redact_access_key_ids(&labelled) {
        Cow::Owned(redacted) => Cow::Owned(redacted),
        Cow::Borrowed(_) => labelled,
    }
}

/// `value` with [`redact_aws_credentials`] applied to every string and object
/// key in it; `None` when nothing changed, so the caller keeps its own value.
pub fn redact_aws_credentials_in_json(value: &Value) -> Option<Value> {
    match value {
        Value::String(text) => match redact_aws_credentials(text) {
            Cow::Owned(redacted) => Some(Value::String(redacted)),
            Cow::Borrowed(_) => None,
        },
        Value::Array(items) => redact_json_array(items),
        Value::Object(map) => redact_json_object(map),
        _ => None,
    }
}

fn redact_json_array(items: &[Value]) -> Option<Value> {
    let redacted: Vec<Option<Value>> = items.iter().map(redact_aws_credentials_in_json).collect();
    if redacted.iter().all(Option::is_none) {
        return None;
    }
    let items = items
        .iter()
        .zip(redacted)
        .map(|(item, redacted)| redacted.unwrap_or_else(|| item.clone()))
        .collect();
    Some(Value::Array(items))
}

fn redact_json_object(map: &serde_json::Map<String, Value>) -> Option<Value> {
    let redacted: Vec<(Cow<'_, str>, Option<Value>)> = map
        .iter()
        .map(|(key, item)| {
            (
                redact_aws_credentials(key),
                labelled_json_value(key, item).or_else(|| redact_aws_credentials_in_json(item)),
            )
        })
        .collect();
    let unchanged = redacted
        .iter()
        .all(|(key, item)| matches!(key, Cow::Borrowed(_)) && item.is_none());
    if unchanged {
        return None;
    }
    // #886: two keys can redact to the same text (two key ids are both the
    // marker). Unredacted keys keep their names; a redacted key that would
    // land on a taken name gets the first free `#N` suffix, so every value
    // survives under its own key.
    let mut taken: HashSet<String> = redacted
        .iter()
        .filter_map(|(key, _)| match key {
            Cow::Borrowed(key) => Some((*key).to_string()),
            Cow::Owned(_) => None,
        })
        .collect();
    let mut out = serde_json::Map::new();
    for (item, (key, redacted)) in map.values().zip(redacted) {
        let key = match key {
            Cow::Borrowed(key) => key.to_string(),
            Cow::Owned(key) => claim_unique_key(key, &mut taken),
        };
        out.insert(key, redacted.unwrap_or_else(|| item.clone()));
    }
    Some(Value::Object(out))
}

/// `key`, or `key#N` with the smallest `N >= 2` no other key holds. The
/// suffix starts with `#`, which no pattern accepts, so it stays idempotent.
fn claim_unique_key(key: String, taken: &mut HashSet<String>) -> String {
    if taken.insert(key.clone()) {
        return key;
    }
    // A map of k keys holds at most k names, so this ends by ordinal k + 1.
    let mut ordinal = 2_u64;
    loop {
        let candidate = format!("{key}#{ordinal}");
        if taken.insert(candidate.clone()) {
            return candidate;
        }
        ordinal += 1;
    }
}

/// The marker for a string value whose object key is a label and which is a
/// whole credential value; `None` otherwise.
fn labelled_json_value(key: &str, item: &Value) -> Option<Value> {
    let Value::String(text) = item else {
        return None;
    };
    if !LABEL_KEY_RE.is_match(key) || !WHOLE_VALUE_RE.is_match(text) {
        return None;
    }
    if looks_like_identifier(text) {
        return None;
    }
    Some(Value::String(marker_for_label(key).to_string()))
}

/// The cheap pre-check every persisted text pays: a key id prefix or a label
/// (case-insensitive the way the `(?i)` regexes are: ASCII plus the two
/// Unicode folds onto label letters, #886), in one pass, before any regex.
fn may_hold_credentials(text: &str) -> bool {
    if text.contains("AKIA") || text.contains("ASIA") {
        return true;
    }
    let bytes = text.as_bytes();
    let long_s_lead = LONG_S.encode_utf8(&mut [0; 4]).as_bytes()[0];
    bytes
        .iter()
        .enumerate()
        .filter(|(_, byte)| byte.eq_ignore_ascii_case(&b's') || **byte == long_s_lead)
        .any(|(start, _)| label_starts_at(&bytes[start..]))
}

/// `secret[_-]?access[_-]?key` or `session[_-]?token` starts `rest` (the
/// optional `aws` prefix precedes the `s`, so it needs no check here).
fn label_starts_at(rest: &[u8]) -> bool {
    let words: &[&[u8]] = match strip_word(rest, b"secret") {
        Some(_) => &[b"secret", b"access", b"key"],
        None => &[b"session", b"token"],
    };
    let mut rest = rest;
    for (index, word) in words.iter().enumerate() {
        if index > 0 {
            rest = rest
                .strip_prefix(b"_")
                .or_else(|| rest.strip_prefix(b"-"))
                .unwrap_or(rest);
        }
        let Some(after) = strip_word(rest, word) else {
            return false;
        };
        rest = after;
    }
    true
}

/// `rest` after `word` (lowercase ASCII), folded like the `(?i)` regexes.
fn strip_word<'a>(rest: &'a [u8], word: &[u8]) -> Option<&'a [u8]> {
    word.iter()
        .try_fold(rest, |rest, letter| strip_folded_letter(rest, *letter))
}

/// `rest` after one `letter` (lowercase ASCII): either ASCII case, or the
/// Unicode character the regex crate's simple case folding maps onto it.
fn strip_folded_letter(rest: &[u8], letter: u8) -> Option<&[u8]> {
    let (first, after) = rest.split_first()?;
    if first.eq_ignore_ascii_case(&letter) {
        return Some(after);
    }
    let folded = match letter {
        b's' => LONG_S,
        b'k' => KELVIN_K,
        _ => return None,
    };
    rest.strip_prefix(folded.encode_utf8(&mut [0; 4]).as_bytes())
}

fn redact_labelled_values(text: &str) -> Cow<'_, str> {
    let mut out = String::new();
    let mut copied = 0;
    let mut from = 0;
    while let Some(caps) = LABELLED_VALUE_RE.captures_at(text, from) {
        let (Some(whole), Some(value)) = (caps.get(0), caps.name("value")) else {
            break;
        };
        // #892: an identifier is kept, and the search goes on from its
        // value's start, not its end: a label the value runs into
        // (`sessiontoken:abcsessiontoken:VALUE`) is still checked. The
        // value starts after a non-empty label, so the search moves on.
        if looks_like_identifier(value.as_str()) {
            from = value.start();
            continue;
        }
        out.push_str(&text[copied..value.start()]);
        out.push_str(marker_for_label(&text[whole.start()..value.start()]));
        copied = value.end();
        from = value.end();
    }
    if copied == 0 {
        return Cow::Borrowed(text);
    }
    out.push_str(&text[copied..]);
    Cow::Owned(out)
}

fn redact_access_key_ids(text: &str) -> Cow<'_, str> {
    let mut out = String::new();
    let mut copied = 0;
    for found in ACCESS_KEY_ID_RE.find_iter(text) {
        if !access_key_id_stands_alone(text.as_bytes(), found.start(), found.end()) {
            continue;
        }
        out.push_str(&text[copied..found.start()]);
        out.push_str(AWS_ACCESS_KEY_ID_MARKER);
        copied = found.end();
    }
    if copied == 0 {
        return Cow::Borrowed(text);
    }
    out.push_str(&text[copied..]);
    Cow::Owned(out)
}

/// No ASCII letter or digit touches the match, except the letter of a JSON
/// escape (`\n`, `\t`, `\r`, `\b`, `\f`) or the hex of a `\uXXXX` escape before
/// it. A match inside a longer `[A-Z0-9]` run fails here; no shorter key can
/// start inside it, because every byte in it is alphanumeric.
fn access_key_id_stands_alone(bytes: &[u8], start: usize, end: usize) -> bool {
    let right_free = bytes
        .get(end)
        .is_none_or(|byte| !byte.is_ascii_alphanumeric());
    if !right_free {
        return false;
    }
    let Some(before) = start.checked_sub(1).map(|index| bytes[index]) else {
        return true;
    };
    if !before.is_ascii_alphanumeric() {
        return true;
    }
    follows_json_escape(&bytes[..start])
}

fn follows_json_escape(prefix: &[u8]) -> bool {
    if let [.., b'\\', b'n' | b't' | b'r' | b'b' | b'f'] = prefix {
        return true;
    }
    let Some(escape) = prefix.len().checked_sub(6).map(|at| &prefix[at..]) else {
        return false;
    };
    escape[0] == b'\\'
        && escape[1] == b'u'
        && escape[2..].iter().all(|byte| byte.is_ascii_hexdigit())
}

/// A letters-only value that is not secret-key length is a code identifier
/// (`sessionToken: SessionTokenProvider`), not a credential: real secret keys
/// are 40 characters and session tokens carry digits and `/+=`.
fn looks_like_identifier(value: &str) -> bool {
    value.len() != SECRET_ACCESS_KEY_LEN && value.bytes().all(|byte| byte.is_ascii_alphabetic())
}

/// Whether `c` can sit inside a match of any pattern here: a label (letters,
/// `_`, `-`), its separator (`"`, `'`, `\`, blank, tab, `:`, `=`, `>`), a
/// value (letters, digits, `+`, `=`, `/`, `\`) or a key id. The `(?i)`
/// classes also fold U+017F to `s` and U+212A to `k`. Keep this in step with
/// the regexes above; `every_character_a_match_can_hold_blocks_a_cut` pins
/// it to the regex crate's folding.
fn can_sit_inside_a_match(c: char) -> bool {
    c.is_ascii_alphanumeric()
        || matches!(
            c,
            '_' | '-'
                | '"'
                | '\''
                | '\\'
                | ' '
                | '\t'
                | ':'
                | '='
                | '>'
                | '+'
                | '/'
                | LONG_S
                | KELVIN_K
        )
}

/// #886: whether cutting `text` at byte `index` can split no credential, so
/// that redacting the two sides separately gives exactly the redaction of
/// the whole. True at either end, and at a character boundary where the
/// character before or the one after cannot sit inside a match (every
/// pattern matches only such characters, and the key-id boundary checks look
/// only at such characters).
#[must_use]
pub fn is_redaction_safe_cut(text: &str, index: usize) -> bool {
    if index == 0 || index == text.len() {
        return true;
    }
    if index > text.len() || !text.is_char_boundary(index) {
        return false;
    }
    let before = text[..index].chars().next_back();
    let after = text[index..].chars().next();
    !(before.is_some_and(can_sit_inside_a_match) && after.is_some_and(can_sit_inside_a_match))
}

/// The largest safe cut (see [`is_redaction_safe_cut`]) at or before `index`;
/// it reads at most the bytes from there back to `index` (0 is always safe).
#[must_use]
pub fn redaction_safe_cut_at_or_before(text: &str, index: usize) -> usize {
    let mut at = index.min(text.len());
    while !is_redaction_safe_cut(text, at) {
        at -= 1;
    }
    at
}

/// The smallest safe cut at or after `index`; it reads at most the bytes
/// from `index` to the end (the end is always safe).
#[must_use]
pub fn redaction_safe_cut_at_or_after(text: &str, index: usize) -> usize {
    let mut at = index.min(text.len());
    while !is_redaction_safe_cut(text, at) {
        at += 1;
    }
    at
}

/// The largest safe cut at or before `index` that lies at most `max_walk`
/// bytes before it, or `None` when every position in that window is unsafe
/// (one unbroken run of characters a match can hold, such as a single-line
/// base64 blob). It reads at most `max_walk` bytes plus one character on
/// either side, so a caller's cost stays bounded whatever the text holds.
#[must_use]
pub fn redaction_safe_cut_at_or_before_within(
    text: &str,
    index: usize,
    max_walk: usize,
) -> Option<usize> {
    let index = index.min(text.len());
    (index.saturating_sub(max_walk)..=index)
        .rev()
        .find(|&at| is_redaction_safe_cut(text, at))
}

/// The smallest safe cut at or after `index` that lies at most `max_walk`
/// bytes after it, or `None`; the mirror of
/// [`redaction_safe_cut_at_or_before_within`].
#[must_use]
pub fn redaction_safe_cut_at_or_after_within(
    text: &str,
    index: usize,
    max_walk: usize,
) -> Option<usize> {
    let index = index.min(text.len());
    (index..=index.saturating_add(max_walk).min(text.len()))
        .find(|&at| is_redaction_safe_cut(text, at))
}

/// The length of an access key id: the 4-byte prefix and 16 body characters.
const ACCESS_KEY_ID_LEN: usize = 20;
/// `AKIA` or `ASIA`: public constants, not key-specific bytes.
const ACCESS_KEY_ID_PREFIX_LEN: usize = 4;

fn access_key_id_prefix_at(bytes: &[u8], at: usize) -> bool {
    matches!(
        bytes.get(at..at + ACCESS_KEY_ID_PREFIX_LEN),
        Some(b"AKIA" | b"ASIA")
    )
}

fn is_access_key_id_body_byte(byte: &u8) -> bool {
    byte.is_ascii_uppercase() || byte.is_ascii_digit()
}

/// The body characters (`[A-Z0-9]`, at most 16) from `body_start` on.
fn access_key_id_body_len(bytes: &[u8], body_start: usize) -> usize {
    bytes.get(body_start..).map_or(0, |rest| {
        rest.iter()
            .take(ACCESS_KEY_ID_LEN - ACCESS_KEY_ID_PREFIX_LEN)
            .take_while(|byte| is_access_key_id_body_byte(byte))
            .count()
    })
}

/// #892: whether the key-id shape whose prefix starts at `at` lies inside a
/// longer `[A-Z0-9]` run on both sides: a body character right before it
/// (not the hex of a `\uXXXX` escape, which the redactor counts as a
/// boundary) and one right after its 16 body characters. No key id can lie
/// there, since the redactor needs a boundary on each side, and the shape
/// neither starts nor ends a key-id-like run. A dense run of prefixes
/// (`AKIAAKIA...`) is all such shapes but at its two ends.
fn access_key_id_shape_is_interior(bytes: &[u8], at: usize) -> bool {
    let Some(before) = at.checked_sub(1).map(|index| bytes[index]) else {
        return false;
    };
    if !is_access_key_id_body_byte(&before) || follows_json_escape(&bytes[..at]) {
        return false;
    }
    let body_start = at + ACCESS_KEY_ID_PREFIX_LEN;
    let body = access_key_id_body_len(bytes, body_start);
    body == ACCESS_KEY_ID_LEN - ACCESS_KEY_ID_PREFIX_LEN
        && bytes
            .get(body_start + body)
            .is_some_and(is_access_key_id_body_byte)
}

/// #890: where the key-id fragment that a hard cut at byte `end` leaves at
/// the end of `text[..end]` starts, or `None`. A fragment is a whole prefix
/// (`AKIA` or `ASIA`) plus 0 to 16 body characters (`[A-Z0-9]`) reaching
/// `end`: the cut hides what follows, so even a complete key-id shape there
/// cannot be told apart from part of a longer run. The earliest such start
/// is returned, so dropping from it drops the most. One to three bytes of
/// the prefix alone (`A`, `AK`, `AKI`) are not a fragment: they hold no
/// key-specific byte and are as common in ordinary text.
///
/// #892: a shape inside a longer `[A-Z0-9]` run on both sides of `text` is
/// not a fragment ([`access_key_id_shape_is_interior`]), so a cut deep in a
/// dense run of prefixes drops nothing instead of the whole run. Otherwise
/// the boundary is not [`access_key_id_stands_alone`]: a lower-case letter
/// next to the shape still counts as a run edge (#890, on purpose), which
/// over-drops at most the shape's own bytes and never keeps more of a
/// shape the redactor would redact.
#[must_use]
pub fn access_key_id_fragment_before(text: &str, end: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let head = bytes.get(..end)?;
    let last_start = end.checked_sub(ACCESS_KEY_ID_PREFIX_LEN)?;
    (end.saturating_sub(ACCESS_KEY_ID_LEN)..=last_start).find(|&at| {
        access_key_id_prefix_at(head, at)
            && head[at + ACCESS_KEY_ID_PREFIX_LEN..]
                .iter()
                .all(is_access_key_id_body_byte)
            && !access_key_id_shape_is_interior(bytes, at)
    })
}

/// #890: the mirror of [`access_key_id_fragment_before`] for a part kept
/// from byte `start` on: when a cut there splits a key-id shape of `text`
/// (a prefix starting before `start`, then up to 16 body characters) and at
/// least one body character lies at or after `start`, where that shape
/// ends; `None` otherwise. Every byte the tail would keep of it is a suffix
/// of a key id, so it is dropped whole. A cut inside a prefix that no body
/// character follows splits no key-specific byte. #892: a shape inside a
/// longer run on both sides is not split, as for the head.
#[must_use]
pub fn access_key_id_fragment_after(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    (start.saturating_sub(ACCESS_KEY_ID_LEN - 1)..start)
        .filter(|&at| access_key_id_prefix_at(bytes, at))
        .filter(|&at| !access_key_id_shape_is_interior(bytes, at))
        .filter_map(|at| {
            let body_start = at + ACCESS_KEY_ID_PREFIX_LEN;
            let body = access_key_id_body_len(bytes, body_start);
            let end = body_start + body;
            (body > 0 && start < end).then_some(end)
        })
        .max()
}

/// #897: whether a whole key-id shape (`AKIA`/`ASIA` and 16 body characters)
/// starts at byte `start` of `text`, whatever surrounds it. A hard cut that
/// keeps the text from `start` on would put the marker right before it, a
/// boundary the shape may not have in the text (an interior shape, which
/// [`access_key_id_fragment_after`] keeps); the kept part then starts one
/// byte later, so no whole shape touches the cut.
#[must_use]
pub fn access_key_id_shape_starts_at(text: &str, start: usize) -> bool {
    let bytes = text.as_bytes();
    access_key_id_prefix_at(bytes, start)
        && access_key_id_body_len(bytes, start + ACCESS_KEY_ID_PREFIX_LEN)
            == ACCESS_KEY_ID_LEN - ACCESS_KEY_ID_PREFIX_LEN
}

/// #897: the mirror of [`access_key_id_shape_starts_at`]: whether a whole
/// key-id shape ends exactly at byte `end` of `text`. A head kept up to `end`
/// would put the marker right after it; the head then ends one byte short.
/// Two whole shapes cannot end one byte apart (no prefix overlaps another
/// shifted by one byte), so giving up that byte never exposes another one.
#[must_use]
pub fn access_key_id_shape_ends_at(text: &str, end: usize) -> bool {
    end.checked_sub(ACCESS_KEY_ID_LEN)
        .is_some_and(|start| access_key_id_shape_starts_at(text, start))
}

fn marker_for_label(label_and_separator: &str) -> &'static str {
    let bytes = label_and_separator.as_bytes();
    let is_secret = (0..bytes.len()).any(|at| strip_word(&bytes[at..], b"secret").is_some());
    if is_secret {
        return AWS_SECRET_ACCESS_KEY_MARKER;
    }
    AWS_SESSION_TOKEN_MARKER
}

#[cfg(test)]
mod tests {
    use super::*;

    // Synthetic placeholders only: AWS's documented example key id and
    // obviously fake secret/token values. Never real credential output.
    const KEY_ID: &str = "AKIAIOSFODNN7EXAMPLE";
    const TEMP_KEY_ID: &str = "ASIAEXAMPLEEXAMPLE00";
    const SECRET: &str = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";
    const TOKEN: &str = "FwoGZXIvYXdzEXAMPLEtokenEXAMPLEtokenEXAMPLE+tokenEXAMPLE/token==";

    fn redact(text: &str) -> String {
        redact_aws_credentials(text).into_owned()
    }

    #[test]
    fn access_key_ids_are_replaced_by_the_marker() {
        let text = format!("id {KEY_ID} and temp {TEMP_KEY_ID}.");
        assert_eq!(
            redact(&text),
            format!("id {AWS_ACCESS_KEY_ID_MARKER} and temp {AWS_ACCESS_KEY_ID_MARKER}.")
        );
        // Escaped JSON inside plain text (a log line): `\n`, `\t` and
        // `'` before the key id are boundaries, not letters.
        let escaped = format!(r#"{{"msg":"a\n{KEY_ID}\t{TEMP_KEY_ID}'{KEY_ID}"}}"#);
        assert_eq!(
            redact(&escaped),
            format!(
                r#"{{"msg":"a\n{m}\t{m}'{m}"}}"#,
                m = AWS_ACCESS_KEY_ID_MARKER
            )
        );
    }

    #[test]
    fn json_leaves_and_keys_are_redacted_and_untouched_json_is_kept() {
        let value = serde_json::json!({
            "stdout": format!("line\n{KEY_ID}\nAWS_SECRET_ACCESS_KEY={SECRET}"),
            "args": ["--profile", "dev", format!("aws_session_token={TOKEN}")],
            KEY_ID: 1,
            "exit": 0
        });
        assert_eq!(
            redact_aws_credentials_in_json(&value),
            Some(serde_json::json!({
                "stdout": format!(
                    "line\n{AWS_ACCESS_KEY_ID_MARKER}\nAWS_SECRET_ACCESS_KEY={AWS_SECRET_ACCESS_KEY_MARKER}"
                ),
                "args": ["--profile", "dev", format!("aws_session_token={AWS_SESSION_TOKEN_MARKER}")],
                AWS_ACCESS_KEY_ID_MARKER: 1,
                "exit": 0
            }))
        );
        // A parsed object: the label is the key, the value a separate leaf.
        let structured = serde_json::json!({
            "Credentials": {
                "AccessKeyId": TEMP_KEY_ID,
                "SecretAccessKey": SECRET,
                "SessionToken": TOKEN,
                "Expiration": "2026-11-06T15:00:00Z"
            },
            "profile": {"aws_secret_access_key": SECRET, "aws_session_token": TOKEN},
            "code": {"sessionToken": "SessionTokenProviderInterface"}
        });
        let once = redact_aws_credentials_in_json(&structured).expect("redacted");
        assert_eq!(
            once,
            serde_json::json!({
                "Credentials": {
                    "AccessKeyId": AWS_ACCESS_KEY_ID_MARKER,
                    "SecretAccessKey": AWS_SECRET_ACCESS_KEY_MARKER,
                    "SessionToken": AWS_SESSION_TOKEN_MARKER,
                    "Expiration": "2026-11-06T15:00:00Z"
                },
                "profile": {
                    "aws_secret_access_key": AWS_SECRET_ACCESS_KEY_MARKER,
                    "aws_session_token": AWS_SESSION_TOKEN_MARKER
                },
                "code": {"sessionToken": "SessionTokenProviderInterface"}
            })
        );
        assert_eq!(redact_aws_credentials_in_json(&once), None, "idempotent");

        let plain = serde_json::json!({
            "command": "git log -1 --format=%H",
            "sha": "18ba85c6fe3dc80bec270a5639060ad42ed878b4",
            "lines": [1, 2, {"blob": "QUtJQUlPU0ZPRE5ON0VYQU1QTEU="}]
        });
        assert_eq!(redact_aws_credentials_in_json(&plain), None);
    }

    #[test]
    fn labelled_secrets_and_tokens_are_replaced_in_every_separator_form() {
        let cases = [
            (
                format!("aws_secret_access_key = {SECRET}"),
                format!("aws_secret_access_key = {AWS_SECRET_ACCESS_KEY_MARKER}"),
            ),
            (
                format!("export AWS_SECRET_ACCESS_KEY={SECRET}"),
                format!("export AWS_SECRET_ACCESS_KEY={AWS_SECRET_ACCESS_KEY_MARKER}"),
            ),
            (
                format!("export AWS_SECRET_ACCESS_KEY=\"{SECRET}\""),
                format!("export AWS_SECRET_ACCESS_KEY=\"{AWS_SECRET_ACCESS_KEY_MARKER}\""),
            ),
            (
                format!("SecretAccessKey: {SECRET}"),
                format!("SecretAccessKey: {AWS_SECRET_ACCESS_KEY_MARKER}"),
            ),
            (
                format!("aws configure set aws_secret_access_key {SECRET}"),
                format!("aws configure set aws_secret_access_key {AWS_SECRET_ACCESS_KEY_MARKER}"),
            ),
            (
                format!("aws_session_token={TOKEN}"),
                format!("aws_session_token={AWS_SESSION_TOKEN_MARKER}"),
            ),
            (
                format!("export AWS_SESSION_TOKEN='{TOKEN}'"),
                format!("export AWS_SESSION_TOKEN='{AWS_SESSION_TOKEN_MARKER}'"),
            ),
            (
                format!("sessionToken => {TOKEN}"),
                format!("sessionToken => {AWS_SESSION_TOKEN_MARKER}"),
            ),
            (
                format!("AWSSecretAccessKey={SECRET}"),
                format!("AWSSecretAccessKey={AWS_SECRET_ACCESS_KEY_MARKER}"),
            ),
            (
                format!("--secret-access-key {SECRET}"),
                format!("--secret-access-key {AWS_SECRET_ACCESS_KEY_MARKER}"),
            ),
            (
                format!("secret_access_key: '{SECRET}'"),
                format!("secret_access_key: '{AWS_SECRET_ACCESS_KEY_MARKER}'"),
            ),
            (
                format!("session_token = {TOKEN}"),
                format!("session_token = {AWS_SESSION_TOKEN_MARKER}"),
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(redact(&input), expected, "input: {input}");
        }
    }

    #[test]
    fn json_tool_results_keep_their_shape_with_values_redacted() {
        let output = serde_json::json!({
            "Credentials": {
                "AccessKeyId": TEMP_KEY_ID,
                "SecretAccessKey": SECRET,
                "SessionToken": TOKEN,
                "Expiration": "2026-11-06T15:00:00Z"
            }
        });
        let pretty = serde_json::to_string_pretty(&output).unwrap();
        let redacted: serde_json::Value = serde_json::from_str(&redact(&pretty)).unwrap();
        assert_eq!(
            redacted,
            serde_json::json!({
                "Credentials": {
                    "AccessKeyId": AWS_ACCESS_KEY_ID_MARKER,
                    "SecretAccessKey": AWS_SECRET_ACCESS_KEY_MARKER,
                    "SessionToken": AWS_SESSION_TOKEN_MARKER,
                    "Expiration": "2026-11-06T15:00:00Z"
                }
            })
        );

        // The same output nested as a JSON string (a serialized tool_input
        // or metadata value): escaped quotes are still a label separator, and
        // the outer JSON stays valid.
        let nested = serde_json::to_string(&serde_json::json!({ "stdout": pretty })).unwrap();
        let outer: serde_json::Value = serde_json::from_str(&redact(&nested)).unwrap();
        let inner: serde_json::Value =
            serde_json::from_str(outer["stdout"].as_str().unwrap()).unwrap();
        assert_eq!(inner, redacted);
    }

    #[test]
    fn multi_line_env_output_redacts_each_credential_line() {
        let env = format!(
            "HOME=/home/agent\nAWS_ACCESS_KEY_ID={KEY_ID}\nAWS_SECRET_ACCESS_KEY={SECRET}\n\
             AWS_SESSION_TOKEN={TOKEN}\nAWS_REGION=us-east-1\n"
        );
        assert_eq!(
            redact(&env),
            format!(
                "HOME=/home/agent\nAWS_ACCESS_KEY_ID={AWS_ACCESS_KEY_ID_MARKER}\n\
                 AWS_SECRET_ACCESS_KEY={AWS_SECRET_ACCESS_KEY_MARKER}\n\
                 AWS_SESSION_TOKEN={AWS_SESSION_TOKEN_MARKER}\nAWS_REGION=us-east-1\n"
            )
        );
    }

    #[test]
    fn non_matching_text_is_returned_borrowed_and_byte_identical() {
        let texts = [
            // git SHAs, a sha256 digest, a base64 blob (with AKIA inside a
            // longer word), an unlabelled 40-character secret-shaped string.
            "commit 18ba85c6fe3dc80bec270a5639060ad42ed878b4\nAuthor: agent",
            "sha256:9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08",
            "data:application/octet-stream;base64,QUtJQUlPU0ZPRE5ON0VYQU1QTEU=xAKIAIOSFODNN7EXAMPLEQ",
            "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
            "AKIAIOSFODNN7EXAMPLE1",
            "the secret is in the vault; rotate the access key and session token weekly",
            "aws_secret_access_key = <from the vault>",
            "SessionToken: null",
            // Source code an agent reads: a label beside an identifier.
            "interface Creds { sessionToken: SessionTokenProviderInterface; }",
            "private final SessionToken sessionTokenProviderFactory;",
            "const token = { secretAccessKey: process.env.AWS_SECRET_ACCESS_KEY };",
            "",
        ];
        for text in texts {
            let out = redact_aws_credentials(text);
            assert!(matches!(out, Cow::Borrowed(_)), "rewritten: {text}");
            assert_eq!(out.as_bytes(), text.as_bytes());
        }
    }

    #[test]
    fn redacting_twice_equals_redacting_once() {
        let text = format!(
            "{{\"AccessKeyId\":\"{KEY_ID}\",\"SecretAccessKey\":\"{SECRET}\",\
             \"SessionToken\":\"{TOKEN}\"}}\nexport AWS_SECRET_ACCESS_KEY={SECRET}"
        );
        let once = redact(&text);
        assert!(once.contains(AWS_SECRET_ACCESS_KEY_MARKER));
        assert_eq!(redact(&once), once);
    }

    /// #886 item 1: two keys that redact to the same marker are both kept,
    /// each with its own value, under distinct redacted keys. The literal
    /// lists keys in sorted order so the result is the same with or without
    /// serde_json's `preserve_order`.
    #[test]
    fn two_credential_shaped_object_keys_both_survive_redacted_and_distinct() {
        let value = serde_json::json!({
            KEY_ID: "first",
            TEMP_KEY_ID: "second",
            "exit": 0
        });
        let once = redact_aws_credentials_in_json(&value).expect("redacted");
        assert_eq!(
            once,
            serde_json::json!({
                AWS_ACCESS_KEY_ID_MARKER: "first",
                format!("{AWS_ACCESS_KEY_ID_MARKER}#2"): "second",
                "exit": 0
            })
        );
        assert_eq!(redact_aws_credentials_in_json(&once), None, "idempotent");

        // A key that already holds the marker (an earlier redaction) keeps
        // its value; the newly redacted key takes the next free name.
        let mixed = serde_json::json!({
            KEY_ID: "new",
            AWS_ACCESS_KEY_ID_MARKER: "kept",
            format!("{AWS_ACCESS_KEY_ID_MARKER}#2"): "kept too"
        });
        assert_eq!(
            redact_aws_credentials_in_json(&mixed),
            Some(serde_json::json!({
                AWS_ACCESS_KEY_ID_MARKER: "kept",
                format!("{AWS_ACCESS_KEY_ID_MARKER}#2"): "kept too",
                format!("{AWS_ACCESS_KEY_ID_MARKER}#3"): "new"
            }))
        );
    }

    /// #886 item 2: the pre-check folds a label the way the `(?i)` regex
    /// does, so a label spelled with a Unicode case fold of `s` (U+017F) or
    /// `k` (U+212A) is redacted, with the marker of its label.
    #[test]
    fn a_label_with_a_unicode_case_fold_is_redacted_like_its_ascii_form() {
        let cases = [
            (
                format!("aws_\u{17F}ecret_access_key={SECRET}"),
                format!("aws_\u{17F}ecret_access_key={AWS_SECRET_ACCESS_KEY_MARKER}"),
            ),
            (
                format!("AWS_SECRET_ACCESS_\u{212A}EY={SECRET}"),
                format!("AWS_SECRET_ACCESS_\u{212A}EY={AWS_SECRET_ACCESS_KEY_MARKER}"),
            ),
            (
                format!("\u{17F}ession_token: {TOKEN}"),
                format!("\u{17F}ession_token: {AWS_SESSION_TOKEN_MARKER}"),
            ),
            (
                format!("{{\"\u{17F}ecretAcce\u{17F}\u{17F}\u{212A}ey\": \"{SECRET}\"}}"),
                format!(
                    "{{\"\u{17F}ecretAcce\u{17F}\u{17F}\u{212A}ey\": \"{AWS_SECRET_ACCESS_KEY_MARKER}\"}}"
                ),
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(redact(&input), expected, "input: {input}");
        }
    }

    /// #886 item 3 ruling: a labelled value is exempt only when it is letters
    /// only and not 40 characters long (a code identifier). A 40-character
    /// hex string or a 40-letter string under any secret or token label is a
    /// credential value and is redacted; unlabelled, it stays byte-identical.
    #[test]
    fn labelled_forty_character_values_are_redacted_under_every_label() {
        let hex = "0123456789abcdef0123456789abcdef01234567";
        let letters = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMN";
        assert_eq!((hex.len(), letters.len()), (40, 40));
        for value in [hex, letters] {
            for (label, marker) in [
                ("aws_secret_access_key=", AWS_SECRET_ACCESS_KEY_MARKER),
                ("\"SecretAccessKey\": \"", AWS_SECRET_ACCESS_KEY_MARKER),
                ("aws_session_token=", AWS_SESSION_TOKEN_MARKER),
                ("SessionToken: ", AWS_SESSION_TOKEN_MARKER),
            ] {
                assert_eq!(
                    redact(&format!("{label}{value}")),
                    format!("{label}{marker}"),
                    "{label}{value}"
                );
            }
            assert_eq!(redact(value), value);
        }
    }

    fn split_fixtures() -> Vec<String> {
        vec![
            format!(
                "env:\nAWS_ACCESS_KEY_ID={KEY_ID}\nAWS_SECRET_ACCESS_KEY={SECRET}\n\
                 AWS_SESSION_TOKEN={TOKEN}\nAWS_REGION=us-east-1\n"
            ),
            format!(
                r#"{{"Credentials":{{"AccessKeyId":"{TEMP_KEY_ID}","SecretAccessKey":"{SECRET}","SessionToken":"{TOKEN}"}}}}"#
            ),
            format!(r#"{{"msg":"a\n{KEY_ID}\t{TEMP_KEY_ID}é{KEY_ID}, x{KEY_ID}1"}}"#),
            format!(
                "aws configure set aws_secret_access_key {SECRET}; sessionToken => {TOKEN}, \
                 caf\u{e9} aws_\u{17F}ecret_access_key: '{SECRET}' (SessionToken: Provider)"
            ),
            "commit 18ba85c6fe3dc80bec270a5639060ad42ed878b4\nrotate the session token".into(),
        ]
    }

    /// #886 item 5: no pattern match spans a safe cut, so redacting the two
    /// sides of one separately gives exactly the redaction of the whole.
    /// That is what lets the store redact only the kept head and tail of a
    /// capped body.
    #[test]
    fn a_safe_cut_never_splits_a_redaction() {
        for text in split_fixtures() {
            let whole = redact(&text);
            let safe: Vec<usize> = (0..=text.len())
                .filter(|&index| is_redaction_safe_cut(&text, index))
                .collect();
            assert!(safe.len() > 2, "{text}");
            for index in safe {
                let joined = format!("{}{}", redact(&text[..index]), redact(&text[index..]));
                assert_eq!(joined, whole, "cut at {index} of {text}");
            }
        }
        // No position inside a credential (or between its label and value)
        // is a safe cut.
        let text = format!("x aws_secret_access_key = {SECRET}, id {KEY_ID}.");
        let label_start = text.find("aws_").unwrap();
        let secret_end = text.find(SECRET).unwrap() + SECRET.len();
        let key_start = text.find(KEY_ID).unwrap();
        let blocked = (label_start + 1..secret_end).chain(key_start + 1..key_start + KEY_ID.len());
        for index in blocked {
            assert!(!is_redaction_safe_cut(&text, index), "{index}");
        }
    }

    #[test]
    fn the_safe_cut_search_finds_the_nearest_safe_position_inside_its_bound() {
        for text in split_fixtures() {
            for index in 0..=text.len() {
                let before = redaction_safe_cut_at_or_before(&text, index);
                let after = redaction_safe_cut_at_or_after(&text, index);
                assert!(before <= index && is_redaction_safe_cut(&text, before));
                assert!(after >= index && is_redaction_safe_cut(&text, after));
                assert!((before + 1..=index).all(|at| !is_redaction_safe_cut(&text, at)));
                assert!((index..after).all(|at| !is_redaction_safe_cut(&text, at)));
            }
        }
        let text = format!("ok.\n{KEY_ID}\nend");
        let key_start = text.find(KEY_ID).unwrap();
        assert_eq!(
            redaction_safe_cut_at_or_before(&text, key_start + 5),
            key_start
        );
        assert_eq!(
            redaction_safe_cut_at_or_after(&text, key_start + 5),
            key_start + KEY_ID.len()
        );
        assert_eq!(redaction_safe_cut_at_or_after(&text, 10_000), text.len());
    }

    /// #886 review: the bounded search agrees with the unbounded one inside
    /// its window and gives up (`None`) past it, so a long unbroken run costs
    /// at most the window to search.
    #[test]
    fn the_bounded_safe_cut_search_agrees_inside_its_window_and_gives_up_past_it() {
        for text in split_fixtures() {
            for index in 0..=text.len() {
                for walk in [0, 3, 40] {
                    let before = redaction_safe_cut_at_or_before(&text, index);
                    let after = redaction_safe_cut_at_or_after(&text, index);
                    assert_eq!(
                        redaction_safe_cut_at_or_before_within(&text, index, walk),
                        (index - before <= walk).then_some(before)
                    );
                    assert_eq!(
                        redaction_safe_cut_at_or_after_within(&text, index, walk),
                        (after - index <= walk).then_some(after)
                    );
                }
            }
        }
        let blob = format!("x\n{}\ny", "QmFzZTY0+/".repeat(500));
        assert_eq!(
            redaction_safe_cut_at_or_before_within(&blob, 2_500, 1_024),
            None
        );
        assert_eq!(
            redaction_safe_cut_at_or_after_within(&blob, 2_500, 1_024),
            None
        );
        assert_eq!(
            redaction_safe_cut_at_or_before_within(&blob, 900, 1_024),
            Some(2)
        );
        assert_eq!(
            redaction_safe_cut_at_or_after_within(&blob, 4_500, 1_024),
            Some(blob.len() - 2)
        );
        assert_eq!(
            redaction_safe_cut_at_or_after_within(&blob, 99_999, 0),
            Some(blob.len())
        );
    }

    /// #890: a cut at every offset through a key id: the head part ends in a
    /// fragment exactly when it holds the whole prefix, the tail part starts
    /// with one exactly when it holds a body character, and both name the
    /// key id's own start and end.
    #[test]
    fn key_id_fragments_at_a_cut_are_found_from_the_whole_prefix_on() {
        for key in [KEY_ID, TEMP_KEY_ID] {
            let text = format!("x{key}Q+");
            let (start, end) = (1, 1 + key.len());
            for cut in 0..=text.len() {
                let head = (cut >= start + 4 && cut <= end).then_some(start);
                assert_eq!(access_key_id_fragment_before(&text, cut), head, "{cut}");
                let tail = (cut > start && cut < end).then_some(end);
                assert_eq!(access_key_id_fragment_after(&text, cut), tail, "{cut}");
            }
        }
        // A prefix with no body after it, a run longer than a key id, and two
        // overlapping prefixes.
        assert_eq!(access_key_id_fragment_after("xAKIA+", 3), None);
        assert_eq!(access_key_id_fragment_before("xAKIA", 5), Some(1));
        let run = format!("{KEY_ID}0123");
        assert_eq!(access_key_id_fragment_before(&run, run.len()), None);
        assert_eq!(access_key_id_fragment_after(&run, 10), Some(20));
        assert_eq!(access_key_id_fragment_before("AKIAKIA7", 8), Some(0));
        assert_eq!(access_key_id_fragment_after("AKIAKIA7", 4), Some(8));
        assert_eq!(access_key_id_fragment_before("lowercase", 4), None);
    }

    /// #892 item 3: a key-id shape with an `[A-Z0-9]` byte on both sides
    /// (inside a dense run of prefixes, a long upper-case hash) is no
    /// fragment: no key id can lie there, so a cut deep inside such a run
    /// keeps it. A shape that starts or ends its run is still one, whatever
    /// letter touches the other side (the #890 rule, kept on purpose).
    #[test]
    fn a_key_id_shape_inside_a_longer_run_is_no_fragment_and_a_run_edge_still_is() {
        let dense = format!("-{}-", "AKIA".repeat(50));
        // Deep inside the run: every candidate shape is interior.
        assert_eq!(access_key_id_fragment_before(&dense, 101), None);
        assert_eq!(access_key_id_fragment_after(&dense, 101), None);
        assert_eq!(access_key_id_fragment_before(&dense, 99), None);
        // Near the run's start the first prefix starts the run; near its end
        // the last shapes end it.
        assert_eq!(access_key_id_fragment_before(&dense, 11), Some(1));
        assert_eq!(access_key_id_fragment_after(&dense, 195), Some(201));
        assert_eq!(access_key_id_fragment_before(&dense, 199), Some(181));
        let digits = format!("-{}-", "ASIA7".repeat(40));
        assert_eq!(access_key_id_fragment_before(&digits, 103), None);
        assert_eq!(access_key_id_fragment_after(&digits, 103), None);
        // Kept from #890: a lower-case letter is a run edge, so a shape it
        // touches is a fragment even though the redactor would not redact
        // the whole shape there (it does not stand alone).
        assert_eq!(
            access_key_id_fragment_before(&format!("x{KEY_ID}Q"), 9),
            Some(1)
        );
        assert_eq!(
            access_key_id_fragment_after(&format!("Q{KEY_ID}x"), 9),
            Some(21)
        );
        // A JSON `\u` escape before a prefix is a boundary, as for the
        // redactor.
        let escaped = format!(r"\u00AF{KEY_ID}Q");
        assert_eq!(access_key_id_fragment_before(&escaped, 14), Some(6));
    }

    /// #897 item 2: a whole key-id shape is found exactly where it starts and
    /// exactly where it ends, interior or not; a shorter run, a position one
    /// byte off and a dense run's aligned positions behave as the edge rule
    /// needs (every aligned position of `AKIA...` starts and ends a shape,
    /// the positions one byte before do neither).
    #[test]
    fn a_whole_key_id_shape_is_found_exactly_at_its_start_and_its_end() {
        let interior = format!("9{KEY_ID}Q");
        assert!(access_key_id_shape_starts_at(&interior, 1));
        assert!(access_key_id_shape_ends_at(&interior, 21));
        assert!(access_key_id_shape_ends_at(KEY_ID, KEY_ID.len()));
        assert!(access_key_id_shape_starts_at(KEY_ID, 0));
        for off_by_one in [0, 2] {
            assert!(!access_key_id_shape_starts_at(&interior, off_by_one));
        }
        for off_by_one in [20, 22] {
            assert!(!access_key_id_shape_ends_at(&interior, off_by_one));
        }
        let short = &KEY_ID[..19];
        assert!(!access_key_id_shape_starts_at(short, 0));
        assert!(!access_key_id_shape_ends_at(short, short.len()));
        assert!(!access_key_id_shape_ends_at(KEY_ID, 3));
        let dense = "AKIA".repeat(10);
        assert!(access_key_id_shape_ends_at(&dense, 24));
        assert!(access_key_id_shape_starts_at(&dense, 16));
        assert!(!access_key_id_shape_ends_at(&dense, 23));
        assert!(!access_key_id_shape_starts_at(&dense, 17));
    }

    /// #892: a label inside a value kept as a code identifier is still a
    /// label: its own value is redacted.
    #[test]
    fn a_label_inside_an_identifier_value_still_has_its_value_redacted() {
        let cases = [
            (
                format!("sessiontoken:abcdefsessiontoken:{TOKEN}"),
                format!("sessiontoken:abcdefsessiontoken:{AWS_SESSION_TOKEN_MARKER}"),
            ),
            (
                format!("SessionToken: AssumeRoleSessionToken: {TOKEN}\n"),
                format!("SessionToken: AssumeRoleSessionToken: {AWS_SESSION_TOKEN_MARKER}\n"),
            ),
            (
                format!("secretaccesskey={}secretaccesskey:{SECRET}", "q".repeat(30)),
                format!(
                    "secretaccesskey={}secretaccesskey:{AWS_SECRET_ACCESS_KEY_MARKER}",
                    "q".repeat(30)
                ),
            ),
        ];
        for (text, redacted) in &cases {
            assert_eq!(&redact(text), redacted);
            assert_eq!(redact(redacted), *redacted);
        }
        // The identifier itself is still kept.
        let identifier = "sessionToken: SessionTokenProvider";
        assert_eq!(redact(identifier), identifier);
    }

    /// The characters a match can hold, pinned against the regex crate's
    /// `(?i)` folding: every character the label and value classes accept is
    /// a cut blocker, and the only non-ASCII ones are the two folds the
    /// label pre-check handles.
    #[test]
    fn every_character_a_match_can_hold_blocks_a_cut() {
        let class = Regex::new(r#"(?i)^[a-z0-9+=/_\-"'\\ \t:>]$"#).unwrap();
        let mut buffer = [0_u8; 4];
        let accepted: Vec<char> = (0..=0x10_FFFF_u32)
            .filter_map(char::from_u32)
            .filter(|c| class.is_match(c.encode_utf8(&mut buffer)))
            .collect();
        let blockers: Vec<char> = accepted
            .iter()
            .copied()
            .filter(|c| can_sit_inside_a_match(*c))
            .collect();
        assert_eq!(blockers, accepted);
        let non_ascii: Vec<char> = accepted.into_iter().filter(|c| !c.is_ascii()).collect();
        assert_eq!(non_ascii, vec!['\u{17F}', '\u{212A}']);
    }
}
