//! #5975: whether a provider 400 is a rejection of the route's hosted tools,
//! and how the loop recovers without building a transcript the route refuses.
//!
//! The decision reads only the HTTP status, the allowlisted provider error type
//! ([`ProviderErrorType`]) and the allowlisted phrase ([`ProviderErrorPhrase`])
//! the error constructor selected; it never holds provider-controlled text, and
//! nothing of the provider's body reaches the events it produces.
//!
//! On the Anthropic Messages API a hosted call is a `server_tool_use` block whose
//! id the provider issues (`srvtoolu_...`); a client `tool_result` may only
//! answer a `tool_use`. A synthetic failed call/result pair is therefore invalid
//! there by construction, so that route only drops the hosted tools.

use crate::errors::{ProviderError, ProviderErrorClass, ProviderErrorPhrase, ProviderErrorType};
use crate::route_capabilities::WireProtocol;
use crate::types::HarnessToolSpec;

/// How the loop recovers from a hosted-tool rejection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostedFallback {
    /// Anthropic Messages: turn the hosted tools off and retry; the transcript
    /// gets nothing (the operator gets a fixed-text warning naming the tools).
    DropTools { rejected: Vec<String> },
    /// Other routes (OpenAI Responses): turn the hosted tools off and record a
    /// failed call/result pair for `name` so the model knows it was refused.
    RecordFailedCall { name: String },
}

/// The recovery for `error` on a request that carried `tools`, or `None` when
/// the error is not a hosted-tool rejection and must surface as it is.
///
/// Only an HTTP 400 that is not a context overflow on a request with hosted
/// tools qualifies. On the Anthropic route the error must also carry the
/// allowlisted `invalid_request_error` type and the phrase that says the
/// provider's message named a hosted tool (#6009): a 400 without them (an
/// unparsed body, or a rejection of our own malformed history) surfaces rather
/// than dropping tools that did nothing wrong. Other routes keep the previous
/// status-only behaviour.
#[must_use]
pub fn decide(error: &ProviderError, tools: &[HarnessToolSpec]) -> Option<HostedFallback> {
    if error.http_status != Some(400) || error.class == ProviderErrorClass::ContextTooLong {
        return None;
    }
    let hosted: Vec<&HarnessToolSpec> = tools.iter().filter(|tool| tool.kind.is_hosted()).collect();
    let first = hosted.first()?;
    let anthropic = hosted
        .iter()
        .any(|tool| WireProtocol::of_hosted(&tool.kind) == Some(WireProtocol::AnthropicMessages));
    if anthropic {
        if error.error_type != Some(ProviderErrorType::InvalidRequestError)
            || error.safe_phrase != Some(ProviderErrorPhrase::HostedToolRejected)
        {
            return None;
        }
        return Some(HostedFallback::DropTools {
            rejected: hosted.iter().map(|tool| tool.name.clone()).collect(),
        });
    }
    Some(HostedFallback::RecordFailedCall {
        name: first.name.clone(),
    })
}

