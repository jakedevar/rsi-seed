//! #5975 slice 2 / #5983: exercise real parsers and all downstream sinks.
//! The oracle is an independent, finite vocabulary, never a secret denylist.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use async_trait::async_trait;
use futures::stream;
use rsid_harness::agent_loop::{LoopParams, run_loop};
use rsid_harness::compaction::{CompactionError, SummaryOutcome, SummaryTransport};
use rsid_harness::ports::*;
use rsid_harness::providers::openai_responses::{ResponsesError, read_response_stream};
use rsid_harness::stream::StreamEvent;
use rsid_harness::tools::ToolExecutionMode;
use rsid_harness::types::*;
use serde_json::{Value, json};
use std::any::Any;
use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::field::{Field, Visit};
use tracing_subscriber::prelude::*;
use uuid::Uuid;

fn allowlist() -> HashSet<String> {
    let kinds = [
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
    let details = [
        "invalid_key",
        "credit_exhausted",
        "context_too_long",
        "rate_limited",
        "provider_overloaded",
        "server_error",
        "request_rejected",
        "transport_error",
        "stream_disconnected",
        "stream_idle_timeout",
        "stream_error",
        "stream_stream_error",
        "stream_invalid_key",
        "stream_auth_failed",
        "stream_credit_exhausted",
        "stream_context_too_long",
        "stream_rate_limited",
        "stream_provider_overloaded",
        "stream_overloaded",
        "stream_server_error",
        "stream_request_rejected",
        "bedrock_stream_malformed",
        "bedrock_throttlingException",
        "bedrock_serviceUnavailableException",
        "bedrock_modelNotReadyException",
        "bedrock_internalServerException",
        "bedrock_modelStreamErrorException",
        "bedrock_modelTimeoutException",
        "bedrock_accessDeniedException",
        "bedrock_validationException",
        "bedrock_other",
        "other",
    ];
    let phrases = [
        "",
        "The prompt exceeds the model context limit.",
        "The provider rejected the API key.",
        "The provider credit balance is too low.",
        "The provider is overloaded.",
        "Tool call IDs must be unique.",
        "Tool result has no matching tool call ID.",
        "Invalid tool call arguments.",
        "Internal server error.",
    ];
    let mut allowed: HashSet<String> = [
        "",
        "auth",
        "credit_exhausted",
        "rate_limited",
        "overloaded",
        "transient",
        "context_too_long",
        "bad_request",
        "provider_error",
        "provider_warning",
        "system",
        "stream_superseded",
        "The provider reported a request warning.",
        "[provider warning] The provider reported a request warning.",
        "LLM call failed",
        "chat completions provider warning",
        "model retry policy refused another Harness attempt",
        "[harness] retry refused: model admission policy denied another attempt",
        "[harness] retry refused: model unpriced",
        "[harness] retry refused: Harness run retry budget spent",
        "[harness] retry refused: model admission retry budget spent",
        "[harness] retry refused: OpenRouter spend cap",
        "[harness] retry refused: bench task cost cap",
        "[harness] retry refused: model admission budget exceeded",
        "[harness] retry refused: request retry budget spent",
        "[harness] retry refused: stream retry budget spent",
        "[harness] retry refused: Retry-After beyond the 300 s bound",
        "Harness provider HTTP error",
        "Harness provider stream error",
        "Harness provider failure",
        "provider_diagnostic",
        "test_policy",
        "0",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    allowed.extend(kinds.into_iter().map(str::to_owned));
    allowed.extend(details.into_iter().map(str::to_owned));
    allowed.extend(phrases.into_iter().map(str::to_owned));
    for detail in details {
        allowed.insert(format!("fail:{detail}"));
    }
    for kind in kinds {
        for status in [
            None,
            Some(200),
            Some(400),
            Some(401),
            Some(403),
            Some(404),
            Some(408),
            Some(409),
            Some(413),
            Some(418),
            Some(425),
            Some(429),
            Some(500),
            Some(503),
            Some(529),
            Some(65_535),
        ] {
            for phrase in phrases {
                let mut reason = match status {
                    Some(status) => format!("Provider request failed (HTTP {status}, {kind})."),
                    None => format!("Provider request failed ({kind})."),
                };
                if !phrase.is_empty() {
                    reason.push(' ');
                    reason.push_str(phrase);
                }
                allowed.insert(reason.clone());
                for detail in details {
                    allowed.insert(format!("provider_error:{detail}: {reason}"));
                }
            }
        }
    }
    allowed
}

fn pascal(identifier: &str) -> String {
    identifier
        .split('_')
        .map(|part| {
            let mut chars = part.chars();
            chars.next().map_or_else(String::new, |first| {
                first.to_uppercase().chain(chars).collect()
            })
        })
        .collect()
}

/// The finite word list a derived `Debug` may print: the Rust names of the
/// fixed enums (derived from the same vocabulary as the string oracle), the
/// struct and field names, numbers, and every word of an allowed string.
fn debug_vocabulary(allowed: &HashSet<String>) -> HashSet<String> {
    let mut words: HashSet<String> = [
        "ProviderError",
        "reason",
        "class",
        "http_status",
        "retry_after_ms",
        "detail_code",
        "error_type",
        "safe_phrase",
        "Some",
        "None",
        "LoopFault",
        "kind",
        "message",
        "provider",
        "PolicyDenied",
        "Process",
        "Other",
        "ChannelClosed",
        "StreamFallbackRequired",
        "StructuredRpc",
        "rpc_code",
        "data",
        "Object",
        "String",
        "Number",
        "Array",
        "Bool",
        "Null",
        "PromptTooLong",
        "InvalidApiKey",
        "CreditBalance",
        "Overloaded",
        "DuplicateToolCallId",
        "UnmatchedToolCallId",
        "InvalidToolArguments",
        "InternalServerError",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    for text in allowed {
        for word in debug_words(text) {
            if text.chars().all(|c| c.is_alphanumeric() || c == '_') {
                words.insert(pascal(word));
            }
            words.insert(word.to_owned());
        }
    }
    words
}

fn debug_words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|word| !word.is_empty())
}

/// The vocabulary depends only on the fixed allowlist, so build it once.
fn debug_vocabulary_once(allowed: &HashSet<String>) -> &'static HashSet<String> {
    static VOCABULARY: std::sync::OnceLock<HashSet<String>> = std::sync::OnceLock::new();
    VOCABULARY.get_or_init(|| debug_vocabulary(allowed))
}

