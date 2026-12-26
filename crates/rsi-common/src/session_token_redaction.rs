//! #1242 (hub #6632): redact live daemon-minted session bearers from text
//! before a conversation event is persisted.
//!
//! The daemon's token registry keeps no plaintext bearer, only a domain
//! separated SHA-256 verifier ([`transport_verifier`]). This module keeps the
//! same verifiers, never a bearer, in a process-wide live set that the registry
//! maintains on every mint, remint and revoke ([`track_live_verifier`],
//! [`untrack_live_verifier`]).
//!
//! [`redact_session_tokens`] finds each maximal run of lowercase hex digits,
//! hashes the 64-digit window(s) of it and replaces a window only when its
//! verifier is a live one. So redaction is by exact value: a 64-hex string that
//! is not a live token (a sha256 digest, a git object id pair) is stored
//! byte-identical, and no bearer is ever held, logged or compared in the clear.
//!
//! The store's event writers reach this through
//! `credential_redaction::redact_aws_credentials`, the one redaction primitive
//! every persisted column goes through, so a new provider path that stores
//! through the store is covered by default.
//!
//! Limits, by design: a bearer that a provider itself truncated, re-encoded
//! (base64, URL-escaped) or split across two events is not an exact value and
//! is not matched.

use serde_json::Value;
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{LazyLock, RwLock};

/// The fixed marker that replaces a live session bearer. It is the marker the
/// Harness shell uses for its own bearer (#4442, `rsid-harness`
/// `REDACTED_MARKER`).
pub const SESSION_TOKEN_MARKER: &str = "[REDACTED]";

/// A minted bearer is exactly this many lowercase hexadecimal bytes.
const BEARER_LEN: usize = 64;

/// A hex run longer than this is not scanned for a bearer inside it except at
/// its two ends: it bounds the hashing cost of adversarial output. A run of 65
/// to this many digits (a bearer after `\f`, `0x`, a short hex prefix) is
/// checked at every offset.
const FULL_WINDOW_SCAN_MAX_RUN: usize = 80;

type Verifier = [u8; 32];

/// Live verifiers with a count, so two registries holding the same bearer (a
/// test fixture) do not drop it for each other.
static LIVE: LazyLock<RwLock<HashMap<Verifier, usize>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));
/// Number of live verifiers: the hot-path skip when no bearer is registered.
static LIVE_COUNT: AtomicUsize = AtomicUsize::new(0);

/// The domain-separated verifier of a minted bearer; `None` when `token` is
/// not 64 lowercase hex bytes. The one derivation, shared by the daemon's
/// token registry and this redactor.
pub fn transport_verifier(token: &str) -> Option<[u8; 32]> {
    let bytes = token.as_bytes();
    if bytes.len() != BEARER_LEN || !bytes.iter().all(is_lower_hex) {
        return None;
    }
    Some(digest(bytes))
}

fn digest(bytes: &[u8]) -> Verifier {
    let mut hash = Sha256::new();
    hash.update(b"rsi-agent-transport-v1\0");
    hash.update(bytes);
    hash.finalize().into()
}

fn is_lower_hex(byte: &u8) -> bool {
    matches!(byte, b'0'..=b'9' | b'a'..=b'f')
}

/// Register one live verifier. Called by the token registry under its own
/// write guard, so the set never lags a minted bearer.
pub fn track_live_verifier(verifier: [u8; 32]) {
    let mut live = LIVE
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *live.entry(verifier).or_insert(0) += 1;
    LIVE_COUNT.store(live.len(), Ordering::Release);
}

/// Drop one registration of a verifier (revoked, replaced or dropped).
pub fn untrack_live_verifier(verifier: &[u8; 32]) {
    let mut live = LIVE
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(count) = live.get_mut(verifier) {
        *count -= 1;
        if *count == 0 {
            live.remove(verifier);
        }
    }
    LIVE_COUNT.store(live.len(), Ordering::Release);
}

