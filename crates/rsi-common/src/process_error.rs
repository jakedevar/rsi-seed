//! #9761: what the daemon stores about a provider's `process_error`, shared by
//! its writer and the clients that read it.

use std::sync::LazyLock;

use regex::{Captures, Regex};

use crate::agent_session_events::provider_diagnostic_metadata;

/// Metadata key of the session stop reason that names a stored error's class.
pub const STOP_REASON_METADATA_KEY: &str = "stop_reason";

/// Escape sequences and control characters, which can sit inside a credential
/// and hide it from a pattern.
static TERMINAL_NOISE: LazyLock<Regex> = LazyLock::new(|| {
    compiled(concat!(
        r"\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)",
        r"|(?:\x1b\[|\x{9b})[0-?]*[ -/]*[@-~]",
        r"|\x1b.",
        r"|[\x00-\x08\x0b-\x1f\x7f-\x{9f}]",
    ))
});
/// A URL: scheme, userinfo, host and path, query and fragment.
static URL: LazyLock<Regex> = LazyLock::new(|| {
    compiled(
        r#"(?i)\b([a-z][a-z0-9+.\-]*://)(?:[^\s/?#"'<>\\]*@)?([^\s?#"'<>\\]*)(?:[?#][^\s"'<>\\]*)?"#,
    )
});
/// An `Authorization` label: the rest of its line is its value.
static AUTHORIZATION: LazyLock<Regex> =
    LazyLock::new(|| compiled(r#"(?i)(authorization(?:(?:\\*["'])?[ \t]*[:=]|\\*["']))[^\r\n]*"#));
/// A label that says its value is secret, then that value: quoted (up to the
/// closing quote, or the end of the line without one) or bare.
static LABELLED: LazyLock<Regex> = LazyLock::new(|| {
    compiled(concat!(
        // The label, its plural or a `_` or `-` suffix: not `Unauthorized`.
        r#"(?i)((?:password|secret|token|key|auth|code)s?(?:[_\-][a-z0-9_\-]*)?)"#,
        r#"(?:((?:\\*["'])?[ \t]*[:=]?[ \t]*\\*["'])([^"'\r\n\\]+)"#,
        r#"|((?:\\*["'])?[ \t]*[:=][ \t]*)([^\s,;&"'\\{}\[\]]+))"#,
    ))
});
/// A `.netrc` password, which only a space separates from its label.
static SPACED_PASSWORD: LazyLock<Regex> = LazyLock::new(|| compiled(r"(?i)\b(password[ \t]+)\S+"));
/// An unbroken run that a key, token or digest can be written in.
static RUN: LazyLock<Regex> = LazyLock::new(|| compiled(r"[A-Za-z0-9_+=.\-]+"));

/// The shortest piece of a run, between `.` and `-`, that marks it as opaque.
/// Model names, UUIDs and versions have shorter pieces.
const OPAQUE_PIECE_MIN: usize = 16;
const REDACTED: &str = "[REDACTED]";

fn compiled(pattern: &str) -> Regex {
    Regex::new(pattern).expect("panic: a fixed redaction pattern compiles")
}

fn opaque(run: &str) -> bool {
    run.split(['.', '-']).any(|piece| {
        piece.len() >= OPAQUE_PIECE_MIN
            && piece.bytes().any(|b| b.is_ascii_alphabetic())
            && piece.bytes().any(|b| b.is_ascii_digit())
    })
}

/// Provider text made safe to store, show and log. Pass the whole text, before
/// any cut: a cut through a credential can leave a part no rule knows.
///
/// Terminal escapes go first, then the existing redactors, then one general
/// rule for what they have no shape for: a URL loses its userinfo, query and
/// fragment, a labelled value goes, and so does any long run of letters and
/// digits. Too much masked is accepted.
#[must_use]
pub fn redact(text: &str) -> String {
    let text = TERMINAL_NOISE.replace_all(text, "");
    let text = crate::session_token_redaction::redact_session_tokens_exhaustive(&text);
    let text = crate::credential_file_guard::redact_registry_credentials(&text);
    let text = crate::credential_redaction::redact_aws_credentials(&text);
    let text = crate::daemon_handoff::redact_multiline_secret_spans(&text);
    let text = crate::daemon_handoff::redact_secrets(&text);
    let text = URL.replace_all(&text, "${1}${2}");
    let text = AUTHORIZATION.replace_all(&text, "${1} [REDACTED]");
    let text = LABELLED.replace_all(&text, |found: &Captures<'_>| {
        let (separator, value) = match (found.get(2), found.get(3)) {
            (Some(separator), Some(value)) => (separator, value),
            _ => (
                found.get(4).expect("panic: one alternative matched"),
                found.get(5).expect("panic: one alternative matched"),
            ),
        };
        // An earlier rule's marker stays as it is.
        let value = if value.as_str().starts_with('[') {
            value.as_str()
        } else {
            REDACTED
        };
        format!("{}{}{value}", &found[1], separator.as_str())
    });
    let text = SPACED_PASSWORD.replace_all(&text, "${1}[REDACTED]");
    RUN.replace_all(&text, |found: &Captures<'_>| {
        if opaque(&found[0]) {
            REDACTED.to_string()
        } else {
            found[0].to_string()
        }
    })
    .into_owned()
}

