//! Streaming redaction of one transient secret from a byte stream (#6079).
//!
//! A bounded renderer (the exec head/tail buffer) cuts a stream at byte
//! offsets, so a secret that straddles a cut survives as two fragments that an
//! exact-match pass on the rendered text cannot see. Redacting the stream as it
//! arrives, before any cut, closes that: the bounded renderer only ever holds
//! the marker. Memory stays bounded: at most `secret.len() - 1` bytes are held
//! back between chunks, and only while they could still begin the secret.
//!
//! A stream can also end, or turn away, partway through the secret (`head -c
//! 40`, `${TOKEN:0:40}`, a writer killed mid-print). A dangling prefix of at
//! least [`MIN_FRAGMENT_BYTES`] is redacted too (#6205), so no rendering keeps
//! a truncated secret that long. Shorter prefixes pass unchanged: eight hex
//! bytes are the floor below which a match is likely chance, not the secret.

/// The text that replaces each whole occurrence of the secret.
pub const REDACTED_MARKER: &str = "[REDACTED]";

/// A run of at least this many bytes that is a prefix of the secret, but not
/// the whole secret, is redacted as a truncated secret (#6205).
pub const MIN_FRAGMENT_BYTES: usize = 8;

/// Replaces whole occurrences of one secret, and any truncated prefix of it of
/// at least [`MIN_FRAGMENT_BYTES`], in a chunked byte stream, however the
/// chunks split it.
///
/// The secret never appears in `Debug` output.
pub struct StreamSecretRedactor {
    secret: Vec<u8>,
    /// Trailing bytes of the stream so far that are a proper prefix of the
    /// secret: they are not emitted until the next bytes decide them.
    pending: Vec<u8>,
}

impl std::fmt::Debug for StreamSecretRedactor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StreamSecretRedactor")
            .field("secret_len", &self.secret.len())
            .field("pending_len", &self.pending.len())
            .finish()
    }
}

impl StreamSecretRedactor {
    /// A redactor for `secret`; `None` for an empty secret (nothing to redact).
    pub fn new(secret: &str) -> Option<Self> {
        (!secret.is_empty()).then(|| Self {
            secret: secret.as_bytes().to_vec(),
            pending: Vec::new(),
        })
    }

    /// Feed the next chunk and return the bytes that are now safe to emit:
    /// every whole occurrence, and every ruled-out prefix of at least
    /// [`MIN_FRAGMENT_BYTES`], replaced by [`REDACTED_MARKER`], with any tail
    /// that may still begin the secret held back.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
        let mut input = std::mem::take(&mut self.pending);
        input.extend_from_slice(chunk);
        let secret = self.secret.as_slice();
        let mut out = Vec::with_capacity(input.len());
        let mut start = 0;
        let mut index = 0;
        while index + secret.len() <= input.len() {
            if input[index..].starts_with(secret) {
                emit_unmatched(secret, &input[start..index], &mut out);
                out.extend_from_slice(REDACTED_MARKER.as_bytes());
                index += secret.len();
                start = index;
            } else {
                index += 1;
            }
        }
        let rest = &input[start..];
        // The longest suffix of the unmatched rest that is a proper prefix of
        // the secret. No whole occurrence can start before it and end later.
        let longest = rest.len().min(secret.len() - 1);
        let held = (1..=longest)
            .rev()
            .find(|&len| rest.ends_with(&secret[..len]))
            .unwrap_or(0);
        emit_unmatched(secret, &rest[..rest.len() - held], &mut out);
        self.pending = rest[rest.len() - held..].to_vec();
        out
    }

    /// The stream ended: held bytes can no longer complete the secret. A held
    /// prefix of at least [`MIN_FRAGMENT_BYTES`] is a truncated secret (`head
    /// -c`, a killed writer) and becomes the marker (#6205); a shorter one is
    /// released unchanged.
    pub fn finish(&mut self) -> Vec<u8> {
        let settled = self.settled_pending();
        self.pending.clear();
        settled
    }

    /// What [`finish`](Self::finish) would emit now, without ending the
    /// stream: a renderer that must show a settled view while a reader is
    /// still open (an exited command whose pipe a stray child holds) uses it,
    /// and a later byte can still complete or rule out the held prefix.
    pub fn settled_pending(&self) -> Vec<u8> {
        if self.pending.len() >= MIN_FRAGMENT_BYTES {
            REDACTED_MARKER.as_bytes().to_vec()
        } else {
            self.pending.clone()
        }
    }
}