/// `text` with every live session bearer replaced by [`SESSION_TOKEN_MARKER`].
/// Text without one, and every text while no bearer is registered, is
/// returned borrowed, byte-identical.
pub fn redact_session_tokens(text: &str) -> Cow<'_, str> {
    redact_session_tokens_inner(text, false)
}

// #9639: Exhaustively scan every 64-byte lowercase-hex window across any hex run >= 64 bytes
// #9639: (without the 80-char interior skip) for bounded agent Issue inputs; skips in O(1) when
// #9639: `LIVE_COUNT == 0`.
pub fn redact_session_tokens_exhaustive(input: &str) -> Cow<'_, str> {
    redact_session_tokens_inner(input, true)
}

// #9639: Shared scanner supporting both stream-bounded and exhaustive 64-hex window modes.
fn redact_session_tokens_inner(text: &str, exhaustive: bool) -> Cow<'_, str> {
    if LIVE_COUNT.load(Ordering::Acquire) == 0 || text.len() < BEARER_LEN {
        return Cow::Borrowed(text);
    }
    let live = LIVE.read().unwrap_or_else(|poisoned| poisoned.into_inner());
    let bytes = text.as_bytes();
    let mut out: Option<String> = None;
    let mut copied = 0;
    let mut index = 0;
    while index < bytes.len() {
        if !is_lower_hex(&bytes[index]) {
            index += 1;
            continue;
        }
        let start = index;
        while index < bytes.len() && is_lower_hex(&bytes[index]) {
            index += 1;
        }
        let run = index - start;
        if run < BEARER_LEN {
            continue;
        }
        let mut spans: Vec<(usize, usize)> = Vec::new();
        let mut offset = 0;
        let last = run - BEARER_LEN;
        while offset <= last {
            let from = start + offset;
            if live.contains_key(&digest(&bytes[from..from + BEARER_LEN])) {
                let end = from + BEARER_LEN;
                // #9639: Coalesce strictly overlapping spans (`from < prev_end`) into one
                // #9639: marker while keeping back-to-back adjacent bearers (`from == prev_end`)
                // #9639: as distinct markers.
                if let Some((_, prev_end)) = spans.last_mut()
                    && from < *prev_end
                {
                    *prev_end = (*prev_end).max(end);
                } else {
                    spans.push((from, end));
                }
                offset = if exhaustive {
                    offset + 1
                } else {
                    offset + BEARER_LEN
                };
                continue;
            }
            offset = if exhaustive || run <= FULL_WINDOW_SCAN_MAX_RUN || offset == last {
                offset + 1
            } else {
                // #9639: Stream-bounded mode checks only the two ends of a long run.
                last
            };
        }
        for (span_start, span_end) in spans {
            let out = out.get_or_insert_with(|| String::with_capacity(text.len()));
            // #9639: Hex digits are ASCII, so every offset is a char boundary.
            out.push_str(&text[copied..span_start]);
            out.push_str(SESSION_TOKEN_MARKER);
            copied = span_end;
        }
    }
    match out {
        Some(mut out) => {
            out.push_str(&text[copied..]);
            Cow::Owned(out)
        }
        None => Cow::Borrowed(text),
    }
}

/// `value` with [`redact_session_tokens`] applied to every string and object
/// key; `None` when nothing changed. (The store reaches the same effect through
/// `redact_aws_credentials_in_json`, which calls this per string and key.)
pub fn redact_session_tokens_in_json(value: &Value) -> Option<Value> {
    redact_session_tokens_in_json_inner(value, false)
}

// #9642: Exhaustively redact live session bearers across every JSON string and object key
// #9642: (scanning interior 64-hex windows of >80-char hex runs) before any clipping occurs.
pub fn redact_session_tokens_in_json_exhaustive(value: &Value) -> Option<Value> {
    redact_session_tokens_in_json_inner(value, true)
}

