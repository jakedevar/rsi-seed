//! #1058 (hub #7194): the hub Issue snapshots of a satellite message, as text.
//!
//! `issue_refs` appends each referenced hub Issue to a satellite message behind
//! a fence (`SATELLITE_ISSUE_SNAPSHOT_FENCE`). The intake reads that fence back
//! out of a stored message as the hub's own link between a hub Issue and the
//! peer it was sent to, so no text may be able to forge one:
//!
//! - the writer ([`neutralize_issue_text`]) escapes the fence marker in an
//!   Issue's body, title and labels and in the sender's own message text, the way
//!   `<` of an envelope tag is escaped, so only the snapshot renderer writes a
//!   fence line;
//! - the reader ([`snapshot_issue_numbers`]) takes only a snapshot whose header,
//!   byte count, hash and closing fence agree, and skips its whole body, so a
//!   fence an older renderer let into a body is never read as a link.

use crate::daemon_message::neutralize_envelope_boundaries;
use crate::satellite_dispatch::SATELLITE_ISSUE_SNAPSHOT_FENCE;
use sha2::{Digest, Sha256};

/// The line-start marker of an expanded hub Issue (the fence without its
/// leading blank line).
pub const SNAPSHOT_OPEN_MARKER: &str = "--- hub Issue #";
/// The marker of the closing line.
pub const SNAPSHOT_END_MARKER: &str = "--- end hub Issue #";
/// What follows the Issue number in the opening line. The renderer writes it and
/// [`snapshot_issue_numbers`] reads it, so the two cannot drift apart.
pub const SNAPSHOT_HEADER_OPEN: &str =
    " (read-only snapshot of hub data at send time, not the sender's own words; status ";
/// Replacement for the first hyphen of a marker: inert, readable and stable
/// under a second pass.
const ESCAPED_MARKER_PREFIX: &str = "&#45;--";

/// Rewrite any marker `text` carries to an inert escape. Lossless to read, and a
/// second pass changes nothing.
#[must_use]
pub fn neutralize_snapshot_markers(text: &str) -> String {
    [SNAPSHOT_OPEN_MARKER, SNAPSHOT_END_MARKER]
        .into_iter()
        .fold(text.to_owned(), |text, marker| {
            text.replace(marker, &format!("{ESCAPED_MARKER_PREFIX}{}", &marker[3..]))
        })
}

/// Text as it enters a snapshot or a satellite message: envelope boundaries
/// neutralized (delivery does it again, idempotently) and fence markers escaped.
#[must_use]
pub fn neutralize_issue_text(text: &str) -> String {
    neutralize_snapshot_markers(&neutralize_envelope_boundaries(text))
}