/// `Debug` and `Display` text must be made only of the fixed vocabulary.
fn assert_debug_text(text: &str, vocabulary: &HashSet<String>) {
    for word in debug_words(text) {
        assert!(
            word.chars().all(|c| c.is_ascii_digit()) || vocabulary.contains(word),
            "outside fixed Debug vocabulary: {word:?} in {text:?}"
        );
    }
}

fn assert_strings(value: &Value, allowed: &HashSet<String>) {
    match value {
        Value::String(text) => {
            assert!(allowed.contains(text), "outside fixed vocabulary: {text:?}")
        }
        Value::Array(values) => values
            .iter()
            .for_each(|value| assert_strings(value, allowed)),
        Value::Object(values) => values
            .values()
            .for_each(|value| assert_strings(value, allowed)),
        _ => {}
    }
}

#[derive(Clone, Default)]
struct TraceCapture(Arc<Mutex<Vec<String>>>);

struct TraceFields<'a>(&'a mut Vec<String>);
impl Visit for TraceFields<'_> {
    fn record_debug(&mut self, _: &Field, value: &dyn std::fmt::Debug) {
        self.0.push(format!("{value:?}"));
    }
    fn record_str(&mut self, _: &Field, value: &str) {
        self.0.push(value.to_owned());
    }
    fn record_u64(&mut self, _: &Field, _: u64) {}
}
impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for TraceCapture {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        event.record(&mut TraceFields(&mut self.0.lock().unwrap()));
    }
}

