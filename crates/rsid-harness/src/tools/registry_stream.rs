//! Streaming redaction of npm/Yarn registry auth values (#7427).
//!
//! The Harness exec tools render a process's output through a byte-level
//! head/tail buffer, so a value the whole-text pass
//! ([`redact_registry_credentials`]) would catch can arrive split across reads,
//! or be cut by the head/tail omission marker away from its key. This type
//! redacts the stream as it arrives, before any cut, the way
//! [`StreamSecretRedactor`](super::secret_stream::StreamSecretRedactor) does for
//! the transport bearer (#6079, #6205).
//!
//! Every registry pattern lives inside one line, and a value never contains
//! whitespace. So complete lines are redacted as they arrive, together with the
//! already-emitted start of their line as context. Of an incomplete line, only
//! a part that holds a registry key word (or could still become one) is held;
//! anything else is emitted at once, so a prompt or a progress line stays
//! visible while a process runs. A held line longer than
//! [`MAX_HELD_LINE_BYTES`] is cut at a blank before its trailing word and any
//! key or separator words leading up to it, so no key is separated from its
//! value; with no such blank it is held up to [`MAX_HELD_BYTES`].
//!
//! Limit: only a whitespace-free run longer than [`MAX_HELD_BYTES`] (no
//! registry credential is that long) is cut inside, and only its continuation
//! past the cut is shown.
//!
//! #7428: the same pass replaces every line of a credential file that a search
//! prints under its path (`./.netrc:1:...`), and every line under a credential
//! file heading (`rg` on a terminal). The heading group is carried from one
//! read to the next ([`CredentialLineState`]), and while it lasts every
//! incomplete line is held, since a line under a heading names no file. A
//! credential file line cut at the held-line bound is shown as the marker, and
//! the rest of it is dropped. #7585: a line with terminal colour escapes holds
//! the escape byte, so it is held until complete and matched without them.

use super::secret_stream::StreamSecretRedactor;
use rsi_common::credential_file_guard::{
    may_hold_registry_credentials, redact_registry_credentials_in_stream,
};
use rsi_common::credential_file_lines::CredentialLineState;

/// A held incomplete line longer than this is cut at a safe blank.
pub const MAX_HELD_LINE_BYTES: usize = 8 * 1024;

/// A held line with no safe blank is held up to this many bytes, then cut.
pub const MAX_HELD_BYTES: usize = 64 * 1024;

/// The already-emitted start of the current line kept as context, at most.
const MAX_CONTEXT_BYTES: usize = 4 * 1024;

/// Stands for the dropped start of a line whose context was shortened, so the
/// patterns' line-start anchors do not match where the line did not start.
const CONTEXT_SENTINEL: char = '\u{1}';

/// More than the longest key word the registry hint matches (`npmpassword`).
const HINT_OVERLAP_CHARS: usize = 16;

/// Redacts npm/Yarn registry auth values from a chunked byte stream, however
/// the chunks split them. Output with no registry key word passes through
/// byte-identical. Neither held bytes nor context appear in `Debug` output.
#[derive(Clone, Default)]
pub struct RegistryStreamRedactor {
    /// Bytes of the current line not yet emitted: a part that may hold a
    /// registry value, or an incomplete UTF-8 sequence.
    pending: Vec<u8>,
    /// The already-emitted part of the current line, which holds no registry
    /// key word. Runs of blanks are collapsed (a tab kept as a tab), which no
    /// pattern can tell apart, and it is shortened to its end past
    /// [`MAX_CONTEXT_BYTES`].
    context: String,
    /// `context` no longer starts at the start of its line.
    context_cut: bool,
    /// #7428: the credential file heading group this stream is in, and
    /// whether a cut line was redacted whole.
    lines: CredentialLineState,
    /// The rest of the current line follows a credential file line that was
    /// cut and redacted whole: it is dropped up to its newline.
    dropping_line: bool,
}

impl std::fmt::Debug for RegistryStreamRedactor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RegistryStreamRedactor")
            .field("pending_len", &self.pending.len())
            .field("context_len", &self.context.len())
            .finish()
    }
}

