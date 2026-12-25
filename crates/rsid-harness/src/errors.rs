//! Safe provider failure classification shared by the HTTP adapters and loop.
//!
//! The daemon wraps these values in its own error type; this crate only classifies.

use serde::{Deserialize, Serialize};
use std::time::Duration;

mod provider_message;
pub use provider_message::{provider_message_from_body, sanitize_provider_message};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderErrorClass {
    Auth,
    CreditExhausted,
    RateLimited,
    Overloaded,
    Transient,
    ContextTooLong,
    BadRequest,
}

/// The provider's error type, drawn from a fixed allowlist (#5975). Only a
/// wire value that equals one of these names is kept; every other value
/// collapses to `Other`, so no provider-controlled text ever becomes a field of
/// [`ProviderError`] (no redactor is needed because nothing free-form is kept).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderErrorType {
    InvalidRequestError,
    AuthenticationError,
    PermissionError,
    NotFoundError,
    RateLimitError,
    OverloadedError,
    ApiError,
    RequestTooLarge,
    Other,
}

impl ProviderErrorType {
    /// Map a wire `type` value (Anthropic/OpenAI snake_case names and the
    /// Bedrock exception names) onto the allowlist; anything else is `Other`.
    #[must_use]
    pub fn from_wire(value: &str) -> Self {
        // Bedrock's `__type` can carry a namespace: `com.amazon...#Name`.
        let name = value.rsplit('#').next().unwrap_or(value);
        if name.len() > 64 {
            return Self::Other;
        }
        match name.to_ascii_lowercase().as_str() {
            "invalid_request_error" | "validationexception" | "invalid_request" => {
                Self::InvalidRequestError
            }
            "authentication_error" | "unrecognizedclientexception" | "invalid_api_key" => {
                Self::AuthenticationError
            }
            "permission_error" | "accessdeniedexception" => Self::PermissionError,
            "not_found_error" | "resourcenotfoundexception" => Self::NotFoundError,
            "rate_limit_error" | "throttlingexception" | "rate_limit_exceeded" => {
                Self::RateLimitError
            }
            "overloaded_error" | "serviceunavailableexception" | "modelnotreadyexception" => {
                Self::OverloadedError
            }
            "api_error"
            | "server_error"
            | "internal_error"
            | "internalserverexception"
            | "modelerrorexception"
            | "modelstreamerrorexception"
            | "modeltimeoutexception" => Self::ApiError,
            "request_too_large" | "payloadtoolargeexception" => Self::RequestTooLarge,
            _ => Self::Other,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidRequestError => "invalid_request_error",
            Self::AuthenticationError => "authentication_error",
            Self::PermissionError => "permission_error",
            Self::NotFoundError => "not_found_error",
            Self::RateLimitError => "rate_limit_error",
            Self::OverloadedError => "overloaded_error",
            Self::ApiError => "api_error",
            Self::RequestTooLarge => "request_too_large",
            Self::Other => "other",
        }
    }

    /// The error type named by a provider error body, or `None` when the body
    /// is not JSON or names none. Only the allowlisted enum leaves this function.
    #[must_use]
    pub fn from_body(body: &str) -> Option<Self> {
        let value: serde_json::Value = serde_json::from_str(body).ok()?;
        let named = serde_json::Value::as_str;
        let wire = value
            .get("error")
            .and_then(|error| error.get("type"))
            .and_then(named)
            .or_else(|| {
                value
                    .get("type")
                    .and_then(named)
                    .filter(|wire| *wire != "error")
            })
            .or_else(|| value.get("__type").and_then(named))
            .or_else(|| value.get("code").and_then(named))?;
        Some(Self::from_wire(wire))
    }
}