// #9642: Shared recursive JSON redactor supporting stream-bounded and exhaustive modes.
fn redact_session_tokens_in_json_inner(value: &Value, exhaustive: bool) -> Option<Value> {
    match value {
        Value::String(text) => match redact_session_tokens_inner(text, exhaustive) {
            Cow::Owned(redacted) => Some(Value::String(redacted)),
            Cow::Borrowed(_) => None,
        },
        Value::Array(items) => {
            let redacted: Vec<Option<Value>> = items
                .iter()
                .map(|item| redact_session_tokens_in_json_inner(item, exhaustive))
                .collect();
            if redacted.iter().all(Option::is_none) {
                return None;
            }
            Some(Value::Array(
                items
                    .iter()
                    .zip(redacted)
                    .map(|(item, redacted)| redacted.unwrap_or_else(|| item.clone()))
                    .collect(),
            ))
        }
        Value::Object(map) => {
            let mut changed = false;
            let mut out = serde_json::Map::new();
            for (key, item) in map {
                let new_key = redact_session_tokens_inner(key, exhaustive);
                let new_item = redact_session_tokens_in_json_inner(item, exhaustive);
                changed |= matches!(new_key, Cow::Owned(_)) || new_item.is_some();
                let base_name = new_key.into_owned();
                let mut name = base_name.clone();
                let mut ordinal = 2_u64;
                while out.contains_key(&name) {
                    name = format!("{base_name}#{ordinal}");
                    ordinal += 1;
                }
                out.insert(name, new_item.unwrap_or_else(|| item.clone()));
            }
            changed.then_some(Value::Object(out))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A clearly synthetic bearer: valid shape, never minted.
    const FAKE: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    const FAKE_B: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
    const NOT_LIVE: &str = "1111111111111111111111111111111111111111111111111111111111111111";

    fn live(token: &str) -> [u8; 32] {
        let verifier = transport_verifier(token).expect("synthetic bearer shape");
        track_live_verifier(verifier);
        verifier
    }

    #[test]
    fn exact_live_value_is_replaced_and_other_hex_is_kept() {
        let verifier = live(FAKE);
        let text = format!("SEED_SESSION_TOKEN={FAKE}\nsha={NOT_LIVE}\nend");
        let redacted = redact_session_tokens(&text);
        assert!(
            redacted == format!("SEED_SESSION_TOKEN={SESSION_TOKEN_MARKER}\nsha={NOT_LIVE}\nend")
        );
        untrack_live_verifier(&verifier);
    }

    #[test]
    fn text_without_a_live_token_is_borrowed_byte_identical() {
        let verifier = live(FAKE);
        let text = format!("plain {NOT_LIVE} text {}", &FAKE[..63]);
        assert!(matches!(redact_session_tokens(&text), Cow::Borrowed(t) if t == text));
        untrack_live_verifier(&verifier);
    }

    #[test]
    fn a_token_glued_to_a_hex_prefix_or_repeated_is_still_replaced() {
        let verifier = live(FAKE_B);
        let text = format!("\\f{FAKE_B} {FAKE_B}{FAKE_B}");
        let redacted = redact_session_tokens(&text);
        assert!(
            redacted == format!("\\f{m} {m}{m}", m = SESSION_TOKEN_MARKER),
            "{redacted}"
        );
        untrack_live_verifier(&verifier);
    }

    #[test]
    fn revoked_token_is_no_longer_redacted() {
        let revoked = "2222222222222222222222222222222222222222222222222222222222222222";
        let verifier = live(revoked);
        untrack_live_verifier(&verifier);
        let text = format!("token {revoked}");
        assert!(matches!(redact_session_tokens(&text), Cow::Borrowed(_)));
    }

    #[test]
    fn json_strings_and_keys_are_redacted() {
        let verifier = live(FAKE);
        let value = json!({"a": [format!("x {FAKE}")], FAKE: "v", "n": 1});
        let redacted = redact_session_tokens_in_json(&value).expect("changed");
        assert!(
            redacted
                == json!({"a": [format!("x {SESSION_TOKEN_MARKER}")],
                SESSION_TOKEN_MARKER: "v", "n": 1})
        );
        assert!(redact_session_tokens_in_json(&json!({"a": NOT_LIVE})).is_none());
        untrack_live_verifier(&verifier);
    }

    #[test]
    fn transport_verifier_requires_the_minted_shape() {
        assert!(transport_verifier(&FAKE[..63]).is_none());
        assert!(transport_verifier(&FAKE.to_uppercase()).is_none());
        assert!(transport_verifier(FAKE).is_some());
    }

    // #9639: Verify `redact_session_tokens_exhaustive` catches bearers embedded inside >80-char hex runs.
    #[test]
    fn exhaustive_redaction_catches_bearer_inside_long_hex_runs() {
        let v1 = live(FAKE);
        let v2 = live(FAKE_B);
        let prefix = "a".repeat(28);
        let suffix = "b".repeat(28);
        let embedded = format!("{prefix}{FAKE}{suffix}");
        assert_eq!(embedded.len(), 120);
        let redacted = redact_session_tokens_exhaustive(&embedded);
        assert_eq!(redacted, format!("{prefix}{SESSION_TOKEN_MARKER}{suffix}"));

        // #9639: Multiple bearers inside one long hex run are all redacted.
        let multi = format!("{prefix}{FAKE}{}{FAKE_B}{suffix}", "c".repeat(24));
        assert_eq!(
            redact_session_tokens_exhaustive(&multi),
            format!(
                "{prefix}{SESSION_TOKEN_MARKER}{}{SESSION_TOKEN_MARKER}{suffix}",
                "c".repeat(24)
            )
        );

        // #9639: Overlapping bearers (`FAKE` + `&FAKE_B[1..]`, sharing trailing/leading `'f'`)
        // #9639: coalesce into a single marker with zero bearer bytes remaining, while back-to-back
        // #9639: adjacent bearers still emit two distinct markers.
        let overlapped = format!("{FAKE}{}", &FAKE_B[1..]);
        assert_eq!(overlapped.len(), 127);
        assert_eq!(
            redact_session_tokens_exhaustive(&overlapped),
            SESSION_TOKEN_MARKER
        );
        let adjacent = format!("{FAKE}{FAKE_B}");
        assert_eq!(
            redact_session_tokens_exhaustive(&adjacent),
            format!("{SESSION_TOKEN_MARKER}{SESSION_TOKEN_MARKER}")
        );

        // #9639: Long non-live hex runs remain borrowed byte-identical.
        let benign = "d".repeat(200);
        assert!(matches!(
            redact_session_tokens_exhaustive(&benign),
            Cow::Borrowed(text) if text == benign
        ));

        untrack_live_verifier(&v1);
        untrack_live_verifier(&v2);
    }

    // #9642: Verify `redact_session_tokens_in_json_exhaustive` catches bearers inside >80-char
    // #9642: hex runs in nested JSON values and object keys while leaving benign JSON unchanged.
    #[test]
    fn exhaustive_json_redaction_catches_long_hex_runs_in_keys_and_values() {
        let v1 = live(FAKE);
        let pad_a = "a".repeat(32);
        let pad_b = "b".repeat(32);
        let embedded = format!("{pad_a}{FAKE}{pad_b}");
        let expected = format!("{pad_a}{SESSION_TOKEN_MARKER}{pad_b}");
        let input = json!({
            embedded.clone(): {
                "nested": [embedded, NOT_LIVE]
            }
        });
        let redacted =
            redact_session_tokens_in_json_exhaustive(&input).expect("embedded bearer redacted");
        assert_eq!(
            redacted,
            json!({
                expected.clone(): {
                    "nested": [expected, NOT_LIVE]
                }
            })
        );
        assert!(redact_session_tokens_in_json_exhaustive(&json!({"ok": NOT_LIVE})).is_none());
        untrack_live_verifier(&v1);
    }
}