impl RegistryStreamRedactor {
    /// Feed the next chunk and return the bytes that are now safe to emit.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
        let mut input = std::mem::take(&mut self.pending);
        input.extend_from_slice(chunk);
        let mut out = Vec::with_capacity(input.len());
        if self.dropping_line {
            let Some(newline) = input.iter().position(|&byte| byte == b'\n') else {
                return out;
            };
            self.dropping_line = false;
            out.push(b'\n');
            input.drain(..=newline);
        }
        match input.iter().rposition(|&byte| byte == b'\n') {
            Some(newline) => {
                let (complete, rest) = input.split_at(newline + 1);
                let context = self.take_line_context();
                emit_with_context(&context, complete, &mut out, &mut self.lines);
                self.take_partial(rest, &mut out);
            }
            None => self.take_partial(&input, &mut out),
        }
        out
    }

    /// The stream ended: the held part is the last line.
    pub fn finish(&mut self) -> Vec<u8> {
        let pending = std::mem::take(&mut self.pending);
        let context = self.take_line_context();
        let mut out = Vec::with_capacity(pending.len());
        if !std::mem::take(&mut self.dropping_line) {
            emit_with_context(&context, &pending, &mut out, &mut self.lines);
        }
        self.lines.clear_rest_of_line();
        out
    }

    /// Whether any bytes are held.
    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// What `push(more)` then [`finish`](Self::finish) would emit, without
    /// changing this redactor: a renderer that must show a settled view while
    /// a reader is still open uses it.
    pub fn settled_after(&self, more: &[u8]) -> Vec<u8> {
        let mut view = self.clone();
        let mut out = view.push(more);
        out.extend(view.finish());
        out
    }

    /// The context for the rest of the current line, and a fresh line after.
    fn take_line_context(&mut self) -> String {
        let context = self.context_input();
        self.context.clear();
        self.context_cut = false;
        context
    }

    fn context_input(&self) -> String {
        if self.context_cut {
            format!("{CONTEXT_SENTINEL}{}", self.context)
        } else {
            self.context.clone()
        }
    }

    /// Handle the incomplete last line `rest`: emit what cannot hold a value,
    /// hold the rest.
    fn take_partial(&mut self, rest: &[u8], out: &mut Vec<u8>) {
        let body_len = incomplete_utf8_start(rest);
        let body = &rest[..body_len];
        if body.is_empty() {
            self.pending = rest.to_vec();
            return;
        }
        let text = String::from_utf8_lossy(body);
        if !self.may_hold_after_context(&text) {
            out.extend_from_slice(body);
            self.append_context(&text);
            self.pending = rest[body_len..].to_vec();
            return;
        }
        if body.len() <= MAX_HELD_LINE_BYTES {
            self.pending = rest.to_vec();
            return;
        }
        let (cut, context_from) = match safe_cut(body) {
            Some(cut) => (cut, Some(previous_word_start(body, cut))),
            None if body.len() <= MAX_HELD_BYTES => {
                self.pending = rest.to_vec();
                return;
            }
            None => (forced_cut(body), None),
        };
        let context = self.context_input();
        emit_with_context(&context, &body[..cut], out, &mut self.lines);
        if self.lines.rest_of_line_redacted() {
            // #7428: a credential file line was redacted whole; the rest of
            // it (`rest` holds no newline), held or still to come, is never
            // shown.
            self.lines.clear_rest_of_line();
            self.context.clear();
            self.context_cut = false;
            self.dropping_line = true;
            return;
        }
        // The emitted part may hold a key word, so it cannot be context. Keep
        // only the word before the cut and its blanks, which by `safe_cut`
        // holds none, so a key at the cut still sees its lead.
        self.context.clear();
        self.context_cut = true;
        if let Some(start) = context_from {
            self.append_context(&String::from_utf8_lossy(&body[start..cut]));
        }
        self.pending = rest[cut..].to_vec();
    }

    /// Whether `text`, following the context, may hold a registry key word.
    fn may_hold_after_context(&self, text: &str) -> bool {
        // #7428: a line under a credential file heading names no file.
        if self.lines.in_credential_block() || may_hold_registry_credentials(text) {
            return true;
        }
        // A key word may begin in the context and end in `text`.
        let context_tail = char_suffix(&self.context, HINT_OVERLAP_CHARS);
        let text_head = char_prefix(text, HINT_OVERLAP_CHARS);
        !context_tail.is_empty()
            && may_hold_registry_credentials(&format!("{context_tail}{text_head}"))
    }

    fn append_context(&mut self, text: &str) {
        for character in text.chars() {
            if character == ' ' || character == '\t' {
                match self.context.chars().last() {
                    Some('\t') => {}
                    Some(' ') => {
                        if character == '\t' {
                            self.context.pop();
                            self.context.push('\t');
                        }
                    }
                    _ => self.context.push(character),
                }
            } else {
                self.context.push(character);
            }
        }
        if self.context.len() > MAX_CONTEXT_BYTES {
            let mut drop = self.context.len() - MAX_CONTEXT_BYTES / 2;
            while !self.context.is_char_boundary(drop) {
                drop += 1;
            }
            self.context.drain(..drop);
            self.context_cut = true;
        }
    }
}