/// Metadata of the row that keeps one `process_error`.
#[must_use]
pub fn metadata(source: &str, terminal: bool, stop_reason: &str) -> serde_json::Value {
    let mut metadata = provider_diagnostic_metadata(source, terminal);
    metadata["is_error"] = true.into();
    metadata[STOP_REASON_METADATA_KEY] = stop_reason.into();
    metadata
}

#[cfg(test)]
mod tests {
    use super::redact;

    // Every input is made up. They are assembled from parts so that no line of
    // the tree has the shape of a credential.
    fn cases() -> Vec<(&'static str, String, Vec<String>)> {
        let basic = ["dXNlcjpzZWNy", "ZXRwYXNzd29yZA=="].concat();
        let negotiate = ["my-secret", "-token-1234"].concat();
        let userinfo = ["oauth2_secret", "_token_12345"].concat();
        let query = ["my-gemini", "-key-12345678"].concat();
        let google = ["a0AfH6SMB7x9k2", "LmN3pQrStUvWx"].concat();
        let refresh = ["0g9abcdef0123456789", "abcdef0123456789"].concat();
        let hex = "0123456789abcdef".repeat(4);
        let coloured = ["madeupkey", "0123456789abcdef"].concat();
        let pem_line = ["MIIEvQIBADANBgkqhkiG", "9w0BAQEFAASCBKcwggSj"].concat();
        let secret = |text: &str| vec![text.to_string()];
        vec![
            (
                "basic",
                format!("Authorization: Basic {basic}"),
                secret(&basic),
            ),
            (
                "negotiate",
                format!("Authorization: Negotiate {negotiate}"),
                secret(&negotiate),
            ),
            (
                "url userinfo",
                format!("https://{userinfo}@api.example.com/v1"),
                secret(&userinfo),
            ),
            (
                "url query",
                format!("https://x.example.com/m?key={query}"),
                secret(&query),
            ),
            (
                "google access token",
                format!("invalid token ya29.{google}"),
                secret(&google),
            ),
            (
                "google refresh token",
                format!("refresh failed: 1//{refresh}"),
                secret(&refresh),
            ),
            (
                "escaped login file",
                r#"{\"tokens\":{\"access_token\":\"made-up-access\",\"refresh_token\":\"made-up-refresh\"}}"#
                    .to_string(),
                vec!["made-up-access".into(), "made-up-refresh".into()],
            ),
            (
                "unclosed quote",
                r#"{"api_key": "made-up-value"#.to_string(),
                secret("made-up-value"),
            ),
            (
                "netrc",
                "machine api.example.com login someone password made-up-pass".to_string(),
                secret("made-up-pass"),
            ),
            (
                "docker auths",
                r#"{"auths":{"registry.example.com":{"auth":"bWFkZTp1cA=="}}}"#.to_string(),
                secret("bWFkZTp1cA"),
            ),
            (
                "hex token inside hex",
                format!("request fedcba9876543210{hex}fedcba9876543210 refused"),
                secret(&hex[..32]),
            ),
            (
                "colour codes around a key",
                format!("\u{1b}[31msk-proj-{coloured}\u{1b}[0m"),
                secret(&coloured),
            ),
            (
                "colour code inside a key",
                format!("bad sk-proj-madeupkey\u{1b}[1;32m{}", &coloured[9..]),
                secret(&coloured[9..]),
            ),
            (
                "split at 8192 bytes",
                format!("{}{google} end", "no ".repeat(2726)),
                vec![google[..14].to_string(), google[14..].to_string()],
            ),
            (
                "private key",
                format!(
                    "-----BEGIN {0} KEY-----\n{pem_line}\nshortTail==\n-----END {0} KEY-----",
                    "PRIVATE"
                ),
                vec![pem_line.clone(), "shortTail".into()],
            ),
        ]
    }

    #[test]
    fn no_made_up_credential_comes_through() {
        let through: Vec<_> = cases()
            .into_iter()
            .filter(|(_, input, secrets)| {
                let out = redact(input);
                secrets.iter().any(|secret| out.contains(secret.as_str()))
            })
            .map(|(name, _, _)| name)
            .collect();
        assert_eq!(through, Vec::<&str>::new());
    }

    #[test]
    fn real_reasons_stay_readable() {
        for reason in [
            "Error: thread/start: thread/start failed: failed to load configuration: \
             Failed to synchronize managed preferences (code -32600)",
            "The 'gpt-6.3-astra' model is not supported when using Codex with a ChatGPT account.",
            "unexpected status 401 Unauthorized: Missing bearer or basic authentication in header",
            "Not logged in. Please run /login (session c637e97a-e1da-4004-8e2a-ff4b63abfa40, \
             claude-sonnet-4-5-20250929, codex 0.180.0)",
        ] {
            assert_eq!(redact(reason), reason);
        }
    }
}
