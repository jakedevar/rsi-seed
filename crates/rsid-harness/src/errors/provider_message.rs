//! Optional HTTP diagnostics, separate from the closed failure classification.

use rsi_common::daemon_handoff::{redact_multiline_secret_spans, redact_secrets};

/// Redact before truncating, so a cut cannot hide the end of a secret or quote.
/// Long quoted values are treated as echoed prompt data. Unterminated quotes
/// consume the rest of the message; escaped delimiters do not end a span.
pub fn sanitize_provider_message(message: &str) -> String {
    let redacted = redact_secrets(&redact_multiline_secret_spans(message));
    let mut remaining = redacted.as_str();
    let mut out = String::new();
    while let Some((start, quote)) = remaining.char_indices().find(|(i, c)| {
        matches!(c, '"' | '\'' | '`')
                // An apostrophe in a contraction is not an opening quote.
                && !(*c == '\'' && remaining[..*i].ends_with(char::is_alphanumeric))
    }) {
        out.push_str(&remaining[..start]);
        let content = &remaining[start + quote.len_utf8()..];
        let mut escaped = false;
        let end = content.char_indices().find_map(|(i, c)| {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == quote {
                // Apostrophes inside words do not close a single-quoted span.
                if quote == '\''
                    && content[..i].ends_with(char::is_alphanumeric)
                    && content[i + c.len_utf8()..].starts_with(char::is_alphanumeric)
                {
                    return None;
                }
                return Some(i);
            }
            None
        });
        let length = end.unwrap_or(content.len());
        let consumed = start + quote.len_utf8() + length + usize::from(end.is_some());
        if content[..length].chars().count() > 16 {
            out.push_str("<quoted>");
        } else {
            out.push_str(&remaining[start..consumed]);
        }
        remaining = &remaining[consumed..];
    }
    out.push_str(remaining);
    // Keep provider control characters from becoming terminal/log directives.
    let mut out: String = out
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let mut end = out.len().min(512);
    while !out.is_char_boundary(end) {
        end -= 1;
    }
    out.truncate(end);
    out
}

/// Anthropic/OpenAI use error.message; Bedrock uses a top-level message.
/// Do not serialize an arbitrary JSON object (which may contain request data).
pub fn provider_message_from_body(body: &str) -> Option<String> {
    let message = match serde_json::from_str::<serde_json::Value>(body) {
        Ok(value) => value
            .pointer("/error/message")
            .or_else(|| value.get("message"))?
            .as_str()
            .map(sanitize_provider_message)?,
        Err(_) if !body.trim_start().starts_with(['{', '[']) => sanitize_provider_message(body),
        Err(_) => return None,
    };
    (!message.trim().is_empty()).then_some(message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_messages_redact_secrets_before_the_byte_cut() {
        assert_eq!(
            sanitize_provider_message("Rejected Bearer sk-ant-api03-FAKE-CREDENTIAL-FOR-TEST"),
            "Rejected Bearer [REDACTED]"
        );
        assert_eq!(
            sanitize_provider_message("Invalid key sk-proj-FAKE-CREDENTIAL-FOR-TEST"),
            "Invalid key [REDACTED]"
        );
        let prefix = "a".repeat(490);
        assert_eq!(
            sanitize_provider_message(&format!("{prefix} sk-proj-{}", "K".repeat(100))),
            format!("{prefix} [REDACTED]")
        );
    }

    #[test]
    fn provider_messages_strip_prompt_quotes_and_keep_schema_paths() {
        for quote in ['"', '\'', '`'] {
            assert_eq!(
                sanitize_provider_message(&format!(
                    "Rejected prompt {quote}private user prompt copied into the error{quote}: invalid value"
                )),
                "Rejected prompt <quoted>: invalid value"
            );
        }
        assert_eq!(
            sanitize_provider_message(
                "Invalid \"private prompt with \\\"escaped\\\" quotes inside\": rejected"
            ),
            "Invalid <quoted>: rejected"
        );
        assert_eq!(
            sanitize_provider_message("Invalid `unterminated private prompt copied here"),
            "Invalid <quoted>"
        );
        assert_eq!(
            sanitize_provider_message("Can't accept 'private prompt copied into this error'"),
            "Can't accept <quoted>"
        );
        for (message, expected) in [
            (
                "Invalid value 'I don't want anyone to see my private prompt'",
                "Invalid value <quoted>",
            ),
            (
                "Invalid 'I don't want anyone to see my private prompt' or 'another private prompt copied here'",
                "Invalid <quoted> or <quoted>",
            ),
            (
                "Invalid value 'I don't want anyone to see my private prompt",
                "Invalid value <quoted>",
            ),
            (
                "Invalid value 'I don't think it's safe to share my private prompt'",
                "Invalid value <quoted>",
            ),
            (
                "Invalid value 'private prompt copied into this error': users'",
                "Invalid value <quoted>: users'",
            ),
        ] {
            assert_eq!(sanitize_provider_message(message), expected);
        }
        for message in [
            "I don't accept this because it's invalid",
            "The users' request is invalid",
            "expected 'abcdefghijklmnop'",
            "expected 'don't' or 'it's'",
        ] {
            assert_eq!(sanitize_provider_message(message), message);
        }
        let schema = "messages.3.content.1: expected 'text' or 'tool_use'";
        assert_eq!(sanitize_provider_message(schema), schema);
    }

    #[test]
    fn provider_messages_cut_multibyte_text_at_512_bytes() {
        let message = format!("{}é終", "a".repeat(511));
        assert_eq!(sanitize_provider_message(&message), "a".repeat(511));
        assert_eq!(sanitize_provider_message(&"é".repeat(300)), "é".repeat(256));
    }

    #[test]
    fn http_message_shapes_keep_only_the_message() {
        for body in [
            r#"{"error":{"message":"messages.3.content.1: invalid type"},"request":"private"}"#,
            r#"{"__type":"ValidationException","message":"messages.3.content.1: invalid type"}"#,
        ] {
            assert_eq!(
                provider_message_from_body(body).as_deref(),
                Some("messages.3.content.1: invalid type")
            );
        }
        assert_eq!(
            provider_message_from_body("upstream unavailable").as_deref(),
            Some("upstream unavailable")
        );
        assert_eq!(
            provider_message_from_body(r#"{"error":{"type":"invalid_request_error"}}"#),
            None
        );
    }
}