/// The Harness exec stream redaction (#7427): the session's transport bearer
/// pass ([`StreamSecretRedactor`], #6079) when the launch has one, then the
/// registry pass, both before any head/tail cut.
#[derive(Debug, Default)]
pub struct ExecStreamRedactor {
    bearer: Option<StreamSecretRedactor>,
    registry: RegistryStreamRedactor,
}

impl ExecStreamRedactor {
    /// A redactor for `secret` (the session bearer, if any) and every
    /// registry value.
    pub fn new(secret: Option<&str>) -> Self {
        Self {
            bearer: secret.and_then(StreamSecretRedactor::new),
            registry: RegistryStreamRedactor::default(),
        }
    }

    /// Feed the next chunk and return the bytes that are now safe to emit.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
        match self.bearer.as_mut() {
            Some(bearer) => {
                let bearer_safe = bearer.push(chunk);
                self.registry.push(&bearer_safe)
            }
            None => self.registry.push(chunk),
        }
    }

    /// The stream ended: a held bearer prefix of 8 or more bytes is emitted
    /// as the marker (#6205), a shorter one unchanged, and a held line that
    /// may hold a registry value is emitted redacted.
    pub fn finish(&mut self) -> Vec<u8> {
        let held = self
            .bearer
            .as_mut()
            .map(StreamSecretRedactor::finish)
            .unwrap_or_default();
        let mut settled = self.registry.push(&held);
        settled.extend(self.registry.finish());
        settled
    }

    /// What [`finish`](Self::finish) would emit, without changing this
    /// redactor; `None` when nothing is held.
    pub fn settled_pending(&self) -> Option<Vec<u8>> {
        let held = self
            .bearer
            .as_ref()
            .map(StreamSecretRedactor::settled_pending)
            .unwrap_or_default();
        (!held.is_empty() || self.registry.has_pending())
            .then(|| self.registry.settled_after(&held))
    }
}

/// Emit `bytes` redacted as they read after `context` (which holds no key
/// word, so every redacted value lies in `bytes`). Bytes with nothing to
/// redact are emitted unchanged.
fn emit_with_context(
    context: &str,
    bytes: &[u8],
    out: &mut Vec<u8>,
    lines: &mut CredentialLineState,
) {
    if bytes.is_empty() {
        return;
    }
    let text = String::from_utf8_lossy(bytes);
    let context_tail = char_suffix(context, HINT_OVERLAP_CHARS);
    let straddles = !context_tail.is_empty()
        && may_hold_registry_credentials(&format!(
            "{context_tail}{}",
            char_prefix(&text, HINT_OVERLAP_CHARS)
        ));
    if !straddles && !lines.in_credential_block() && !may_hold_registry_credentials(&text) {
        lines.clear_rest_of_line();
        out.extend_from_slice(bytes);
        return;
    }
    let joined = format!("{context}{text}");
    let before = *lines;
    match redact_registry_credentials_in_stream(&joined, lines) {
        std::borrow::Cow::Borrowed(_) => out.extend_from_slice(bytes),
        std::borrow::Cow::Owned(redacted) => match redacted.strip_prefix(context) {
            Some(rest) => out.extend_from_slice(rest.as_bytes()),
            // Not reached: the context holds no key word, so no value in it
            // is replaced. Redact the bytes alone rather than show them.
            None => {
                *lines = before;
                out.extend_from_slice(
                    redact_registry_credentials_in_stream(&text, lines).as_bytes(),
                );
            }
        },
    }
}