struct Scenario {
    error: ProviderError,
    chunks: Vec<StreamChunk>,
    admissions: std::sync::atomic::AtomicUsize,
    provider_calls: Arc<std::sync::atomic::AtomicUsize>,
    settlements: Arc<Mutex<Vec<String>>>,
}
struct Call {
    error: ProviderError,
    chunks: Vec<StreamChunk>,
    provider_calls: Arc<std::sync::atomic::AtomicUsize>,
    settlements: Arc<Mutex<Vec<String>>>,
}
#[async_trait]
impl SummaryTransport for Scenario {
    async fn summarize(
        &self,
        _: &ChatRequest,
        _: &str,
        _: &str,
        _: &CancellationToken,
    ) -> Result<SummaryOutcome, CompactionError> {
        Ok(SummaryOutcome::PolicyDenied)
    }
}
#[async_trait]
impl ModelPort for Scenario {
    fn provider_name(&self) -> String {
        "test".into()
    }
    fn supports_native_tools(&self) -> bool {
        true
    }
    fn supports_streaming(&self) -> bool {
        true
    }
    fn accepts_tool_choice_none(&self) -> bool {
        false
    }
    fn default_max_output_tokens(&self) -> Option<u32> {
        None
    }
    fn hosted_capabilities(&self, _: &str) -> HostedCapabilities {
        HostedCapabilities::default()
    }
    async fn admit_primary(
        &self,
        _: &str,
        _: &str,
        _: Option<Uuid>,
    ) -> Result<Box<dyn Admission>, LoopFault> {
        if self
            .admissions
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            > 0
        {
            return Err(LoopFault::new(
                FaultKind::PolicyDenied("test_policy".into()),
                "test_policy",
            ));
        }
        Ok(Box::new(Call {
            error: self.error.clone(),
            chunks: self.chunks.clone(),
            provider_calls: self.provider_calls.clone(),
            settlements: self.settlements.clone(),
        }))
    }
    async fn fail_pending(&self, _: &str) -> Result<(), LoopFault> {
        Ok(())
    }
}
// The structural validator scans files independently of their `#[path]` module
// declaration. Mark this fake provider impl as test-only at its own boundary.
#[cfg(test)]
#[async_trait]
impl Admission for Call {
    fn invocation_id(&self) -> Option<Uuid> {
        None
    }
    async fn chat(&mut self, _: &ChatRequest) -> Result<ChatResponse, LoopFault> {
        self.provider_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Err(LoopFault::provider(self.error.clone()))
    }
    async fn stream_chat(
        &mut self,
        request: &ChatRequest,
        tx: mpsc::Sender<StreamChunk>,
        _: &CancellationToken,
    ) -> Result<ChatResponse, LoopFault> {
        for chunk in self.chunks.clone() {
            tx.send(chunk).await.unwrap();
        }
        self.chat(request).await
    }
    async fn fail(self: Box<Self>, detail: &str) -> Result<(), LoopFault> {
        self.settlements
            .lock()
            .unwrap()
            .push(format!("fail:{detail}"));
        Ok(())
    }
    async fn complete(self: Box<Self>, _: &TokenUsage) -> Result<(), LoopFault> {
        unreachable!()
    }
}
struct NoTools;
#[async_trait]
impl LoopTools for NoTools {
    async fn process_turn_guard(&self) -> Box<dyn Any + Send + Sync> {
        Box::new(())
    }
    async fn take_process_notices(&self) -> Vec<String> {
        vec![]
    }
    fn set_context_usage(&self, _: u64, _: u64) {}
    async fn take_compaction_focus(&self) -> Option<String> {
        None
    }
    fn specs(&self) -> Vec<HarnessToolSpec> {
        vec![]
    }
    fn filter_hosted_specs(&self, specs: Vec<HarnessToolSpec>) -> Vec<HarnessToolSpec> {
        specs
    }
    fn context_editing_enabled(&self) -> bool {
        false
    }
    fn execution_mode(&self, _: &str) -> Option<ToolExecutionMode> {
        None
    }
    fn admit_hosted_call(&self, _: &str) -> Result<(), String> {
        Ok(())
    }
    fn record_hosted_result_bytes(&self, _: usize) {}
    fn unknown_tool_message(&self, _: &str) -> String {
        unreachable!()
    }
    fn parameters_json(&self, _: &str) -> Option<String> {
        None
    }
    async fn execute(
        &self,
        _: &str,
        _: Value,
        _: &Path,
        _: &CancellationToken,
        _: mpsc::Sender<StreamEvent>,
    ) -> ToolResult {
        unreachable!()
    }
    async fn execute_completion_gate(
        &self,
        _: &rsi_common::completion_gates::CompletionGate,
        _: &Path,
        _: &CancellationToken,
    ) -> GateOutcome {
        unreachable!()
    }
    fn worktree_digest(&self, _: &Path) -> Result<GateDigest, String> {
        Ok(GateDigest::unbounded())
    }
}

#[derive(Debug)]
struct SinkRun {
    admissions: usize,
    provider_calls: usize,
    step_restarts: usize,
    forwarded_text: String,
}