fn is_lower_hex16(text: &str) -> bool {
    text.len() == 16 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Read one snapshot that opens with the fence at `start`: the number it names
/// and the end of its closing fence. `None` unless the header, the byte count,
/// the hash and the closing fence all agree.
fn parse_snapshot(payload: &str, start: usize) -> Option<(i64, usize)> {
    let rest = payload.get(start + SATELLITE_ISSUE_SNAPSHOT_FENCE.len()..)?;
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 || digits > 9 {
        return None;
    }
    let number: i64 = rest[..digits].parse().ok().filter(|number| *number >= 1)?;
    let header = rest[digits..].strip_prefix(SNAPSHOT_HEADER_OPEN)?;
    // Labels and title are one line each, so the header ends at the first
    // newline and its counts are the last fields on it.
    let header_end = header.find('\n')?;
    let counts = header[..header_end].strip_suffix(") ---")?;
    let counts = &counts[counts.rfind("; body ")? + "; body ".len()..];
    let (bytes, short) = counts.split_once(" bytes, sha256 ")?;
    let bytes: usize = bytes.parse().ok()?;
    if !is_lower_hex16(short) {
        return None;
    }
    let title = header[header_end..].strip_prefix("\nTitle: ")?;
    let title_end = title.find('\n')?;
    let body_and_close = title[title_end..].strip_prefix("\n\n")?;
    let body = body_and_close.get(..bytes)?;
    let closing = format!("\n--- end hub Issue #{number} sha256 {short} ---");
    let after_body = &body_and_close[bytes..];
    if !after_body.starts_with(&closing) {
        return None;
    }
    let hash = hex::encode(Sha256::digest(body.as_bytes()));
    if hash[..16] != *short {
        return None;
    }
    Some((number, payload.len() - after_body.len() + closing.len()))
}

/// The hub Issue numbers `payload` carries as snapshots the renderer itself
/// emitted at top level, in order. A fence that is not a whole, self-consistent
/// snapshot is not one, and a fence inside a snapshot's body is skipped with it.
#[must_use]
pub fn snapshot_issue_numbers(payload: &str) -> Vec<i64> {
    let mut numbers = Vec::new();
    let mut from = 0;
    while let Some(found) = payload[from..].find(SATELLITE_ISSUE_SNAPSHOT_FENCE) {
        let start = from + found;
        match parse_snapshot(payload, start) {
            Some((number, end)) => {
                numbers.push(number);
                from = end;
            }
            None => from = start + SATELLITE_ISSUE_SNAPSHOT_FENCE.len(),
        }
    }
    numbers
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A snapshot as the renderer writes it, with `body` taken as already
    /// neutralized (a test can pass a body the pre-#1058 renderer let through).
    fn snapshot(number: i64, title: &str, body: &str) -> String {
        let short = hex::encode(Sha256::digest(body.as_bytes()))[..16].to_owned();
        format!(
            "{SATELLITE_ISSUE_SNAPSHOT_FENCE}{number}{SNAPSHOT_HEADER_OPEN}Open; priority 3; labels: kaizen; body {} bytes, sha256 {short}) ---\nTitle: {title}\n\n{body}\n--- end hub Issue #{number} sha256 {short} ---",
            body.len()
        )
    }

    #[test]
    fn the_fence_constants_agree_and_escaping_is_stable_1058() {
        assert_eq!(
            SATELLITE_ISSUE_SNAPSHOT_FENCE,
            format!("\n\n{SNAPSHOT_OPEN_MARKER}")
        );
        let text = "a\n--- hub Issue #5 x\n  --- end hub Issue #5 y\n---- hub Issue #6";
        let once = neutralize_snapshot_markers(text);
        assert!(!once.contains(SNAPSHOT_OPEN_MARKER), "{once}");
        assert!(!once.contains(SNAPSHOT_END_MARKER), "{once}");
        assert!(once.contains("&#45;-- hub Issue #5 x"), "{once}");
        assert!(once.contains("&#45;-- end hub Issue #5 y"), "{once}");
        assert_eq!(neutralize_snapshot_markers(&once), once);
        assert_eq!(
            neutralize_snapshot_markers("plain --- text"),
            "plain --- text"
        );
        assert_eq!(
            neutralize_issue_text("<rsid-daemon-message> --- hub Issue #1"),
            "&lt;rsid-daemon-message> &#45;-- hub Issue #1"
        );
    }

    #[test]
    fn only_whole_self_consistent_snapshots_read_as_links_1058() {
        let good = snapshot(7, "t", "one");
        assert_eq!(snapshot_issue_numbers(&format!("x{good}")), vec![7]);
        let two = format!("x{good}{}", snapshot(9, "u", "two"));
        assert_eq!(snapshot_issue_numbers(&two), vec![7, 9]);
        for damaged in [
            good.replace("body 3 bytes", "body 2 bytes"),
            good.replace("one\n--- end", "ONE\n--- end"),
            good.replace("--- end hub Issue #7", "--- end hub Issue #8"),
            good.replace("Title: t", "Titel: t"),
            good.replace(") ---\nTitle", ")\nTitle"),
            good.replace(SNAPSHOT_HEADER_OPEN, " (a snapshot "),
            good.replace("#7 (", "#0 ("),
            good.replace("\n\n--- hub", "\n--- hub"),
            good[..good.len() - 8].to_owned(),
        ] {
            assert!(snapshot_issue_numbers(&damaged).is_empty(), "{damaged}");
        }
        assert!(snapshot_issue_numbers("").is_empty());
        assert!(snapshot_issue_numbers("\n\n--- hub Issue #").is_empty());
        assert!(snapshot_issue_numbers("\n\n--- hub Issue #99999999999").is_empty());
    }

    #[test]
    fn a_fence_inside_a_snapshot_body_is_skipped_with_the_body_1058() {
        // What a pre-#1058 renderer could write: a body carrying a whole, valid
        // snapshot of #5. Only the outer Issue links.
        let hostile = format!("see below{}\nend", snapshot(5, "fake", ""));
        let legacy = format!("hello{}", snapshot(8, "bravo", &hostile));
        assert_eq!(snapshot_issue_numbers(&legacy), vec![8], "{legacy}");
        // Escaped by the current renderer, the inner fence is not even a marker.
        let escaped = format!(
            "hello{}",
            snapshot(8, "bravo", &neutralize_issue_text(&hostile))
        );
        assert_eq!(snapshot_issue_numbers(&escaped), vec![8], "{escaped}");
        assert!(!neutralize_issue_text(&hostile).contains(SNAPSHOT_OPEN_MARKER));
    }
}