/// A provider message can select a phrase, but can never supply its text.
/// Prefix matches deliberately discard the entire suffix, including quoted
/// request values and credentials. These are the only message-derived phrases.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProviderErrorPhrase {
    #[serde(rename = "The prompt exceeds the model context limit.")]
    PromptTooLong,
    #[serde(rename = "The provider rejected the API key.")]
    InvalidApiKey,
    #[serde(rename = "The provider credit balance is too low.")]
    CreditBalance,
    #[serde(rename = "The provider is overloaded.")]
    Overloaded,
    /// #6009: the provider's message names a hosted tool of ours. Selected by
    /// a match on the registered tool names, never by prefix, and the message
    /// text itself is discarded like every other phrase.
    #[serde(rename = "The provider rejected a hosted tool.")]
    HostedToolRejected,
    // Bounded diagnostic excerpts. Only these fixed clauses survive; a
    // provider's IDs, arguments, credentials and trailing text never do.
    #[serde(rename = "Tool call IDs must be unique.")]
    DuplicateToolCallId,
    #[serde(rename = "Tool result has no matching tool call ID.")]
    UnmatchedToolCallId,
    #[serde(rename = "Invalid tool call arguments.")]
    InvalidToolArguments,
    #[serde(
        rename = "output cut at max_tokens inside a tool call; retry with a shorter argument or a file"
    )]
    ToolCallOutputCut,
    #[serde(rename = "Internal server error.")]
    InternalServerError,
}

/// Whether `message` names one of the harness's hosted tools (`web_search`,
/// `web_fetch`, or a dated wire type such as `web_search_20250305`). A
/// `web_search_tool_result` / `web_fetch_tool_result` block name does not
/// count: that is a complaint about the transcript, not about the tool (#6009).
fn names_hosted_tool(message: &str) -> bool {
    ["web_search", "web_fetch"].into_iter().any(|name| {
        message.match_indices(name).any(|(at, _)| {
            !message[at + name.len()..].starts_with("_tool_result")
                && !message[..at].ends_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
        })
    })
}

impl ProviderErrorPhrase {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PromptTooLong => "The prompt exceeds the model context limit.",
            Self::InvalidApiKey => "The provider rejected the API key.",
            Self::CreditBalance => "The provider credit balance is too low.",
            Self::Overloaded => "The provider is overloaded.",
            Self::HostedToolRejected => "The provider rejected a hosted tool.",
            Self::DuplicateToolCallId => "Tool call IDs must be unique.",
            Self::UnmatchedToolCallId => "Tool result has no matching tool call ID.",
            Self::InvalidToolArguments => "Invalid tool call arguments.",
            Self::ToolCallOutputCut => {
                "output cut at max_tokens inside a tool call; retry with a shorter argument or a file"
            }
            Self::InternalServerError => "Internal server error.",
        }
    }

    pub fn from_message(message: &str) -> Option<Self> {
        [
            ("prompt is too long", Self::PromptTooLong),
            ("invalid x-api-key", Self::InvalidApiKey),
            ("incorrect api key", Self::InvalidApiKey),
            ("credit balance is too low", Self::CreditBalance),
            ("Overloaded", Self::Overloaded),
        ]
        .into_iter()
        .find_map(|(prefix, phrase)| message.starts_with(prefix).then_some(phrase))
        .or_else(|| {
            let lower = message.to_ascii_lowercase();
            // #1250: an ID term and its keyword must share ONE clause.
            // Anywhere-in-the-message matched unrelated errors ("Model not
            // found. A tool_call_id is required ...").
            let clause_has = |terms: &[&str], keywords: &[&str]| {
                lower.split(['.', ';', '\n']).any(|clause| {
                    terms.iter().any(|term| clause.contains(term))
                        && keywords.iter().any(|keyword| clause.contains(keyword))
                })
            };
            if clause_has(
                &["tool_call_id", "tool call id", "tool_calls"],
                &["duplicate", "unique"],
            ) {
                Some(Self::DuplicateToolCallId)
            } else if clause_has(
                &["tool_call_id", "tool call id"],
                &["matching", "not found"],
            ) {
                Some(Self::UnmatchedToolCallId)
            } else if lower.starts_with("invalid tool call arguments") {
                Some(Self::InvalidToolArguments)
            } else if lower.starts_with("internal server error") {
                Some(Self::InternalServerError)
            } else {
                None
            }
        })
        .or_else(|| names_hosted_tool(message).then_some(Self::HostedToolRejected))
    }

    pub fn from_error(error: &serde_json::Value) -> Option<Self> {
        error
            .get("message")
            .and_then(serde_json::Value::as_str)
            .and_then(Self::from_message)
    }
}