/// The fixed operator warning for a dropped hosted-tool set. Only tool names the
/// harness itself registered appear in it, never provider text.
#[must_use]
pub fn drop_warning(rejected: &[String]) -> String {
    format!(
        "hosted tools {} were rejected by the provider; continuing with native tools",
        rejected.join(", ")
    )
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use crate::errors::from_http;
    use crate::types::HarnessToolSpecKind;

    fn spec(name: &str, kind: HarnessToolSpecKind) -> HarnessToolSpec {
        HarnessToolSpec {
            name: name.into(),
            description: String::new(),
            parameters_json: "{}".into(),
            freeform: None,
            kind,
        }
    }

    fn anthropic_tools() -> Vec<HarnessToolSpec> {
        vec![
            spec("read_file", HarnessToolSpecKind::Function),
            spec(
                "web_search",
                HarnessToolSpecKind::AnthropicWebSearch {
                    wire_type: "web_search_20250305".into(),
                },
            ),
            spec(
                "web_fetch",
                HarnessToolSpecKind::AnthropicWebFetch {
                    wire_type: "web_fetch_20250910".into(),
                },
            ),
        ]
    }

    fn responses_tools() -> Vec<HarnessToolSpec> {
        vec![
            spec("read_file", HarnessToolSpecKind::Function),
            spec("web_search", HarnessToolSpecKind::ResponsesWebSearch),
        ]
    }

    fn anthropic_400(body: &str) -> ProviderError {
        from_http(400, body, None)
    }

    #[test]
    fn an_anthropic_invalid_request_naming_a_hosted_tool_drops_the_hosted_tools_without_a_pair() {
        let error = anthropic_400(
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"tools.1: web_fetch_20250910 is not supported"}}"#,
        );
        assert_eq!(
            decide(&error, &anthropic_tools()),
            Some(HostedFallback::DropTools {
                rejected: vec!["web_search".into(), "web_fetch".into()]
            })
        );
    }

    /// #6009: a 400 about our own malformed history (or anything else that does
    /// not name a hosted tool) is not a hosted-tool rejection, and the provider
    /// text never reaches the decision or the reason.
    #[test]
    fn a_400_that_does_not_name_a_hosted_tool_never_drops_the_hosted_tools() {
        for message in [
            "messages.3.content.0.tool_use.input: Input should be a valid dictionary",
            "messages.2.content.1.web_fetch_tool_result: invalid block",
            "messages.2.content.1.web_search_tool_result: invalid block",
            "completely unrelated",
            "",
            "sk-ant-api03-SECRET",
        ] {
            let body = format!(
                r#"{{"type":"error","error":{{"type":"invalid_request_error","message":"{message}"}}}}"#
            );
            let error = anthropic_400(&body);
            assert_eq!(decide(&error, &anthropic_tools()), None, "{message}");
            assert!(!error.reason().contains("SECRET"));
        }
    }

    #[test]
    fn a_message_naming_a_hosted_tool_selects_only_the_fixed_phrase() {
        for message in [
            "web_search is not supported",
            "tools.2: 'web_fetch_20250910' is not allowed for this model SECRET",
        ] {
            let body = format!(
                r#"{{"type":"error","error":{{"type":"invalid_request_error","message":"{message}"}}}}"#
            );
            let error = anthropic_400(&body);
            assert_eq!(
                error.safe_phrase,
                Some(ProviderErrorPhrase::HostedToolRejected)
            );
            assert!(!error.reason().contains("SECRET"));
            assert!(matches!(
                decide(&error, &anthropic_tools()),
                Some(HostedFallback::DropTools { .. })
            ));
        }
    }

    #[test]
    fn an_anthropic_400_without_the_allowlisted_type_surfaces() {
        for body in [
            "",
            "not json",
            r#"{"error":{"type":"sk-ant-api03-SECRET"}}"#,
            r#"{"error":{"type":"made_up_error","message":"web_search"}}"#,
            r#"{"error":{"message":"web_search is not supported"}}"#,
            r#"{"type":"error","error":{"type":"authentication_error"}}"#,
            r#"{"type":"error","error":{"type":"not_found_error"}}"#,
        ] {
            assert_eq!(
                decide(&anthropic_400(body), &anthropic_tools()),
                None,
                "{body}"
            );
        }
    }

    #[test]
    fn a_responses_rejection_keeps_the_status_only_failed_call_record() {
        let error = anthropic_400("");
        assert_eq!(
            decide(&error, &responses_tools()),
            Some(HostedFallback::RecordFailedCall {
                name: "web_search".into()
            })
        );
    }

    #[test]
    fn only_a_plain_bad_request_on_a_request_with_hosted_tools_qualifies() {
        let body = r#"{"error":{"type":"invalid_request_error"}}"#;
        let mut overflow = anthropic_400(body);
        overflow.class = ProviderErrorClass::ContextTooLong;
        assert_eq!(decide(&overflow, &anthropic_tools()), None);
        let forbidden = from_http(403, body, None);
        assert_eq!(decide(&forbidden, &anthropic_tools()), None);
        assert_eq!(
            decide(
                &anthropic_400(body),
                &[spec("read_file", HarnessToolSpecKind::Function)]
            ),
            None
        );
    }

    #[test]
    fn the_drop_warning_is_fixed_text_over_registered_tool_names() {
        assert_eq!(
            drop_warning(&["web_search".into()]),
            "hosted tools web_search were rejected by the provider; continuing with native tools"
        );
    }
}