/// The length of `bytes` without a trailing incomplete UTF-8 sequence, which
/// is held until its last bytes arrive (a key word may be spelt with a
/// multi-byte character the patterns fold, such as U+017F for `s`).
fn incomplete_utf8_start(bytes: &[u8]) -> usize {
    let len = bytes.len();
    for back in 1..=len.min(3) {
        let byte = bytes[len - back];
        if byte & 0xC0 == 0x80 {
            continue;
        }
        let needed = match byte {
            0xF0.. => 4,
            0xE0.. => 3,
            0xC0.. => 2,
            _ => 1,
        };
        return if needed > back { len - back } else { len };
    }
    len
}

/// A word: a maximal run of non-ASCII-whitespace bytes. A registry value
/// never holds whitespace, so a word boundary never splits one.
fn word_start(bytes: &[u8], end: usize) -> usize {
    bytes[..end]
        .iter()
        .rposition(u8::is_ascii_whitespace)
        .map_or(0, |blank| blank + 1)
}

/// The start of the word before `cut`, or `cut` minus its blanks if none.
fn previous_word_start(bytes: &[u8], cut: usize) -> usize {
    let mut end = cut;
    while end > 0 && bytes[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    if end == 0 { 0 } else { word_start(bytes, end) }
}

/// A word that may be part of a key lead: it holds a key word, or only
/// separator and quote characters (`=`, `:`, `"`, `'`, `\`).
fn is_lead_word(word: &[u8]) -> bool {
    let text = String::from_utf8_lossy(word);
    may_hold_registry_credentials(&text)
        || text
            .chars()
            .all(|character| matches!(character, '=' | ':' | '"' | '\'' | '\\'))
}

/// Where a held line may be cut: before its trailing word (which may still
/// grow), and before every lead word directly preceding it, so the word just
/// before the cut is not a key lead and no value after the cut belongs to a
/// key before it. `None` when that leaves nothing to emit.
fn safe_cut(body: &[u8]) -> Option<usize> {
    let mut cut = if body.last().is_some_and(u8::is_ascii_whitespace) {
        body.len()
    } else {
        word_start(body, body.len())
    };
    loop {
        let mut end = cut;
        while end > 0 && body[end - 1].is_ascii_whitespace() {
            end -= 1;
        }
        if end == 0 {
            return (cut > 0).then_some(cut);
        }
        let start = word_start(body, end);
        if !is_lead_word(&body[start..end]) {
            return Some(cut);
        }
        cut = start;
    }
}

/// The cut for a line with no safe blank: keep the last half of the held
/// line bound, on a character boundary.
fn forced_cut(body: &[u8]) -> usize {
    let mut cut = body.len().saturating_sub(MAX_HELD_LINE_BYTES / 2);
    while cut > 0 && body[cut] & 0xC0 == 0x80 {
        cut -= 1;
    }
    cut
}

fn char_suffix(text: &str, chars: usize) -> &str {
    let start = text
        .char_indices()
        .rev()
        .nth(chars.saturating_sub(1))
        .map_or(0, |(index, _)| index);
    &text[start..]
}

fn char_prefix(text: &str, chars: usize) -> &str {
    let end = text
        .char_indices()
        .nth(chars)
        .map_or(text.len(), |(index, _)| index);
    &text[..end]
}

#[cfg(test)]
#[path = "registry_stream_tests.rs"]
mod tests;