/// The fixed vocabulary of `detail_code`s, shared by constructors,
/// serialization and every loop sink (#5989). A closed enum rather than a
/// string: a provider-controlled or runtime-formatted value cannot be stored in
/// a `ProviderError`, so the allowlist is structural instead of a convention at
/// each read site. Unknown wire values recover as [`DetailCode::Other`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DetailCode {
    InvalidKey,
    CreditExhausted,
    ContextTooLong,
    RateLimited,
    ProviderOverloaded,
    ServerError,
    RequestRejected,
    TransportError,
    StreamDisconnected,
    StreamIdleTimeout,
    StreamError,
    StreamStreamError,
    StreamInvalidKey,
    StreamAuthFailed,
    StreamCreditExhausted,
    StreamContextTooLong,
    StreamRateLimited,
    StreamProviderOverloaded,
    StreamOverloaded,
    StreamServerError,
    StreamRequestRejected,
    ToolCallOutputCut,
    BedrockStreamMalformed,
    BedrockThrottlingException,
    BedrockServiceUnavailableException,
    BedrockModelNotReadyException,
    BedrockInternalServerException,
    BedrockModelStreamErrorException,
    BedrockModelTimeoutException,
    BedrockAccessDeniedException,
    BedrockValidationException,
    BedrockOther,
    Other,
}

impl DetailCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidKey => "invalid_key",
            Self::CreditExhausted => "credit_exhausted",
            Self::ContextTooLong => "context_too_long",
            Self::RateLimited => "rate_limited",
            Self::ProviderOverloaded => "provider_overloaded",
            Self::ServerError => "server_error",
            Self::RequestRejected => "request_rejected",
            Self::TransportError => "transport_error",
            Self::StreamDisconnected => "stream_disconnected",
            Self::StreamIdleTimeout => "stream_idle_timeout",
            Self::StreamError => "stream_error",
            Self::StreamStreamError => "stream_stream_error",
            Self::StreamInvalidKey => "stream_invalid_key",
            Self::StreamAuthFailed => "stream_auth_failed",
            Self::StreamCreditExhausted => "stream_credit_exhausted",
            Self::StreamContextTooLong => "stream_context_too_long",
            Self::StreamRateLimited => "stream_rate_limited",
            Self::StreamProviderOverloaded => "stream_provider_overloaded",
            Self::StreamOverloaded => "stream_overloaded",
            Self::StreamServerError => "stream_server_error",
            Self::StreamRequestRejected => "stream_request_rejected",
            Self::ToolCallOutputCut => "tool_call_output_cut",
            Self::BedrockStreamMalformed => "bedrock_stream_malformed",
            Self::BedrockThrottlingException => "bedrock_throttlingException",
            Self::BedrockServiceUnavailableException => "bedrock_serviceUnavailableException",
            Self::BedrockModelNotReadyException => "bedrock_modelNotReadyException",
            Self::BedrockInternalServerException => "bedrock_internalServerException",
            Self::BedrockModelStreamErrorException => "bedrock_modelStreamErrorException",
            Self::BedrockModelTimeoutException => "bedrock_modelTimeoutException",
            Self::BedrockAccessDeniedException => "bedrock_accessDeniedException",
            Self::BedrockValidationException => "bedrock_validationException",
            Self::BedrockOther => "bedrock_other",
            Self::Other => "other",
        }
    }

    /// Recover a code from the wire; anything outside the vocabulary is
    /// `Other`.
    pub fn from_wire(value: &str) -> Self {
        match value {
            "invalid_key" => Self::InvalidKey,
            "credit_exhausted" => Self::CreditExhausted,
            "context_too_long" => Self::ContextTooLong,
            "rate_limited" => Self::RateLimited,
            "provider_overloaded" => Self::ProviderOverloaded,
            "server_error" => Self::ServerError,
            "request_rejected" => Self::RequestRejected,
            "transport_error" => Self::TransportError,
            "stream_disconnected" => Self::StreamDisconnected,
            "stream_idle_timeout" => Self::StreamIdleTimeout,
            "stream_error" => Self::StreamError,
            "stream_stream_error" => Self::StreamStreamError,
            "stream_invalid_key" => Self::StreamInvalidKey,
            "stream_auth_failed" => Self::StreamAuthFailed,
            "stream_credit_exhausted" => Self::StreamCreditExhausted,
            "stream_context_too_long" => Self::StreamContextTooLong,
            "stream_rate_limited" => Self::StreamRateLimited,
            "stream_provider_overloaded" => Self::StreamProviderOverloaded,
            "stream_overloaded" => Self::StreamOverloaded,
            "stream_server_error" => Self::StreamServerError,
            "stream_request_rejected" => Self::StreamRequestRejected,
            "tool_call_output_cut" => Self::ToolCallOutputCut,
            "bedrock_stream_malformed" => Self::BedrockStreamMalformed,
            "bedrock_throttlingException" => Self::BedrockThrottlingException,
            "bedrock_serviceUnavailableException" => Self::BedrockServiceUnavailableException,
            "bedrock_modelNotReadyException" => Self::BedrockModelNotReadyException,
            "bedrock_internalServerException" => Self::BedrockInternalServerException,
            "bedrock_modelStreamErrorException" => Self::BedrockModelStreamErrorException,
            "bedrock_modelTimeoutException" => Self::BedrockModelTimeoutException,
            "bedrock_accessDeniedException" => Self::BedrockAccessDeniedException,
            "bedrock_validationException" => Self::BedrockValidationException,
            "bedrock_other" => Self::BedrockOther,
            _ => Self::Other,
        }
    }

    /// The in-stream twin of an HTTP-derived code (`rate_limited` becomes
    /// `stream_rate_limited`); a code with no twin is `Other`.
    pub const fn in_stream(self) -> Self {
        match self {
            Self::InvalidKey => Self::StreamInvalidKey,
            Self::CreditExhausted => Self::StreamCreditExhausted,
            Self::ContextTooLong => Self::StreamContextTooLong,
            Self::RateLimited => Self::StreamRateLimited,
            Self::ProviderOverloaded => Self::StreamProviderOverloaded,
            Self::ServerError => Self::StreamServerError,
            Self::RequestRejected => Self::StreamRequestRejected,
            Self::StreamError => Self::StreamStreamError,
            _ => Self::Other,
        }
    }
}