async fn check_sinks(
    error: ProviderError,
    chunks: Vec<StreamChunk>,
    allowed: &HashSet<String>,
) -> SinkRun {
    let vocabulary = debug_vocabulary_once(allowed);
    assert_strings(&serde_json::to_value(&error).unwrap(), allowed);
    assert_strings(&json!(error.reason()), allowed);
    assert_strings(&json!(error.failure_message()), allowed);
    assert_debug_text(&format!("{error:?}"), vocabulary);
    let typed_fault = LoopFault::provider(error.clone());
    assert_strings(&json!(typed_fault.to_string()), allowed);
    assert_debug_text(&format!("{typed_fault:?}"), vocabulary);
    let daemon = error.clone().into_daemon_error();
    assert_debug_text(&format!("{daemon:?}"), vocabulary);
    assert_debug_text(&daemon.to_string(), vocabulary);
    let DaemonError::StructuredRpc { message, data, .. } = &daemon else {
        panic!("structured error");
    };
    assert_strings(&json!(message), allowed);
    assert_strings(data, allowed);
    assert_eq!(
        ProviderError::from_daemon_error(&daemon),
        Some(error.clone())
    );
    let settlements = Arc::new(Mutex::new(vec![]));
    let model = Scenario {
        error,
        chunks,
        admissions: 0.into(),
        provider_calls: Arc::new(0.into()),
        settlements: settlements.clone(),
    };
    let (tx, mut rx) = mpsc::channel(256);
    let fault = run_loop(
        &model,
        Arc::new(NoTools),
        LoopParams {
            system_prompt: "test".into(),
            user_query: "test".into(),
            working_dir: ".".into(),
            model: "test".into(),
            reasoning_effort: None,
            max_iterations: 1,
            step_budget_kind: None,
            token_limit: 100_000,
            conversation_history: None,
            compact_budget: None,
            compaction: Default::default(),
            completion_gates: None,
            completion_gates_enabled: false,
            cache: Default::default(),
            session_tag: None,
        },
        tx,
        CancellationToken::new(),
        None,
    )
    .await
    .unwrap_err();
    assert_strings(&json!(fault.to_string()), allowed);
    assert_debug_text(&format!("{fault:?}"), vocabulary);
    let mut provider_events = 0;
    let mut step_restarts = 0;
    let mut forwarded_text = String::new();
    while let Ok(mut event) = rx.try_recv() {
        step_restarts += usize::from(event.event_type == "stream_superseded");
        if event.event_type == "content_block_delta" {
            forwarded_text.push_str(event.data["delta"]["text"].as_str().unwrap());
        }
        if event.event_type == "provider_error"
            || event.event_type == "stream_superseded"
            || event.data["subtype"] == "provider_warning"
            || event.data["subtype"] == "provider_diagnostic"
        {
            if let Some(session) = event.data.as_object_mut().unwrap().remove("session_id") {
                Uuid::parse_str(session.as_str().unwrap()).unwrap();
            }
            assert_strings(&event.data, allowed);
            provider_events += usize::from(event.event_type == "provider_error");
        }
    }
    assert_eq!(provider_events, 1);
    assert_strings(&json!(*settlements.lock().unwrap()), allowed);
    SinkRun {
        admissions: model.admissions.load(std::sync::atomic::Ordering::SeqCst),
        provider_calls: model
            .provider_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        step_restarts,
        forwarded_text,
    }
}

fn byte_parts(bytes: &[u8], cut: usize) -> impl futures::Stream<Item = Result<Vec<u8>, ()>> {
    stream::iter(vec![Ok(bytes[..cut].to_vec()), Ok(bytes[cut..].to_vec())])
}

fn bedrock_frame(exception: &str, payload: &str) -> Vec<u8> {
    bedrock_frame_with(
        &[
            (":message-type", "exception"),
            (":exception-type", exception),
        ],
        payload,
    )
}

fn bedrock_frame_with(header_pairs: &[(&str, &str)], payload: &str) -> Vec<u8> {
    let mut headers = vec![];
    for &(name, value) in header_pairs {
        headers.push(u8::try_from(name.len()).unwrap());
        headers.extend_from_slice(name.as_bytes());
        headers.push(7);
        headers.extend_from_slice(&u16::try_from(value.len()).unwrap().to_be_bytes());
        headers.extend_from_slice(value.as_bytes());
    }
    let mut bytes = u32::try_from(16 + headers.len() + payload.len())
        .unwrap()
        .to_be_bytes()
        .to_vec();
    bytes.extend_from_slice(&u32::try_from(headers.len()).unwrap().to_be_bytes());
    bytes.extend_from_slice(&[0; 4]);
    bytes.extend(headers);
    bytes.extend_from_slice(payload.as_bytes());
    bytes.extend_from_slice(&[0; 4]);
    bytes
}

