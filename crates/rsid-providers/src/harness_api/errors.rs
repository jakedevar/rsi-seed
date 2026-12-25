//! Safe provider failure classification shared by the HTTP adapters and loop.
//!
//! The classification values live in `rsid-harness`; this module adds the daemon's
//! structured-RPC wrapping and the response reader that needs `reqwest`.

use crate::error::DaemonError;
pub use rsid_harness::errors::{
    DetailCode, ProviderError, ProviderErrorClass, ProviderErrorType, from_http,
};

/// Conversion between a classified provider failure and the daemon error carrying it.
pub trait ProviderErrorExt: Sized {
    fn into_daemon_error(self) -> DaemonError;
    fn from_daemon_error(error: &DaemonError) -> Option<Self>;
}

impl ProviderErrorExt for ProviderError {
    fn into_daemon_error(self) -> DaemonError {
        let data = serde_json::json!({"kind": "provider_error", "provider_error": self, "reason": self.reason()});
        DaemonError::StructuredRpc {
            rpc_code: -32000,
            message: self.failure_message(),
            data,
        }
    }

    fn from_daemon_error(error: &DaemonError) -> Option<Self> {
        match error {
            DaemonError::StructuredRpc { data, .. }
                if data.get("kind")?.as_str()? == "provider_error" =>
            {
                serde_json::from_value(data.get("provider_error")?.clone()).ok()
            }
            _ => None,
        }
    }
}

pub fn transport(error: DaemonError) -> DaemonError {
    match &error {
        DaemonError::Process(message) if message.contains(" HTTP error:") => ProviderError {
            class: ProviderErrorClass::Transient,
            http_status: None,
            retry_after_ms: None,
            detail_code: DetailCode::TransportError,
            error_type: None,
            safe_phrase: None,
        }
        .into_daemon_error(),
        _ => error,
    }
}

/// #7537, #7542: whether a 400 `body` names a wire feature the request carried
/// (one of `markers`, lowercase), so the endpoint lacks the mechanism. It reads
/// the raw body: the sanitized `provider_message` replaces long quoted params.
#[must_use]
pub fn refuses_wire_feature(status: u16, body: &str, markers: &[&str]) -> bool {
    let body = body.to_ascii_lowercase();
    status == 400 && markers.iter().any(|marker| body.contains(marker))
}

/// #7537, #7542: the failure of an attempt whose wire feature the endpoint
/// refused, once the provider has latched its fallback: retryable, so the
/// loop's next admitted attempt resends the same turn without the feature.
#[must_use]
pub fn wire_fallback_retry(status: u16) -> DaemonError {
    ProviderError {
        class: ProviderErrorClass::Transient,
        http_status: Some(status),
        retry_after_ms: None,
        detail_code: DetailCode::RequestRejected,
        error_type: None,
        safe_phrase: None,
    }
    .into_daemon_error()
}

/// #7510: optional top-level request fields one endpoint may refuse (cache
/// hints). The first 400 that names a field the request carried latches them
/// off for the rest of the daemon process and fails that attempt as retryable
/// ([`wire_fallback_retry`]), so the loop's next attempt goes out without them.
pub struct FieldLatch {
    pub refused: &'static std::sync::atomic::AtomicBool,
    /// The top-level fields, which are also what a refusing body names.
    pub fields: &'static [&'static str],
    /// The endpoint, for the one warning a latch logs.
    pub origin: &'static str,
}

impl FieldLatch {
    /// Remove the fields from `body` once latched. Returns whether the body
    /// still carries one, which is what [`Self::refusal`] needs.
    pub fn apply(&self, body: &mut serde_json::Value) -> bool {
        let Some(object) = body.as_object_mut() else {
            return false;
        };
        if self.refused.load(std::sync::atomic::Ordering::Relaxed) {
            for field in self.fields {
                object.remove(*field);
            }
            return false;
        }
        self.fields.iter().any(|field| object.contains_key(*field))
    }

    /// The retryable failure of an attempt whose fields the endpoint refused,
    /// after latching them off; `None` when the 400 names none it carried.
    pub fn refusal(&self, carried: bool, status: u16, body: &str) -> Option<DaemonError> {
        if !carried || !refuses_wire_feature(status, body, self.fields) {
            return None;
        }
        self.refused
            .store(true, std::sync::atomic::Ordering::Relaxed);
        tracing::warn!(
            origin = self.origin,
            fields = ?self.fields,
            "endpoint refused the cache hints; sending without them"
        );
        Some(wire_fallback_retry(status))
    }
}

pub async fn classify_response(response: reqwest::Response) -> DaemonError {
    classify_response_body(response).await.0
}

/// [`classify_response`], also returning the bounded raw body for a caller
/// that matches on it (#7537); the body never enters the error.
pub async fn classify_response_body(response: reqwest::Response) -> (DaemonError, String) {
    let status = response.status().as_u16();
    let retry_after = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    // #5994: the provider-controlled body is cut at the cap while it is read.
    let bounded = super::bounded_body::error_body_text(response).await;
    let error = from_http(status, &bounded, retry_after.as_deref());
    tracing::warn!(http_status = status, reason = %error.reason(), "Harness provider HTTP error");
    let mut error = error.into_daemon_error();
    if let Some(message) = rsid_harness::errors::provider_message_from_body(&bounded)
        && let DaemonError::StructuredRpc { data, .. } = &mut error
    {
        data["provider_message"] = serde_json::json!(message);
    }
    (error, bounded)
}

#[cfg(test)]
#[path = "errors_allowlist_tests.rs"]
pub(crate) mod errors_allowlist_tests;

#[cfg(test)]
mod http_message_tests {
    use super::*;
    use serde_json::json;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn http_error_message_is_separate_from_classification_and_display() {
        // Same HTTP classifier serves direct Anthropic, Bedrock Anthropic and
        // compatible providers (including Mercury/OpenRouter), streaming or not.
        for body in [
            json!({"error": {"type": "invalid_request_error", "message": "messages.3.content.1: rejected `private prompt echoed in error` key sk-proj-FAKE-CREDENTIAL-FOR-TEST"}}),
            json!({"__type": "ValidationException", "message": "messages.3.content.1: rejected `private prompt echoed in error` key sk-proj-FAKE-CREDENTIAL-FOR-TEST"}),
        ] {
            let server = MockServer::start().await;
            Mock::given(wiremock::matchers::method("POST"))
                .respond_with(ResponseTemplate::new(400).set_body_json(body))
                .mount(&server)
                .await;
            let response = rsi_common::http_client::Client::new()
                .post(server.uri())
                .send()
                .await
                .unwrap();
            let error = classify_response(response).await;
            let classified = ProviderError::from_daemon_error(&error).unwrap();
            assert_eq!(classified.class, ProviderErrorClass::BadRequest);
            assert_eq!(classified.safe_detail_code(), "request_rejected");
            assert_eq!(classified.http_status, Some(400));
            assert_eq!(error.to_string(), classified.failure_message());
            let DaemonError::StructuredRpc { data, .. } = error else {
                panic!("structured HTTP error");
            };
            assert_eq!(
                data["provider_message"],
                "messages.3.content.1: rejected <quoted> key [REDACTED]"
            );
        }
    }
}