impl std::fmt::Display for DetailCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl PartialEq<&str> for DetailCode {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl Serialize for DetailCode {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for DetailCode {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).map(|value| Self::from_wire(&value))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderError {
    pub class: ProviderErrorClass,
    pub http_status: Option<u16>,
    pub retry_after_ms: Option<u64>,
    pub detail_code: DetailCode,
    /// The allowlisted provider error type; never a provider string (#5975).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_type: Option<ProviderErrorType>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub safe_phrase: Option<ProviderErrorPhrase>,
}

impl ProviderError {
    pub fn safe_detail_code(&self) -> &'static str {
        self.detail_code.as_str()
    }

    /// Operator-readable text assembled exclusively from fixed words and enums.
    pub fn reason(&self) -> String {
        let kind = self.error_type.unwrap_or(ProviderErrorType::Other).as_str();
        let mut reason = match self.http_status {
            Some(status) => format!("Provider request failed (HTTP {status}, {kind})."),
            None => format!("Provider request failed ({kind})."),
        };
        if let Some(phrase) = self.safe_phrase {
            reason.push(' ');
            reason.push_str(phrase.as_str());
        }
        reason
    }

    pub fn failure_message(&self) -> String {
        format!(
            "provider_error:{}: {}",
            self.safe_detail_code(),
            self.reason()
        )
    }

    pub const fn retryable(&self) -> bool {
        matches!(
            self.class,
            ProviderErrorClass::RateLimited
                | ProviderErrorClass::Overloaded
                | ProviderErrorClass::Transient
        )
    }