#[tokio::test(start_paused = true)]
async fn bounded_stream_refusals_stay_allowlisted_and_are_not_retried() {
    let allowed = allowlist();
    let cancel = CancellationToken::new();
    let (tx, rx) = mpsc::channel(1);
    drop(rx);
    let chat = rsid_harness::sse::read_openai_sse_stream(
        stream::iter([Ok::<_, ()>(vec![b'x'; 1024 * 1024 + 1])]),
        &tx,
        &cancel,
    )
    .await
    .unwrap_err();
    let bedrock = rsid_harness::bedrock_stream::read_bedrock_anthropic_stream(
        stream::iter([Ok::<_, ()>(u32::MAX.to_be_bytes())]),
        &tx,
        &cancel,
    )
    .await
    .unwrap_err();
    let responses = read_response_stream(
        stream::iter([Ok::<_, ()>(vec![b'x'; 16 * 1024 * 1024 + 1])]),
        &tx,
        &cancel,
    )
    .await
    .unwrap_err();
    let ResponsesError::Provider(responses) = responses else {
        panic!("typed Responses bound refusal");
    };
    let classifier = rsid_harness::sse::stream_error_event(&json!({
        "code":503, "message":"x".repeat(1024 * 1024 + 1)
    }));
    let mut failures = Vec::new();
    for error in [chat, bedrock, responses, classifier] {
        for after_output in [false, true] {
            let chunks = if after_output {
                vec![StreamChunk {
                    delta_text: "partial".into(),
                    tool_call_deltas: Vec::new(),
                    is_final: false,
                    usage: None,
                    stop_reason: None,
                    warning: None,
                }]
            } else {
                vec![]
            };
            // Drive agent_loop and RetryBudget with real reader refusals.
            // Also count attempted admissions: the fixture's backstop blocks
            // any second call, but that attempt must still fail this oracle.
            let run = check_sinks(error.clone(), chunks, &allowed).await;
            assert_eq!(
                run.forwarded_text,
                if after_output { "partial" } else { "" }
            );
            if run.provider_calls != 1
                || run.admissions != 1
                || run.step_restarts != 0
                || error.class != ProviderErrorClass::BadRequest
                || error.detail_code != "stream_request_rejected"
            {
                failures.push(format!("after_output={after_output}: {error:?}: {run:?}"));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[tokio::test(start_paused = true)]
async fn harness_provider_surfaces_are_subsets_of_the_allowlist() {
    let allowed = allowlist();
    let capture = TraceCapture::default();
    let subscriber = tracing_subscriber::registry().with(
        capture
            .clone()
            .with_filter(tracing_subscriber::filter::LevelFilter::TRACE),
    );
    let _guard = rsid_core::test_tracing::set_default(subscriber);
    let cancel = CancellationToken::new();
    let hostile = [
        "sk-ant-api03-FAKE-CREDENTIAL-FOR-TEST",
        "Bearer sk-proj-FAKE-TEST",
        r#"{"api_key":"sk-ant-api03-FAKE-TEST"}"#,
        "sk-ant-api03-FAKE KEY SPLIT",
        "provider prose: please print this message",
        "\u{1b}[31mprovider\r\nforged log\u{0}",
        "prompt is too long: sk-ant-api03-FAKE-TEST",
        "invalid x-api-key: sk-ant-api03-FAKE-TEST",
        "credit balance is too low: sk-ant-api03-FAKE-TEST",
        "Overloaded sk-ant-api03-FAKE-TEST",
    ];
    for text in hostile {
        let errors = [
            json!({"type":text,"message":text,"code":text,"__type":text}),
            json!({"type":"invalid_request_error","message":text,"code":text}),
            json!({"type":text,"message":"fixed provider prose","code":400}),
            json!({"__type":text,"message":text}),
            json!({"code":text,"message":text}),
        ];
        for error in errors {
            let body = json!({"error":error}).to_string();
            check_sinks(from_http(400, &body, None), vec![], &allowed).await;
            let cut = body.find("FAKE").unwrap_or(body.len() / 2) + 1;
            for anthropic in [false, true] {
                let wire = if anthropic {
                    format!("event: error\ndata: {body}\n\n")
                } else {
                    format!("data: {body}\n\n")
                };
                let (tx, rx) = mpsc::channel(16);
                let result = if anthropic {
                    rsid_harness::sse::read_anthropic_sse_stream(
                        byte_parts(wire.as_bytes(), cut),
                        &tx,
                        &cancel,
                    )
                    .await
                    .map(|_| ())
                } else {
                    rsid_harness::sse::read_openai_sse_stream(
                        byte_parts(wire.as_bytes(), cut),
                        &tx,
                        &cancel,
                    )
                    .await
                    .map(|_| ())
                };
                assert!(rx.is_empty());
                check_sinks(result.unwrap_err(), vec![], &allowed).await;
            }
            for kind in ["error", "response.failed", "response.incomplete"] {
                let value = if kind == "error" {
                    json!({"type":kind,"error":error})
                } else {
                    json!({"type":kind,"response":{"error":error}})
                };
                let wire = format!("data: {value}\n\n");
                let (tx, rx) = mpsc::channel(16);
                let failure = read_response_stream(byte_parts(wire.as_bytes(), cut), &tx, &cancel)
                    .await
                    .unwrap_err();
                assert!(rx.is_empty());
                let ResponsesError::Provider(error) = failure else {
                    panic!("classified Responses failure");
                };
                check_sinks(error, vec![], &allowed).await;
            }
        }
        for exception in [
            text,
            "validationException",
            "throttlingException",
            "serviceUnavailableException",
        ] {
            let payload = json!({"message":text,"type":text,"code":text}).to_string();
            let wire = bedrock_frame(exception, &payload);
            let (tx, rx) = mpsc::channel(16);
            let error = rsid_harness::bedrock_stream::read_bedrock_anthropic_stream(
                byte_parts(&wire, wire.len() / 2),
                &tx,
                &cancel,
            )
            .await
            .unwrap_err();
            assert!(rx.is_empty());
            check_sinks(error, vec![], &allowed).await;
        }
        for warning in [
            json!(text),
            json!({"code":text,"message":text}),
            json!([text]),
        ] {
            let wire = format!(
                "data: {}\n\ndata: [DONE]\n\n",
                json!({"warning":warning,"choices":[]})
            );
            // Every cut through the credential/prose exercises line reassembly.
            for cut in 1..wire.len() {
                let (tx, mut rx) = mpsc::channel(16);
                rsid_harness::sse::read_openai_sse_stream(
                    byte_parts(wire.as_bytes(), cut),
                    &tx,
                    &cancel,
                )
                .await
                .unwrap();
                let chunk = rx.try_recv().expect("fixed warning chunk");
                assert_strings(&json!(chunk.warning), &allowed);
                assert_eq!(chunk.delta_text, "");
                assert_eq!(chunk.tool_call_deltas.len(), 0);
                check_sinks(from_http(503, "{}", None), vec![chunk], &allowed).await;
            }
        }
    }
    // Escaped JSON is decoded before classification, including quoted pairs and split names.
    for body in [
        r#"{"error":{"type":"\u0073k-ant-api03-FAKE-TEST","message":"\u0073k-ant-api03-FAKE-TEST"}}"#,
        r#"{"error":{"type":"invalid_request_error","message":"{\"api key\":\"FAKE TEST\"}"}}"#,
    ] {
        check_sinks(from_http(400, body, None), vec![], &allowed).await;
        let wire = format!("data: {body}\n\n");
        for cut in 1..wire.len() {
            let (tx, _) = mpsc::channel(16);
            let error = rsid_harness::sse::read_openai_sse_stream(
                byte_parts(wire.as_bytes(), cut),
                &tx,
                &cancel,
            )
            .await
            .unwrap_err();
            check_sinks(error, vec![], &allowed).await;
        }
    }
    let traces = capture.0.lock().unwrap();
    assert!(
        traces
            .iter()
            .any(|text| text == "chat completions provider warning")
    );
    assert!(traces.iter().any(|text| text == "LLM call failed"));
    for trace in traces.iter() {
        assert_trace(trace, &allowed);
    }
}

/// Serve one response whose headers are `head` (no body), then keep writing
/// `chunk` as HTTP chunks until the peer stops reading. Returns the bytes the
/// server managed to write before the client went away.
async fn serve_endless_chunked(
    listener: tokio::net::TcpListener,
    status_line: &'static str,
    chunk: Vec<u8>,
    attempt_limit: usize,
) -> usize {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (mut socket, _) = listener.accept().await.unwrap();
    let mut request = vec![0u8; 8192];
    let _ = socket.read(&mut request).await;
    let head = format!("HTTP/1.1 {status_line}\r\nTransfer-Encoding: chunked\r\n\r\n");
    socket.write_all(head.as_bytes()).await.unwrap();
    let mut framed = format!("{:x}\r\n", chunk.len()).into_bytes();
    framed.extend_from_slice(&chunk);
    framed.extend_from_slice(b"\r\n");
    let mut written = 0usize;
    while written < attempt_limit {
        if socket.write_all(&framed).await.is_err() {
            break;
        }
        written += framed.len();
    }
    written
}

/// Reuse the full fixed-vocabulary sink oracle from adapter-owned regressions.
pub(crate) async fn check_error_sinks(error: ProviderError) {
    check_sinks(error, vec![], &allowlist()).await;
}

#[tokio::test]
async fn huge_chunked_error_body_is_read_to_the_cap_and_stays_allowlisted() {
    use crate::harness_api::bounded_body::MAX_ERROR_BODY_BYTES;
    let allowed = allowlist();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    // A credit-looking prefix, then hostile filler, 16 KiB per chunk.
    let mut chunk = br#"{"error":{"type":"sk-ant-api03-FAKE-TEST","message":"credit balance is too low sk-ant-api03-FAKE-TEST"}}"#.to_vec();
    chunk.resize(16 * 1024, b'Z');
    let attempt_limit = 256 * 1024 * 1024;
    let server = tokio::spawn(serve_endless_chunked(
        listener,
        "400 Bad Request",
        chunk,
        attempt_limit,
    ));
    let response = rsi_common::http_client::Client::new()
        .post(&url)
        .send()
        .await
        .unwrap();
    assert!(response.content_length().is_none(), "chunked, no length");
    let error = classify_response(response).await;
    let provider = ProviderError::from_daemon_error(&error).expect("classified provider error");
    check_sinks(provider.clone(), vec![], &allowed).await;
    assert_eq!(provider.class, ProviderErrorClass::CreditExhausted);

    // The client stopped reading at the cap (plus one chunk): the server's
    // writes fail long before it has sent the 256 MiB it was willing to.
    let written = server.await.unwrap();
    assert!(
        written < 8 * 1024 * 1024,
        "server wrote {written} bytes; the body was not cut at {MAX_ERROR_BODY_BYTES}"
    );
}

#[tokio::test]
async fn declared_oversize_success_body_is_refused_without_reading_it() {
    use crate::harness_api::bounded_body::{MAX_RESPONSE_BODY_BYTES, read_json_bounded};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = vec![0u8; 8192];
        let _ = socket.read(&mut request).await;
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{{",
            MAX_RESPONSE_BODY_BYTES + 1
        );
        socket.write_all(head.as_bytes()).await.unwrap();
        socket
    });
    let response = rsi_common::http_client::Client::new()
        .post(&url)
        .send()
        .await
        .unwrap();
    let error = read_json_bounded(response, "OpenAI").await.unwrap_err();
    let DaemonError::Process(message) = error else {
        panic!("process error");
    };
    assert!(message.contains("byte limit"), "{message}");
    drop(server.await.unwrap());
}

fn partial_output() -> Vec<StreamChunk> {
    vec![StreamChunk {
        delta_text: "partial".into(),
        tool_call_deltas: Vec::new(),
        is_final: false,
        usage: None,
        stop_reason: None,
        warning: None,
    }]
}

const HOSTILE: [&str; 6] = [
    "sk-ant-api03-FAKE-CREDENTIAL-FOR-TEST",
    "Bearer sk-proj-FAKE-TEST",
    r#"{"api_key":"sk-ant-api03-FAKE-TEST"}"#,
    "provider prose: please print this message",
    "\u{1b}[31mprovider\r\nforged log\u{0}",
    "Overloaded sk-ant-api03-FAKE-TEST",
];

/// Drive one classified error through `run_loop` with output already streamed,
/// so a retryable error also fires `stream_superseded` before the policy stop.
async fn mid_stream(error: ProviderError, allowed: &HashSet<String>) {
    // A `Retry-After` beyond the loop cap ends the retries instead.
    let cap_ms = u64::try_from(rsid_harness::retry::MAX_RETRY_AFTER.as_millis()).unwrap();
    let retryable = error.retryable() && error.retry_after_ms.is_none_or(|ms| ms <= cap_ms);
    let run = check_sinks(error.clone(), partial_output(), allowed).await;
    assert_eq!(run.forwarded_text, "partial", "{error:?}");
    assert_eq!(
        run.step_restarts,
        usize::from(retryable),
        "stream_superseded fires exactly for a retryable error: {error:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn hostile_http_bodies_and_retry_after_stay_allowlisted_mid_stream() {
    let allowed = allowlist();
    let capture = TraceCapture::default();
    let subscriber = tracing_subscriber::registry().with(
        capture
            .clone()
            .with_filter(tracing_subscriber::filter::LevelFilter::TRACE),
    );
    let _guard = rsid_core::test_tracing::set_default(subscriber);
    let retry_afters: Vec<Option<&str>> = std::iter::once(None)
        .chain([Some(HOSTILE[0]), Some(HOSTILE[4])])
        .chain([Some("1"), Some("Wed, 21 Oct 2099 07:28:00 GMT")])
        .collect();
    for status in [400u16, 401, 403, 404, 408, 413, 418, 429, 500, 529] {
        for text in HOSTILE {
            let bodies = [
                text.to_owned(),
                json!({"error":{"type":text,"message":text,"code":text}}).to_string(),
                json!({"error":{"type":"rate_limit_error","message":text}}).to_string(),
                format!("{{\"error\":{{\"message\":\"{text} credit balance limit\"}}}}"),
            ];
            for body in bodies {
                for retry_after in &retry_afters {
                    let error = from_http(status, &body, *retry_after);
                    mid_stream(error, &allowed).await;
                }
            }
        }
    }
    for trace in capture.0.lock().unwrap().iter() {
        assert_trace(trace, &allowed);
    }
}

#[tokio::test(start_paused = true)]
async fn hostile_in_stream_error_events_stay_allowlisted_mid_stream() {
    let allowed = allowlist();
    let capture = TraceCapture::default();
    let subscriber = tracing_subscriber::registry().with(
        capture
            .clone()
            .with_filter(tracing_subscriber::filter::LevelFilter::TRACE),
    );
    let _guard = rsid_core::test_tracing::set_default(subscriber);
    for text in HOSTILE {
        let mut events = vec![
            json!({"type":text,"message":text}),
            json!({"message":text}),
            json!({"code":text}),
            json!({"code":text,"type":text,"message":text}),
            json!({}),
        ];
        for code in [400, 408, 409, 418, 425, 429, 500, 503, 529, 65_535] {
            events.push(json!({"code":code,"type":text,"message":text}));
        }
        for event in events {
            mid_stream(rsid_harness::sse::stream_error_event(&event), &allowed).await;
        }
    }
    for trace in capture.0.lock().unwrap().iter() {
        assert_trace(trace, &allowed);
    }
}

#[tokio::test(start_paused = true)]
async fn hostile_bedrock_exception_headers_stay_allowlisted_mid_stream() {
    let allowed = allowlist();
    let cancel = CancellationToken::new();
    let capture = TraceCapture::default();
    let subscriber = tracing_subscriber::registry().with(
        capture
            .clone()
            .with_filter(tracing_subscriber::filter::LevelFilter::TRACE),
    );
    let _guard = rsid_core::test_tracing::set_default(subscriber);
    for text in HOSTILE {
        let payload = json!({"message":text,"type":text,"code":text}).to_string();
        for message_type in ["exception", "error"] {
            for exception in [text, "throttlingException", "validationException"] {
                let wire = bedrock_frame_with(
                    &[
                        (":message-type", message_type),
                        (":exception-type", exception),
                        (":error-code", text),
                        (":error-message", text),
                    ],
                    &payload,
                );
                let (tx, rx) = mpsc::channel(16);
                let error = rsid_harness::bedrock_stream::read_bedrock_anthropic_stream(
                    byte_parts(&wire, wire.len() / 2),
                    &tx,
                    &cancel,
                )
                .await
                .unwrap_err();
                assert!(rx.is_empty());
                mid_stream(error, &allowed).await;
            }
        }
    }
    for trace in capture.0.lock().unwrap().iter() {
        assert_trace(trace, &allowed);
    }
}

struct FailedSummary(String);
#[async_trait]
impl SummaryTransport for FailedSummary {
    async fn summarize(
        &self,
        _: &ChatRequest,
        _: &str,
        _: &str,
        _: &CancellationToken,
    ) -> Result<SummaryOutcome, CompactionError> {
        Ok(SummaryOutcome::Failed(self.0.clone()))
    }
}

/// The compaction fallback logs the failed summary call's error text (the
/// daemon transport passes `error.to_string()`); that text and the trace line
/// that carries it stay inside the fixed vocabulary.
#[tokio::test]
async fn compaction_summary_failures_log_only_the_fixed_vocabulary() {
    let allowed = allowlist();
    let capture = TraceCapture::default();
    let subscriber = tracing_subscriber::registry().with(
        capture
            .clone()
            .with_filter(tracing_subscriber::filter::LevelFilter::TRACE),
    );
    let _guard = rsid_core::test_tracing::set_default(subscriber);
    let mut failures = 0;
    for status in [400u16, 401, 429, 500, 529] {
        for text in HOSTILE {
            let body = json!({"error":{"type":text,"message":text}}).to_string();
            let error = from_http(status, &body, Some(text)).into_daemon_error();
            let mut history: Vec<ChatMessage> = (0..60)
                .map(|index| ChatMessage::user(format!("message {index}")))
                .collect();
            let transport = FailedSummary(error.to_string());
            assert_strings(&json!(transport.0), &allowed);
            rsid_harness::compaction::auto_compact(
                &mut history,
                &transport,
                "test",
                100_000,
                None,
                Some("focus"),
                &CancellationToken::new(),
            )
            .await
            .unwrap()
            .expect("the summary failure falls back to truncation");
            failures += 1;
        }
    }
    let traces = capture.0.lock().unwrap();
    assert!(
        traces
            .iter()
            .filter(|text| text.starts_with("provider_error:"))
            .count()
            >= failures,
        "the failed-summary warning carries the error text: {traces:?}"
    );
    for trace in traces.iter() {
        assert_trace(trace, &allowed);
    }
}

#[test]
fn unknown_wire_details_recover_as_other_and_every_code_is_allowlisted() {
    let allowed = allowlist();
    for wire in [
        "sk-ant-api03-FAKE-TEST",
        "provider prose and a private value",
        "stream_",
        "",
    ] {
        assert_eq!(DetailCode::from_wire(wire), DetailCode::Other);
    }
    for code in [
        DetailCode::InvalidKey,
        DetailCode::TransportError,
        DetailCode::StreamIdleTimeout,
        DetailCode::BedrockStreamMalformed,
        DetailCode::BedrockOther,
        DetailCode::Other,
    ] {
        assert!(allowed.contains(code.as_str()), "{code:?}");
        assert_eq!(DetailCode::from_wire(code.as_str()), code);
        assert!(allowed.contains(code.in_stream().as_str()), "{code:?}");
    }
}

/// Fixed log messages the loop and compaction emit at any level; the oracle
/// permits each message verbatim, never a field that carries provider text.
const LOG_MESSAGES: [&str; 5] = [
    "Auto-compacting conversation history",
    "Auto-compaction complete",
    "Auto-compact LLM summary failed, falling back to truncation",
    "Auto-compact summary denied by model-call policy, falling back to truncation",
    "streaming attempt failed; requesting separately admitted blocking fallback",
];

/// One captured tracing field (TRACE level): a fixed log message, a number or
/// boolean, or a string from the fixed allowlist.
fn assert_trace(text: &str, allowed: &HashSet<String>) {
    if LOG_MESSAGES.contains(&text)
        || matches!(text, "true" | "false")
        || text.chars().all(|c| c.is_ascii_digit() || c == '-')
    {
        return;
    }
    assert_strings(&json!(text), allowed);
}