/// Redact `secret` from a whole text: the one-chunk stream, so a whole result
/// gets the same rules as a streamed one. A secret cut inside a multi-byte
/// character can leave a partial character, rendered lossily; transport
/// bearers are ASCII.
pub fn redact_secret_text(text: &str, secret: &str) -> String {
    let Some(mut redactor) = StreamSecretRedactor::new(secret) else {
        return text.to_owned();
    };
    let mut out = redactor.push(text.as_bytes());
    out.extend(redactor.finish());
    String::from_utf8(out)
        .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned())
}

/// Bytes that hold no whole occurrence of the secret and are now final: every
/// maximal run that is a prefix of the secret at least [`MIN_FRAGMENT_BYTES`]
/// long (a truncated secret the stream ruled out, `${TOKEN:0:40}` then a
/// newline) becomes one marker; everything else passes unchanged.
fn emit_unmatched(secret: &[u8], bytes: &[u8], out: &mut Vec<u8>) {
    let mut emitted = 0;
    let mut span: Option<(usize, usize)> = None;
    for start in 0..bytes.len() {
        if bytes[start] != secret[0] {
            continue;
        }
        let matched = bytes[start..]
            .iter()
            .zip(secret)
            .take_while(|(seen, expected)| seen == expected)
            .count();
        if matched < MIN_FRAGMENT_BYTES {
            continue;
        }
        let end = start + matched;
        span = match span {
            // Overlapping runs (a secret whose prefix recurs in itself) merge,
            // so no tail of the earlier run is shown.
            Some((open, close)) if start < close => Some((open, close.max(end))),
            Some((open, close)) => {
                out.extend_from_slice(&bytes[emitted..open]);
                out.extend_from_slice(REDACTED_MARKER.as_bytes());
                emitted = close;
                Some((start, end))
            }
            None => Some((start, end)),
        };
    }
    if let Some((open, close)) = span {
        out.extend_from_slice(&bytes[emitted..open]);
        out.extend_from_slice(REDACTED_MARKER.as_bytes());
        emitted = close;
    }
    out.extend_from_slice(&bytes[emitted..]);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A synthetic, non-credential bearer assembled from parts.
    fn synthetic_secret() -> String {
        ["5e1f", "c0de", "0000", "feed"].concat().repeat(4)
    }

    fn run(secret: &str, chunks: &[&[u8]]) -> Vec<u8> {
        let mut redactor = StreamSecretRedactor::new(secret).unwrap();
        let mut out = Vec::new();
        for chunk in chunks {
            out.extend(redactor.push(chunk));
        }
        out.extend(redactor.finish());
        out
    }

    #[test]
    fn whole_secret_split_at_every_offset_is_redacted() {
        let secret = synthetic_secret();
        let stream = format!("before {secret} middle {secret} after").into_bytes();
        let expected = b"before [REDACTED] middle [REDACTED] after".to_vec();
        for cut in 0..=stream.len() {
            let (left, right) = stream.split_at(cut);
            assert!(run(&secret, &[left, right]) == expected, "cut at {cut}");
        }
        let bytes: Vec<&[u8]> = stream.chunks(1).collect();
        assert!(run(&secret, &bytes) == expected);
    }

    #[test]
    fn unmatched_short_prefix_is_released_and_ordinary_bytes_pass_through() {
        let secret = synthetic_secret();
        let partial = &secret[..MIN_FRAGMENT_BYTES - 1];
        let mut redactor = StreamSecretRedactor::new(&secret).unwrap();
        assert!(redactor.push(b"plain ").as_slice() == b"plain ");
        // A trailing secret prefix is held while it could still complete...
        assert!(redactor.push(partial.as_bytes()).is_empty());
        // ...and a short one is released unchanged once the next byte rules
        // it out, or the stream ends.
        assert!(redactor.push(b"!").as_slice() == format!("{partial}!").as_bytes());
        assert!(redactor.push(partial.as_bytes()).is_empty());
        assert!(redactor.finish().as_slice() == partial.as_bytes());

        let ordinary = "αβγ ordinary output\n0123456789abcdef\n".as_bytes();
        assert!(run(&secret, &[ordinary]).as_slice() == ordinary);
    }

    /// #6205 F1: a stream that ends, or turns away, after the first 8, 20 or
    /// 63 bytes of the secret keeps the marker and no fragment; 7 bytes are
    /// below the floor and pass unchanged. Every chunking is checked.
    #[test]
    fn truncated_secret_prefix_becomes_the_marker() {
        let secret = synthetic_secret();
        for matching in [7, 8, 20, 63] {
            let partial = &secret[..matching];
            let shown = if matching >= MIN_FRAGMENT_BYTES {
                REDACTED_MARKER
            } else {
                partial
            };
            for (tail, case) in [("", "end of stream"), ("\nnext", "diverging byte")] {
                let stream = format!("token={partial}{tail}").into_bytes();
                let expected = format!("token={shown}{tail}").into_bytes();
                for chunk in [1, 3, 8, 64, 4096] {
                    let chunks: Vec<&[u8]> = stream.chunks(chunk).collect();
                    assert!(
                        run(&secret, &chunks) == expected,
                        "{matching} matching bytes, {case}, chunk {chunk}"
                    );
                }
            }
        }
        // Two truncated prefixes and a whole secret on one line.
        let stream = format!(
            "{} {} {secret} {}",
            &secret[..8],
            &secret[..40],
            &secret[..5]
        );
        assert!(
            run(&secret, &[stream.as_bytes()]).as_slice()
                == format!("[REDACTED] [REDACTED] [REDACTED] {}", &secret[..5]).as_bytes()
        );
    }

    #[test]
    fn whole_text_redaction_masks_truncated_prefixes() {
        let secret = synthetic_secret();
        let text = format!("α {} β {secret}\n{}", &secret[..30], &secret[..7]);
        assert!(
            redact_secret_text(&text, &secret)
                == format!("α [REDACTED] β [REDACTED]\n{}", &secret[..7])
        );
        assert!(redact_secret_text("plain α", &secret) == "plain α");
        assert!(redact_secret_text("x", "") == "x");
    }

    #[test]
    fn settled_pending_masks_without_ending_the_stream() {
        let secret = synthetic_secret();
        let mut redactor = StreamSecretRedactor::new(&secret).unwrap();
        assert!(redactor.push(&secret.as_bytes()[..30]).is_empty());
        assert!(redactor.settled_pending().as_slice() == REDACTED_MARKER.as_bytes());
        // The held prefix still completes into one whole-secret marker.
        assert!(redactor.push(&secret.as_bytes()[30..]).as_slice() == REDACTED_MARKER.as_bytes());
        assert!(redactor.settled_pending().is_empty());
        assert!(redactor.push(&secret.as_bytes()[..3]).is_empty());
        assert!(redactor.settled_pending().as_slice() == &secret.as_bytes()[..3]);
    }

    #[test]
    fn overlapping_prefix_restarts_are_found() {
        // A secret whose prefix repeats inside itself.
        let secret = ["aa", "ab"].concat();
        assert!(run(&secret, &[b"aaa", b"ab-aaab"]).as_slice() == b"a[REDACTED]-[REDACTED]");
        assert!(StreamSecretRedactor::new("").is_none());
    }

    #[test]
    fn debug_never_prints_the_secret() {
        let secret = synthetic_secret();
        let mut redactor = StreamSecretRedactor::new(&secret).unwrap();
        let _ = redactor.push(&secret.as_bytes()[..30]);
        let debug = format!("{redactor:?}");
        assert!(!debug.contains(&secret[..8]), "debug exposed the secret");
    }
}