    /// A transient failure with a stable `detail_code` and no HTTP response.
    pub const fn transient(detail_code: DetailCode) -> Self {
        Self {
            class: ProviderErrorClass::Transient,
            http_status: None,
            retry_after_ms: None,
            detail_code,
            error_type: None,
            safe_phrase: None,
        }
    }

    pub(crate) const fn tool_call_output_cut() -> Self {
        Self {
            class: ProviderErrorClass::BadRequest,
            http_status: None,
            retry_after_ms: None,
            detail_code: DetailCode::ToolCallOutputCut,
            error_type: None,
            safe_phrase: Some(ProviderErrorPhrase::ToolCallOutputCut),
        }
    }
}

pub fn from_http(status: u16, body: &str, retry_after: Option<&str>) -> ProviderError {
    let original_body = body;
    let body = body.to_ascii_lowercase();
    let credit = [
        "insufficient_quota",
        "insufficient credits",
        "credit balance",
        "credits exhausted",
        "out of credits",
        "credit limit",
        "key limit",
        "limit_remaining",
        "payment required",
    ]
    .iter()
    .any(|term| body.contains(term));
    let auth = [
        "invalid_api_key",
        "invalid x-api-key",
        "incorrect api key",
        "authentication_error",
        "unknown key",
    ]
    .iter()
    .any(|term| body.contains(term));
    let context = [
        "context_length_exceeded",
        "context window",
        "context length",
        "too many tokens",
        "prompt is too long",
    ]
    .iter()
    .any(|term| body.contains(term));
    let (class, detail_code) = if status == 401 || auth {
        (ProviderErrorClass::Auth, DetailCode::InvalidKey)
    } else if status == 402 || credit || (status == 403 && body.contains("limit")) {
        (
            ProviderErrorClass::CreditExhausted,
            DetailCode::CreditExhausted,
        )
    } else if context {
        (
            ProviderErrorClass::ContextTooLong,
            DetailCode::ContextTooLong,
        )
    } else if status == 429 {
        (ProviderErrorClass::RateLimited, DetailCode::RateLimited)
    } else if matches!(status, 503 | 529) {
        (
            ProviderErrorClass::Overloaded,
            DetailCode::ProviderOverloaded,
        )
    } else if matches!(status, 500 | 502 | 504) {
        (ProviderErrorClass::Transient, DetailCode::ServerError)
    } else {
        (ProviderErrorClass::BadRequest, DetailCode::RequestRejected)
    };
    ProviderError {
        class,
        http_status: Some(status),
        retry_after_ms: retry_after
            .and_then(parse_retry_after)
            .map(|duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)),
        detail_code,
        error_type: ProviderErrorType::from_body(original_body),
        safe_phrase: match serde_json::from_str::<serde_json::Value>(original_body) {
            Ok(value) => ProviderErrorPhrase::from_error(value.get("error").unwrap_or(&value)),
            Err(_) => ProviderErrorPhrase::from_message(original_body),
        },
    }
}

