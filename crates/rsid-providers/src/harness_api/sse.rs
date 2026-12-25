//! Server-Sent Events parser facade (the parsers live in `rsid-harness`, #2648).
//!
//! The daemon adapters hand the parsers a `reqwest` byte stream and convert the
//! classified provider failure into the daemon's structured error.

use super::errors::ProviderErrorExt;
use super::types::StreamChunk;
use crate::error::DaemonError;
use rsid_harness::StreamBudget;
use rsid_harness::idle::{STREAM_IDLE_TIMEOUT, with_idle_timeout};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[allow(unused_imports)] // Preserves the old module path for the adapters and `openai.rs`.
pub use rsid_harness::sse::{
    AccumulatedToolCall, AnthropicStreamResult, OpenAiStreamResult, ThinkStripFilter,
    apply_chat_usage, chat_warning, merge_tool_name, reported_cost_usd,
};

/// Read an OpenAI-format SSE stream, emitting chunks and accumulating the response.
pub async fn read_openai_sse_stream(
    resp: reqwest::Response,
    chunk_tx: &mpsc::Sender<StreamChunk>,
    cancel: &CancellationToken,
    budget: StreamBudget,
) -> Result<OpenAiStreamResult, DaemonError> {
    let (stream, idle) = with_idle_timeout(resp.bytes_stream(), STREAM_IDLE_TIMEOUT);
    rsid_harness::sse::read_openai_sse_stream_with_budget(stream, chunk_tx, cancel, budget)
        .await
        .map_err(|error| {
            // #1250: the HTTP 200 that opened the SSE response is not the
            // failure's status; only an in-stream status is reported.
            let error = idle.classify(error);
            tracing::warn!(http_status = error.http_status.unwrap_or_default(), reason = %error.reason(), "Harness provider stream error");
            error.into_daemon_error()
        })
}

/// Read an Anthropic-format SSE stream (`event: TYPE` + `data: {json}` pairs).
pub async fn read_anthropic_sse_stream(
    resp: reqwest::Response,
    chunk_tx: &mpsc::Sender<StreamChunk>,
    cancel: &CancellationToken,
    budget: StreamBudget,
) -> Result<AnthropicStreamResult, DaemonError> {
    let (stream, idle) = with_idle_timeout(resp.bytes_stream(), STREAM_IDLE_TIMEOUT);
    rsid_harness::sse::read_anthropic_sse_stream_with_budget(stream, chunk_tx, cancel, budget)
        .await
        .map_err(|error| idle.classify(error).into_daemon_error())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness_api::errors::errors_allowlist_tests::check_error_sinks;
    use crate::harness_api::errors::{ProviderError, classify_response};
    use serde_json::json;

    #[tokio::test]
    async fn mercury_http_and_stream_failures_keep_status_and_secret_free_excerpt() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};
        let server = MockServer::start().await;
        let body = json!({"error": {
            "type": "invalid_request_error", "status_code": "400",
            "message": "Duplicate tool_call_id: Bearer sk-FAKE-TEST private-query"
        }});
        Mock::given(path("/http"))
            .respond_with(ResponseTemplate::new(400).set_body_json(&body))
            .mount(&server)
            .await;
        Mock::given(path("/stream"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw(format!("data: {body}\n\n"), "text/event-stream"),
            )
            .mount(&server)
            .await;
        Mock::given(path("/unknown"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                "data: {\"error\":{\"message\":\"Internal server error: sk-FAKE-TEST\"}}\n\n",
                "text/event-stream",
            ))
            .mount(&server)
            .await;
        let client = rsi_common::http_client::Client::new();
        let response = client
            .get(format!("{}/http", server.uri()))
            .send()
            .await
            .unwrap();
        let error = ProviderError::from_daemon_error(&classify_response(response).await).unwrap();
        let expected = "Provider request failed (HTTP 400, invalid_request_error). Tool call IDs must be unique.";
        assert_eq!(error.http_status, Some(400));
        assert_eq!(error.reason(), expected);
        check_error_sinks(error).await;
        for (route, status, reason) in [
            ("stream", Some(400), expected),
            // #1250: no status of its own: report none, never the HTTP 200.
            (
                "unknown",
                None,
                "Provider request failed (other). Internal server error.",
            ),
        ] {
            let response = client
                .get(format!("{}/{route}", server.uri()))
                .send()
                .await
                .unwrap();
            let (tx, _rx) = mpsc::channel(8);
            let error = read_openai_sse_stream(
                response,
                &tx,
                &CancellationToken::new(),
                StreamBudget::default(),
            )
            .await
            .unwrap_err();
            let error = ProviderError::from_daemon_error(&error).unwrap();
            assert_eq!(error.http_status, status);
            assert_eq!(error.reason(), reason);
            check_error_sinks(error).await;
        }
    }
}