pub fn parse_retry_after(value: &str) -> Option<Duration> {
    if let Ok(seconds) = value.trim().parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let at = chrono::DateTime::parse_from_rfc2822(value.trim()).ok()?;
    let now = chrono::Utc::now();
    let remaining = at
        .signed_duration_since(now)
        .num_milliseconds()
        .max(0)
        .cast_unsigned();
    Some(Duration::from_millis(remaining))
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    #[test]
    fn provider_status_and_body_table() {
        use ProviderErrorClass::*;
        for (status, body, expected) in [
            (401, "{}", Auth),
            (400, r#"{"type":"authentication_error"}"#, Auth),
            (402, "{}", CreditExhausted),
            (403, "credit balance is too low", CreditExhausted),
            (403, "OpenRouter key limit reached", CreditExhausted),
            (403, "OpenRouter limit exceeded", CreditExhausted),
            (403, "moderation rejected", BadRequest),
            (429, "rate limit", RateLimited),
            (529, "overloaded", Overloaded),
            (503, "unavailable", Overloaded),
            (500, "internal", Transient),
            (502, "gateway", Transient),
            (504, "timeout", Transient),
            (400, "context_length_exceeded", ContextTooLong),
            (400, "bad model", BadRequest),
            (429, "insufficient_quota", CreditExhausted),
        ] {
            assert_eq!(
                from_http(status, body, None).class,
                expected,
                "{status} {body}"
            );
        }
    }

    /// #5975: whatever a provider body carries, the only thing kept is a value
    /// of the fixed enum; credential-shaped content in any position collapses to
    /// `Other` or `None`, and the serialised error contains none of it.
    #[test]
    fn the_error_type_is_always_a_member_of_the_allowlist() {
        let allowed = [
            "invalid_request_error",
            "authentication_error",
            "permission_error",
            "not_found_error",
            "rate_limit_error",
            "overloaded_error",
            "api_error",
            "request_too_large",
            "other",
        ];
        let key = "sk-ant-api03-ABCDEFGHIJKLMNOP";
        let split = "sk-ant-api03-ABCD EFGHIJ";
        let escaped = "\\u0073k-ant-api03-ABCDEFGHIJKLMNOP";
        for body in [
            format!(r#"{{"error":{{"type":"{key}","message":"{key}"}}}}"#),
            format!(r#"{{"type":"{key}"}}"#),
            format!(r#"{{"__type":"{key}"}}"#),
            format!(r#"{{"error":{{"type":"{split}"}}}}"#),
            format!(r#"{{"error":{{"type":"{escaped}"}}}}"#),
            format!(r#"{{"error":{{"type":"invalid_request_error {key}"}}}}"#),
            format!(r#"{{"error":{{"type":"{}"}}}}"#, "x".repeat(100_000)),
            format!("Authorization: Bearer {key}"),
            format!(r#"{{"error":"{key}"}}"#),
            format!(r#"{{"error":{{"type":["{key}"]}}}}"#),
        ] {
            let error = from_http(400, &body, None);
            let rendered = serde_json::to_string(&error).expect("serialise");
            assert!(!rendered.contains("sk-ant"), "{rendered}");
            assert!(!rendered.contains("ABCD"), "{rendered}");
            if let Some(kind) = error.error_type {
                let name = serde_json::to_value(kind).expect("serialise");
                assert!(
                    allowed.contains(&name.as_str().expect("string")),
                    "{rendered}"
                );
                assert_eq!(kind, ProviderErrorType::Other, "{rendered}");
            }
        }
    }

    #[test]
    fn known_provider_error_types_map_onto_the_allowlist() {
        use ProviderErrorType::*;
        for (body, expected) in [
            (
                r#"{"type":"error","error":{"type":"invalid_request_error","message":"m"}}"#,
                Some(InvalidRequestError),
            ),
            (
                r#"{"error":{"type":"authentication_error"}}"#,
                Some(AuthenticationError),
            ),
            (
                r#"{"error":{"type":"permission_error"}}"#,
                Some(PermissionError),
            ),
            (
                r#"{"error":{"type":"not_found_error"}}"#,
                Some(NotFoundError),
            ),
            (
                r#"{"error":{"type":"rate_limit_error"}}"#,
                Some(RateLimitError),
            ),
            (
                r#"{"error":{"type":"overloaded_error"}}"#,
                Some(OverloadedError),
            ),
            (r#"{"error":{"type":"api_error"}}"#, Some(ApiError)),
            (
                r#"{"error":{"type":"request_too_large"}}"#,
                Some(RequestTooLarge),
            ),
            (
                r#"{"__type":"com.amazon#ValidationException"}"#,
                Some(InvalidRequestError),
            ),
            (r#"{"error":{"type":"something_new"}}"#, Some(Other)),
            (r#"{"error":{"message":"no type"}}"#, None),
            ("not json", None),
        ] {
            assert_eq!(ProviderErrorType::from_body(body), expected, "{body}");
        }
    }

    #[test]
    fn reasons_use_only_status_enum_and_a_fixed_phrase_selected_by_prefix() {
        for (message, phrase) in [
            (
                "prompt is too long: private request",
                Some(ProviderErrorPhrase::PromptTooLong),
            ),
            (
                "invalid x-api-key: private key",
                Some(ProviderErrorPhrase::InvalidApiKey),
            ),
            (
                "incorrect api key",
                Some(ProviderErrorPhrase::InvalidApiKey),
            ),
            (
                "credit balance is too low: private account",
                Some(ProviderErrorPhrase::CreditBalance),
            ),
            (
                "Overloaded: private request",
                Some(ProviderErrorPhrase::Overloaded),
            ),
            ("private prefix: prompt is too long", None),
            ("unknown provider prose", None),
        ] {
            let body =
                serde_json::json!({"error":{"type":"invalid_request_error","message":message}});
            let error = from_http(400, &body.to_string(), None);
            assert_eq!(error.safe_phrase, phrase);
            let mut expected =
                "Provider request failed (HTTP 400, invalid_request_error).".to_owned();
            if let Some(phrase) = phrase {
                expected.push(' ');
                expected.push_str(phrase.as_str());
            }
            assert_eq!(error.reason(), expected);
            assert_eq!(
                serde_json::from_value::<ProviderError>(
                    serde_json::to_value(&error).expect("serialize")
                )
                .expect("roundtrip"),
                error
            );
        }
    }
    /// #1250 item 5: the tool-ID labels need the ID term and its keyword in one
    /// clause; unrelated errors that merely mention both are not labelled.
    #[test]
    fn tool_id_phrases_need_the_id_and_keyword_in_one_clause() {
        for (message, phrase) in [
            (
                "Tool result has no matching tool call ID.",
                Some(ProviderErrorPhrase::UnmatchedToolCallId),
            ),
            (
                "tool_call_id web_search not found: sk-FAKE-TEST",
                Some(ProviderErrorPhrase::UnmatchedToolCallId),
            ),
            (
                "Duplicate tool_call_id call_1",
                Some(ProviderErrorPhrase::DuplicateToolCallId),
            ),
            (
                "Model not found. A tool_call_id is required on tool messages.",
                None,
            ),
            (
                "Resource not found: tool_calls are not enabled for this model",
                None,
            ),
            (
                "Provider key not found; every tool call id must come from the model",
                None,
            ),
        ] {
            assert_eq!(
                ProviderErrorPhrase::from_message(message),
                phrase,
                "{message}"
            );
        }
    }

    #[test]
    fn detail_code_is_a_closed_vocabulary_that_recovers_unknown_wire_values() {
        // The field is an enum: no runtime string can be stored, so a historical
        // structured error carrying provider prose recovers as `other`.
        let error = ProviderError::transient(DetailCode::Other);
        let mut historical = serde_json::to_value(&error).expect("serialize");
        assert_eq!(historical["detail_code"], "other");
        historical["detail_code"] = serde_json::json!("provider prose and a private value");
        let recovered: ProviderError = serde_json::from_value(historical).expect("recover");
        assert_eq!(recovered.detail_code, DetailCode::Other);
        assert_eq!(
            crate::ports::LoopFault::provider(recovered).to_string(),
            "provider_error:other: Provider request failed (other)."
        );
        for wire in [
            "invalid_key",
            "stream_stream_error",
            "bedrock_throttlingException",
            "bedrock_other",
            "other",
        ] {
            let code = DetailCode::from_wire(wire);
            assert_eq!(code.as_str(), wire);
            assert_eq!(serde_json::to_value(code).expect("serialize"), wire);
        }
        assert_eq!(
            DetailCode::StreamError.in_stream(),
            DetailCode::StreamStreamError
        );
        assert_eq!(DetailCode::TransportError.in_stream(), DetailCode::Other);
    }
    #[test]
    fn retry_after_accepts_seconds_and_http_date() {
        assert_eq!(parse_retry_after("3"), Some(Duration::from_secs(3)));
        let date = (chrono::Utc::now() + chrono::Duration::seconds(5)).to_rfc2822();
        let parsed = parse_retry_after(&date).expect("HTTP date");
        assert!(parsed >= Duration::from_secs(3));
        assert!(parsed <= Duration::from_secs(5));
    }
}
