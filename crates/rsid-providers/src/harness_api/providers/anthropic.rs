//! Anthropic Messages API provider.
//!
//! Makes direct HTTP calls to `{base_url}/v1/messages` using reqwest, or to
//! Amazon Bedrock's `InvokeModel` for Bedrock Claude model IDs (same Messages
//! body with `anthropic_version` instead of `model`, bearer API key, and an
//! AWS event-stream response).
//! Handles Anthropic-specific request format: system message as top-level field,
//! tool definitions in Anthropic format, and model-appropriate extended thinking.

use crate::error::DaemonError;
use crate::harness_api::api_key::ApiCredential;
use crate::harness_api::bedrock_stream::read_bedrock_anthropic_stream;
use crate::harness_api::bounded_body;
use crate::harness_api::errors::{self, ProviderError, ProviderErrorClass, ProviderErrorExt};
use crate::harness_api::provider::{ApiProvider, Result, RouteCapabilities};
use crate::harness_api::sse::{AccumulatedToolCall, read_anthropic_sse_stream};
use crate::harness_api::types::*;
use rsid_harness::StreamBudget;
use rsid_harness::providers::anthropic as anthropic_wire;
use rsid_harness::providers::anthropic_thinking;
use rsid_harness::route_capabilities::ReasoningField;
use rsid_store::model_control::ModelExecutionCapability;
use serde_json::Value;
use std::collections::BTreeSet;
use std::sync::{Mutex, PoisonError};
use tokio::sync::mpsc;

pub struct AnthropicProvider {
    http: reqwest::Client,
    credential: ApiCredential,
    base_url: String,
    transport: Transport,
    deferred_tool_loading_disabled: bool,
}

/// Where Messages requests go.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Transport {
    /// `{base_url}/v1/messages` with an Anthropic key or OAuth token.
    Direct,
    /// `bedrock-runtime` `InvokeModel` in `region` with a Bedrock API key.
    Bedrock { region: String },
}

use rsid_harness::providers::anthropic::CONTEXT_MANAGEMENT_BETA;

pub(crate) use rsid_store::store_support::provider_defaults::uses_adaptive_thinking;

/// #7542: the endpoints ([`AnthropicProvider::endpoint`]) that refused
/// `defer_loading` or a `tool_reference` in this daemon process. Their routes
/// keep the typed reveal (#7523) for the rest of the process; every other
/// endpoint, Anthropic's own included, keeps deferred loading (#7536).
static DEFERRED_LOADING_REFUSED: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

/// What a 400 body names when it refuses deferred loading (#7542): the tool
/// field or the result block. Anthropic errors carry no param field, so the
/// field name in the message is the narrowest match.
///
/// #7603: the last marker is how the Messages API refuses the shape of a
/// result that carries a `tool_reference` ("Tool definitions/code execution
/// functions cannot be mixed with other content"); it names no field. A
/// request that declared deferred tools and earns it falls back to the typed
/// reveal too, so a shape mismatch degrades the endpoint instead of ending
/// every session on it.
const DEFERRED_LOADING_MARKERS: &[&str] = &[
    "defer_loading",
    "tool_reference",
    "tool reference",
    "cannot be mixed with other content",
];

impl AnthropicProvider {
    pub fn new(explicit_key: Option<&str>) -> Result<Self> {
        let base_url = rsi_common::identity::env_var("ANTHROPIC_API_BASE_URL")
            .unwrap_or_else(|_| "https://api.anthropic.com".into());
        Self::with_credential(
            base_url,
            ApiCredential::for_slot(explicit_key, Some(crate::vault::Slot::Anthropic)),
        )
    }

    /// Build against `base_url` with a per-request credential. Launch still
    /// fails fast when no key resolves now.
    pub fn with_credential(base_url: String, credential: ApiCredential) -> Result<Self> {
        if credential.current().is_none() {
            return Err(Self::missing_key());
        }
        let http = crate::harness_api::net::client()?;

        Ok(Self {
            http,
            credential,
            base_url,
            transport: Transport::Direct,
            deferred_tool_loading_disabled: false,
        })
    }

    /// Claude on Amazon Bedrock in `region`, authenticated with a Bedrock API
    /// key. Launch fails fast when no key resolves now.
    pub fn bedrock(region: String, credential: ApiCredential) -> Result<Self> {
        if credential.current().is_none() {
            return Err(DaemonError::Process(
                "Bedrock API key missing; set it in the RSI key vault or export AWS_BEARER_TOKEN_BEDROCK".into(),
            ));
        }
        let mut provider = Self::with_credential(String::new(), credential)?;
        provider.transport = Transport::Bedrock { region };
        Ok(provider)
    }

    /// Request URL for `model`.
    fn messages_url(&self, model: &str, stream: bool) -> String {
        match &self.transport {
            Transport::Direct => format!("{}/v1/messages", self.base_url),
            Transport::Bedrock { region } => {
                crate::bedrock::runtime_invoke_url(region, model, stream)
            }
        }
    }

    /// #7542: the endpoint a deferred-loading refusal is latched for: the
    /// configured base URL, or the Bedrock runtime region.
    fn endpoint(&self) -> String {
        match &self.transport {
            Transport::Direct => self.base_url.clone(),
            Transport::Bedrock { region } => format!("bedrock-runtime {region}"),
        }
    }

    #[must_use]
    pub fn without_deferred_tool_loading(mut self) -> Self {
        self.deferred_tool_loading_disabled = true;
        self
    }

    fn deferred_loading_refused(&self) -> bool {
        (DEFERRED_LOADING_REFUSED
            .lock()
            .unwrap_or_else(PoisonError::into_inner))
        .contains(&self.endpoint())
    }

    /// The failure of a non-success response. A 400 refusing the deferred
    /// loading the body carried latches this endpoint to the typed reveal, logs
    /// one warning naming it and fails only this attempt, as retryable (#7542,
    /// mirroring #7537 on Responses).
    async fn refused(
        &self,
        resp: reqwest::Response,
        fingerprint: &str,
        body: &Value,
    ) -> DaemonError {
        let status = resp.status().as_u16();
        let (error, raw) = errors::classify_response_body(resp).await;
        let deferring = (body["tools"].as_array().into_iter().flatten())
            .any(|tool| tool.get("defer_loading").is_some());
        if deferring && errors::refuses_wire_feature(status, &raw, DEFERRED_LOADING_MARKERS) {
            let endpoint = self.endpoint();
            let named = match self.transport {
                Transport::Direct => rsi_common::provider_resources::endpoint_origin(&endpoint)
                    .unwrap_or_else(|_| "[redacted endpoint]".into()),
                Transport::Bedrock { .. } => endpoint.clone(),
            };
            if (DEFERRED_LOADING_REFUSED
                .lock()
                .unwrap_or_else(PoisonError::into_inner))
            .insert(endpoint)
            {
                tracing::warn!(
                    endpoint = %named,
                    "Anthropic Messages endpoint refused defer_loading; using the typed reveal"
                );
            }
            return errors::wire_fallback_retry(status);
        }
        if matches!(
            ProviderError::from_daemon_error(&error).map(|error| error.class),
            Some(ProviderErrorClass::CreditExhausted)
        ) {
            self.credential.mark_exhausted(fingerprint, status);
        }
        error
    }

    /// Transport-specific body: Bedrock takes the model from the URL, picks
    /// streaming by operation, and requires its own `anthropic_version`.
    fn transport_body(&self, request: &ChatRequest) -> Value {
        let body = self.build_request_body(request);
        if matches!(self.transport, Transport::Bedrock { .. }) {
            anthropic_wire::bedrock_body(body)
        } else {
            body
        }
    }

    fn missing_key() -> DaemonError {
        DaemonError::Process(
            "No Anthropic API key found. Set it in the RSI key vault or export ANTHROPIC_API_KEY."
                .into(),
        )
    }

    /// Whether this request carries server-side context editing. The edit is
    /// applied by the API to what it is sent; the client never rewrites an
    /// earlier message. Direct Anthropic API only (not Bedrock).
    fn context_editing_active(&self, request: &ChatRequest) -> bool {
        anthropic_wire::context_editing_active(request, &self.route_capabilities(&request.model))
    }

    /// Extra headers for this request: the context-management beta when the
    /// request carries `context_management`, and on the direct API the
    /// thinking-binding beta when `body` carries `thinking.block_binding`
    /// (#7281; Bedrock takes it in the body instead, `bedrock_body`).
    fn beta_headers_for(
        &self,
        request: &ChatRequest,
        body: Option<&Value>,
    ) -> reqwest::header::HeaderMap {
        let mut betas = Vec::new();
        if self.context_editing_active(request) {
            betas.push(CONTEXT_MANAGEMENT_BETA);
        }
        if self.transport == Transport::Direct
            && body.is_some_and(anthropic_thinking::uses_thinking_binding)
        {
            betas.push(anthropic_thinking::THINKING_BINDING_BETA);
        }
        let mut headers = reqwest::header::HeaderMap::new();
        if let Ok(value) = reqwest::header::HeaderValue::from_str(&betas.join(","))
            && !betas.is_empty()
        {
            headers.insert("anthropic-beta", value);
        }
        headers
    }

    /// Build Anthropic-format request body (the wire shape lives in `rsid-harness`).
    fn build_request_body(&self, request: &ChatRequest) -> Value {
        let route = self.route_capabilities(&request.model);
        let adaptive = route.reasoning == ReasoningField::AnthropicAdaptive;
        // #7542: a request built for deferred loading before this endpoint
        // refused it (the retried attempt) goes out as the typed reveal.
        let typed;
        let request = if !route.deferred_tool_loading
            && (request.tools.iter()).any(|tool| tool.kind == HarnessToolSpecKind::Deferred)
        {
            typed = ChatRequest {
                tools: anthropic_wire::typed_reveal_tools(&request.tools, &request.messages),
                ..request.clone()
            };
            &typed
        } else {
            request
        };
        let body = anthropic_wire::build_request_body_with(
            request,
            &anthropic_wire::MessagesWire {
                context_editing_active: anthropic_wire::context_editing_active(request, &route),
                adaptive_thinking: adaptive,
                replay_thinking: route.reasoning_replay,
            },
        );
        rsid_harness::effort_trace::trace_effort_on_wire(
            if adaptive {
                rsid_harness::effort_trace::EffortRoute::AnthropicAdaptive
            } else {
                rsid_harness::effort_trace::EffortRoute::AnthropicBudget
            },
            &body,
        );
        body
    }

    /// Resolved on every request, so a vault rotation applies to the next
    /// request of a live session.
    fn auth_header(&self) -> Result<(&'static str, String, String)> {
        let key = self.credential.current().ok_or_else(Self::missing_key)?;
        let fingerprint = key.fingerprint();
        let key = key.expose();
        // Bedrock API keys and OAuth tokens use Bearer, standard keys use x-api-key
        Ok(
            if key.starts_with("sk-ant-oat01-") || self.transport != Transport::Direct {
                ("Authorization", format!("Bearer {key}"), fingerprint)
            } else {
                ("x-api-key", key.to_owned(), fingerprint)
            },
        )
    }

    fn convert_tool_calls(accumulated: Vec<AccumulatedToolCall>) -> Vec<ToolCall> {
        anthropic_wire::convert_tool_calls(accumulated)
    }
}

#[async_trait::async_trait]
impl ApiProvider for AnthropicProvider {
    async fn chat(
        &self,
        request: &ChatRequest,
        execution: ModelExecutionCapability,
    ) -> Result<ChatResponse> {
        let url = self.messages_url(&request.model, false);
        let mut req_body = self.transport_body(request);
        // Ensure non-streaming
        req_body.as_object_mut().map(|o| o.remove("stream"));

        let (header_name, header_value, fingerprint) = self.auth_header()?;
        let request = self
            .http
            .post(&url)
            .header(header_name, header_value)
            .header("anthropic-version", "2023-06-01")
            .header("content-type", "application/json")
            .headers(self.beta_headers_for(request, Some(&req_body)))
            .json(&req_body)
            .timeout(crate::harness_api::net::total_timeout(false));
        let resp = execution
            .bind_http(
                rsid_store::model_control::registry::RuntimeExecutionRoute::SessionHarnessAnthropicHttp,
                request,
            )
            .send("Anthropic")
            .await
            .map_err(errors::transport)?;

        if !resp.status().is_success() {
            return Err(self.refused(resp, &fingerprint, &req_body).await);
        }

        let json: Value = bounded_body::read_json_bounded(resp, "Anthropic").await?;

        Ok(anthropic_wire::parse_chat_response(&json))
    }

    async fn stream_chat(
        &self,
        request: &ChatRequest,
        chunk_tx: mpsc::Sender<StreamChunk>,
        cancel: &tokio_util::sync::CancellationToken,
        execution: ModelExecutionCapability,
    ) -> Result<ChatResponse> {
        let url = self.messages_url(&request.model, true);
        let mut streaming_request = request.clone();
        streaming_request.stream = true;
        let body = self.transport_body(&streaming_request);

        let (header_name, header_value, fingerprint) = self.auth_header()?;
        let request = self
            .http
            .post(&url)
            .header(header_name, header_value)
            .header("anthropic-version", "2023-06-01")
            .header("content-type", "application/json")
            .headers(self.beta_headers_for(request, Some(&body)))
            .json(&body);
        let resp = execution
            .bind_http(
                rsid_store::model_control::registry::RuntimeExecutionRoute::SessionHarnessAnthropicHttp,
                request,
            )
            .send("Anthropic")
            .await
            .map_err(errors::transport)?;

        if !resp.status().is_success() {
            return Err(self.refused(resp, &fingerprint, &body).await);
        }

        let budget = StreamBudget::for_max_output_tokens(streaming_request.max_tokens);
        let (content, tool_calls, usage, stop_reason, layout) = match self.transport {
            Transport::Direct => read_anthropic_sse_stream(resp, &chunk_tx, cancel, budget).await?,
            Transport::Bedrock { .. } => {
                read_bedrock_anthropic_stream(resp, &chunk_tx, cancel, budget).await?
            }
        };

        // Send final chunk
        let _ = chunk_tx
            .send(StreamChunk {
                delta_text: String::new(),
                tool_call_deltas: Vec::new(),
                is_final: true,
                usage: Some(usage.clone()),
                stop_reason: stop_reason.clone(),
                warning: None,
            })
            .await;

        Ok(ChatResponse {
            content,
            tool_calls: Self::convert_tool_calls(tool_calls),
            usage,
            reasoning_content: anthropic_thinking::thinking_text(layout.as_deref()),
            // #7281: the content blocks in order, thinking included, so the
            // next request of this chain sends the thinking back.
            reasoning_details: layout,
            stop_reason,
        })
    }

    fn supports_native_tools(&self) -> bool {
        true
    }

    fn supports_image_input(&self, model: &str) -> bool {
        crate::provider_capabilities::supports_image_input(model)
    }

    /// Anthropic's hosted server tools and context editing are not offered
    /// through Bedrock; the thinking shape follows the model capability table.
    /// An endpoint that refused deferred loading keeps the typed reveal (#7542).
    fn route_capabilities(&self, model: &str) -> RouteCapabilities {
        let mut route = RouteCapabilities::anthropic_messages(
            self.transport == Transport::Direct,
            model,
            uses_adaptive_thinking(model),
        );
        route.deferred_tool_loading &=
            !self.deferred_tool_loading_disabled && !self.deferred_loading_refused();
        route
    }

    fn name(&self) -> &str {
        "anthropic"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsid_harness::providers::anthropic::{
        BEDROCK_ANTHROPIC_VERSION, context_management_config,
    };
    use rsid_store::model_control::registry::RuntimeExecutionRoute;
    use serde_json::json;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path},
    };

    fn provider() -> AnthropicProvider {
        AnthropicProvider {
            http: rsi_common::http_client::Client::new(),
            credential: ApiCredential::None,
            base_url: String::new(),
            transport: Transport::Direct,
            deferred_tool_loading_disabled: false,
        }
    }

    fn bedrock_provider() -> AnthropicProvider {
        AnthropicProvider {
            transport: Transport::Bedrock {
                region: "us-east-1".into(),
            },
            credential: ApiCredential::Fixed(crate::vault::SecretString::new(
                "bedrock-api-key-test-harness".into(),
            )),
            ..provider()
        }
    }

    #[test]
    fn bedrock_transport_uses_invoke_model_body_url_and_bearer_key() {
        let provider = bedrock_provider();
        let model = "us.anthropic.claude-opus-5-5-v1:0";
        let mut streaming = request(model, Some("high"));
        streaming.stream = true;
        let body = provider.transport_body(&streaming);
        assert_eq!(body["anthropic_version"], BEDROCK_ANTHROPIC_VERSION);
        assert!(body.get("model").is_none());
        assert!(body.get("stream").is_none());
        // Bedrock Claude IDs get the same adaptive-thinking shape.
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert_eq!(body["output_config"]["effort"], "high");
        assert_eq!(
            provider.messages_url(model, true),
            "https://bedrock-runtime.us-east-1.amazonaws.com/model/us.anthropic.claude-opus-5-5-v1%3A0/invoke-with-response-stream"
        );
        let (name, value, _) = provider.auth_header().unwrap();
        assert_eq!(name, "Authorization");
        assert_eq!(value, "Bearer bedrock-api-key-test-harness");

        // The direct transport keeps its body and endpoint.
        let direct = provider_with_key();
        let body = direct.transport_body(&request("claude-sonnet-5", None));
        assert_eq!(body["model"], "claude-sonnet-5");
        assert!(body.get("anthropic_version").is_none());
        assert_eq!(direct.auth_header().unwrap().0, "x-api-key");
    }

    fn provider_with_key() -> AnthropicProvider {
        AnthropicProvider {
            credential: ApiCredential::Fixed(crate::vault::SecretString::new(
                "sk-ant-api03-test".into(),
            )),
            ..provider()
        }
    }

    fn request(model: &str, effort: Option<&str>) -> ChatRequest {
        ChatRequest {
            messages: vec![ChatMessage::user("test")],
            model: model.to_string(),
            temperature: Some(0.2),
            max_tokens: Some(512),
            tools: Vec::new(),
            stream: false,
            reasoning_effort: effort.map(str::to_string),
            context_editing: false,
            tool_choice_none: false,
            reasoning_max_tokens: None,
            provider_order: None,
            cache: Default::default(),
        }
    }

    #[test]
    fn stored_hosted_follow_up_matches_the_live_anthropic_wire() {
        use rsi_common::types::ConversationEvent;
        use rsid_harness::{
            history::rebuild_history,
            normalize::{RepairCount, normalize_history},
        };
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../rsid-harness/src/fixtures/hosted_stored_events.json"
        ))
        .unwrap();
        let hosted: Vec<ConversationEvent> =
            serde_json::from_value(fixture["hosted"].clone()).unwrap();
        // Keep the real hosted exchange, answer, then a second user turn.
        let mut events = hosted[..3].to_vec();
        events.push(hosted[7].clone());
        let mut next = hosted[0].clone();
        next.sequence = 9;
        next.content = "follow up".into();
        events.push(next);
        let mut req = request("claude-opus-5-5", None);
        req.tools = provider().route_capabilities(&req.model).hosted_specs();
        req.messages = rebuild_history(&events);
        assert_eq!(normalize_history(&mut req.messages), RepairCount::default());
        let body = provider().build_request_body(&req);
        let result = &hosted[2].metadata.as_ref().unwrap()["server_tool_results"][0];
        assert_eq!(
            body["messages"],
            json!([
                {"role":"user", "content":[{"type":"text", "text":hosted[0].content}]},
                {"role":"assistant", "content":[{"type":"server_tool_use", "id":hosted[1].tool_use_id, "name":"web_fetch", "input":hosted[1].tool_input}, result]},
                {"role":"assistant", "content":hosted[7].content},
                {"role":"user", "content":[{"type":"text", "text":"follow up", "cache_control":{"type":"ephemeral"}}]}
            ])
        );

        let rejected: Vec<ConversationEvent> =
            serde_json::from_value(fixture["rejected"].clone()).unwrap();
        let mut events = rejected.clone();
        events.extend(rejected.iter().cloned().map(|mut event| {
            event.sequence += 7;
            event
        }));
        req.messages = rebuild_history(&events);
        assert_eq!(normalize_history(&mut req.messages), RepairCount::default());
        assert_eq!(
            provider().build_request_body(&req)["messages"],
            json!([
                {"role":"user", "content":[{"type":"text", "text":rejected[0].content}]},
                {"role":"assistant", "content":rejected[4].content},
                {"role":"user", "content":[{"type":"text", "text":rejected[0].content, "cache_control":{"type":"ephemeral"}}]},
                {"role":"assistant", "content":rejected[4].content}
            ])
        );
    }

    fn execution() -> rsid_store::model_control::ModelExecutionCapability {
        rsid_store::model_control::ModelExecutionCapability::for_test(
            RuntimeExecutionRoute::SessionHarnessAnthropicHttp,
        )
    }

    #[tokio::test]
    async fn anthropic_stream_preserves_hosted_tool_result_for_replay() {
        let server = MockServer::start().await;
        let search_result = json!({
            "type": "web_search_tool_result",
            "tool_use_id": "srvtool-hosted",
            "content": [{"type": "web_search_result", "url": "https://example.com", "title": "Example"}],
            "encrypted_content": "byte-for-byte-encrypted-content",
            "encrypted_index": "byte-for-byte-encrypted-index"
        });
        let stream_body = format!(
            "event: message_start\ndata: {}\n\n\
             event: content_block_start\ndata: {}\n\n\
             event: content_block_stop\ndata: {}\n\n\
             event: content_block_start\ndata: {}\n\n\
             event: content_block_stop\ndata: {}\n\n\
             event: message_delta\ndata: {}\n\n\
             event: message_stop\ndata: {}\n\n",
            json!({"type":"message_start", "message":{"usage":{"input_tokens":12}}}),
            json!({
                "type":"content_block_start", "index":0,
                "content_block":{
                    "type":"server_tool_use", "id":"srvtool-hosted", "name":"web_search",
                    "input":{"query":"harness hosted tools"}
                }
            }),
            json!({"type":"content_block_stop", "index":0}),
            json!({"type":"content_block_start", "index":1, "content_block":search_result}),
            json!({"type":"content_block_stop", "index":1}),
            json!({"type":"message_delta", "delta":{"stop_reason":"tool_use"}, "usage":{"output_tokens":4}}),
            json!({"type":"message_stop"})
        );
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(stream_body),
            )
            .mount(&server)
            .await;
        let provider = AnthropicProvider::with_credential(
            server.uri(),
            ApiCredential::explicit(Some("test-key")),
        )
        .unwrap();
        let mut request = request("claude-sonnet-5", None);
        request.stream = true;
        request.tools = provider
            .route_capabilities("claude-sonnet-5")
            .hosted_specs();

        let (chunk_tx, _chunk_rx) = tokio::sync::mpsc::channel(8);
        let response = provider
            .stream_chat(
                &request,
                chunk_tx,
                &tokio_util::sync::CancellationToken::new(),
                execution(),
            )
            .await
            .unwrap();

        assert_eq!(response.tool_calls.len(), 1);
        let call = &response.tool_calls[0];
        assert_eq!(call.id, "srvtool-hosted");
        assert_eq!(call.name, "web_search");
        assert!(call.hosted);
        assert_eq!(call.hosted_result.as_ref().unwrap(), &search_result);

        let mut assistant = ChatMessage::assistant("");
        assistant.tool_calls.push(call.clone());
        let result = ChatMessage::tool_result_blocks(
            &call.id,
            vec![ToolContentBlock::ServerToolResult {
                result: search_result.clone(),
            }],
            false,
        );
        request.messages.extend([assistant, result]);
        let replay_body = provider.build_request_body(&request);
        assert_eq!(
            replay_body["messages"][1],
            json!({
                "role":"assistant", "content":[{
                    "type":"server_tool_use", "id":"srvtool-hosted", "name":"web_search",
                    "input":{"query":"harness hosted tools"}
                }, search_result]
            })
        );
        assert_eq!(replay_body["messages"].as_array().unwrap().len(), 2);
    }

    /// The hosted web tools the direct route puts on the wire for `model`.
    fn hosted_wire_tools(model: &str) -> Value {
        let mut hosted_request = request(model, None);
        hosted_request.tools = provider().route_capabilities(model).hosted_specs();
        provider().build_request_body(&hosted_request)["tools"].clone()
    }

    #[test]
    fn anthropic_request_negotiates_explicit_hosted_tools() {
        // Sonnet 5 takes the dynamic-filtering variants (#1247).
        assert_eq!(
            hosted_wire_tools("claude-sonnet-5"),
            json!([
                {"type":"web_search_20260209", "name":"web_search"},
                {"type":"web_fetch_20260209", "name":"web_fetch",
                 "cache_control":{"type":"ephemeral"}}
            ])
        );
    }

    #[test]
    fn web_search_encodes_the_dynamic_variant_only_on_supported_models() {
        for model in [
            "claude-opus-5-5",
            "claude-opus-5",
            "claude-opus-4-8",
            "claude-opus-4-7",
            "claude-opus-4-6",
            "claude-sonnet-5-5",
            "claude-sonnet-5",
            "claude-sonnet-4-6",
            "claude-opus-5-5-20260401",
        ] {
            assert_eq!(
                hosted_wire_tools(model)[0],
                json!({"type":"web_search_20260209", "name":"web_search"}),
                "{model}"
            );
        }
        for model in basic_web_models() {
            assert_eq!(
                hosted_wire_tools(model)[0],
                json!({"type":"web_search_20250305", "name":"web_search"}),
                "{model}"
            );
        }
    }

    #[test]
    fn web_fetch_encodes_the_dynamic_variant_only_on_supported_models() {
        let dynamic = json!({
            "type":"web_fetch_20260209", "name":"web_fetch",
            "cache_control":{"type":"ephemeral"}
        });
        let basic = json!({
            "type":"web_fetch_20250910", "name":"web_fetch",
            "cache_control":{"type":"ephemeral"}
        });
        for model in ["claude-opus-5-5", "claude-sonnet-5-5", "claude-sonnet-4-6"] {
            assert_eq!(hosted_wire_tools(model)[1], dynamic, "{model}");
        }
        for model in basic_web_models() {
            assert_eq!(hosted_wire_tools(model)[1], basic, "{model}");
        }
    }

    /// Older, unlisted and unknown models: they keep the basic variants.
    fn basic_web_models() -> [&'static str; 8] {
        [
            "claude-haiku-4-5",
            "claude-haiku-5-5",
            "claude-fable-5-1",
            "claude-opus-4-5",
            "claude-sonnet-4-5",
            "claude-opus-5-9",
            "claude-opus-5-5-preview",
            "some-operator-model",
        ]
    }

    #[test]
    fn the_dynamic_web_variants_change_no_beta_header() {
        let direct = provider_with_key();
        // Hosted web tools never add an `anthropic-beta` header; only the
        // context-management beta does, and it is the same value as before.
        for model in ["claude-opus-5-5", "claude-haiku-4-5"] {
            let mut off = editing_request(model, false);
            off.tools = direct.route_capabilities(model).hosted_specs();
            assert!(direct.beta_headers_for(&off, None).is_empty(), "{model}");
            let mut on = editing_request(model, true);
            on.tools = direct.route_capabilities(model).hosted_specs();
            assert_eq!(
                direct.beta_headers_for(&on, None)["anthropic-beta"],
                CONTEXT_MANAGEMENT_BETA,
                "{model}"
            );
            assert_eq!(direct.beta_headers_for(&on, None).len(), 1, "{model}");
        }
    }

    #[test]
    fn bedrock_offers_no_hosted_web_tools_even_for_a_supported_model() {
        let bedrock = bedrock_provider();
        assert!(
            bedrock
                .route_capabilities("us.anthropic.claude-opus-5-5-v1:0")
                .hosted_specs()
                .is_empty()
        );
    }

    #[test]
    fn current_models_use_adaptive_thinking_without_temperature_or_budget() {
        for model in [
            "claude-fable-5-1",
            "claude-fable-5",
            "claude-opus-5",
            "claude-opus-4-8",
            "claude-opus-4-7",
            "claude-sonnet-5",
            // #7282: the API reference lists `budget_tokens` as removed (400).
            "claude-haiku-5-5",
            "us.anthropic.claude-haiku-5-5-v1:0",
        ] {
            let body = provider().build_request_body(&request(model, Some("xhigh")));

            assert_eq!(body["thinking"]["type"], "adaptive", "{model}");
            assert!(body["thinking"].get("budget_tokens").is_none(), "{model}");
            assert_eq!(body["output_config"]["effort"], "xhigh", "{model}");
            assert!(body.get("temperature").is_none(), "{model}");
        }
    }

    /// #4509: the effort RSI pins on a Harness launch that names none, under
    /// a ceiling, reaches the Messages request as `output_config.effort`, so
    /// the API's own default (high) never applies.
    #[test]
    fn the_effort_pinned_under_a_ceiling_reaches_the_messages_request() {
        let pinned = rsi_common::harness_manager_v2::ManagerLaunchChoiceV2 {
            provider: rsi_common::types::SessionProvider::Harness,
            model: "claude-opus-5-5".into(),
            effort: None,
        }
        .pinned_under(Some("medium"));
        assert_eq!(pinned.effort.as_deref(), Some("medium"));
        let body = provider().build_request_body(&request(&pinned.model, pinned.effort.as_deref()));
        assert_eq!(body["output_config"]["effort"], "medium");
    }

    #[test]
    fn suffixed_current_models_use_adaptive_thinking() {
        let body = provider().build_request_body(&request("claude-opus-5-20260724", Some("max")));

        assert_eq!(body["thinking"]["type"], "adaptive");
        assert_eq!(body["output_config"]["effort"], "max");
        assert!(body.get("temperature").is_none());
    }

    #[test]
    fn current_models_without_effort_omit_thinking_and_output_config() {
        let body = provider().build_request_body(&request("claude-opus-5", None));

        assert!(body.get("thinking").is_none());
        assert!(body.get("output_config").is_none());
        assert!(body.get("temperature").is_none());
    }

    fn editing_request(model: &str, editing: bool) -> ChatRequest {
        ChatRequest {
            context_editing: editing,
            tool_choice_none: false,
            reasoning_max_tokens: None,
            provider_order: None,
            ..request(model, None)
        }
    }

    #[test]
    fn context_editing_is_sent_for_claude_on_the_direct_api_only() {
        let direct = provider_with_key();
        let on = editing_request("claude-opus-5-5", true);
        let body = direct.build_request_body(&on);
        assert_eq!(body["context_management"], context_management_config());
        let edit = &body["context_management"]["edits"][0];
        assert_eq!(edit["type"], "clear_tool_uses_20250919");
        assert_eq!(edit["keep"]["type"], "tool_uses");
        assert_eq!(edit["trigger"]["type"], "input_tokens");
        assert_eq!(edit["clear_at_least"]["type"], "input_tokens");
        let beta = direct.beta_headers_for(&on, None);
        assert_eq!(beta["anthropic-beta"], CONTEXT_MANAGEMENT_BETA);

        // Session setting off: neither the field nor the header.
        let off = editing_request("claude-opus-5-5", false);
        assert!(
            direct
                .build_request_body(&off)
                .get("context_management")
                .is_none()
        );
        assert!(direct.beta_headers_for(&off, None).is_empty());

        // Bedrock does not offer the beta: nothing is sent.
        let bedrock = bedrock_provider();
        let model = "us.anthropic.claude-opus-5-5-v1:0";
        let bedrock_on = editing_request(model, true);
        assert!(
            bedrock
                .transport_body(&bedrock_on)
                .get("context_management")
                .is_none()
        );
        assert!(bedrock.beta_headers_for(&bedrock_on, None).is_empty());

        // A non-Claude model id never carries it.
        let other = editing_request("gpt-5", true);
        assert!(
            direct
                .build_request_body(&other)
                .get("context_management")
                .is_none()
        );
        assert!(direct.beta_headers_for(&other, None).is_empty());
    }

    #[tokio::test]
    async fn context_editing_beta_header_and_field_reach_the_wire() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(format!(
                        "event: message_start\ndata: {}\n\nevent: message_stop\ndata: {}\n\n",
                        json!({"type":"message_start", "message":{"usage":{"input_tokens":1}}}),
                        json!({"type":"message_stop"})
                    )),
            )
            .mount(&server)
            .await;
        let provider = AnthropicProvider::with_credential(
            server.uri(),
            ApiCredential::explicit(Some("test-key")),
        )
        .unwrap();
        for editing in [true, false] {
            let mut request = editing_request("claude-sonnet-5-5", editing);
            request.stream = true;
            let (tx, _rx) = tokio::sync::mpsc::channel(8);
            provider
                .stream_chat(
                    &request,
                    tx,
                    &tokio_util::sync::CancellationToken::new(),
                    execution(),
                )
                .await
                .unwrap();
        }
        let received = server.received_requests().await.unwrap();
        assert_eq!(received.len(), 2);
        let sent = |request: &wiremock::Request| -> (Option<String>, Value) {
            (
                request
                    .headers
                    .get("anthropic-beta")
                    .map(|value| value.to_str().unwrap().to_string()),
                serde_json::from_slice(&request.body).unwrap(),
            )
        };
        let (beta, body) = sent(&received[0]);
        assert_eq!(beta.as_deref(), Some(CONTEXT_MANAGEMENT_BETA));
        assert_eq!(body["context_management"], context_management_config());
        let (beta, body) = sent(&received[1]);
        assert_eq!(beta, None);
        assert!(body.get("context_management").is_none());
    }

    /// #7281: a streamed tool step's thinking (summarized text, signature and a
    /// redacted block) comes back on the next request of the chain, unchanged
    /// and in place, with the thinking-binding beta beside context editing.
    #[tokio::test]
    async fn a_streamed_steps_thinking_reaches_the_next_request_with_its_beta() {
        let events = [
            json!({"type": "message_start", "message": {"usage": {"input_tokens": 3}}}),
            json!({"type": "content_block_start", "index": 0,
                "content_block": {"type": "thinking", "thinking": "", "signature": ""}}),
            json!({"type": "content_block_delta", "index": 0,
                "delta": {"type": "thinking_delta", "thinking": "Look first."}}),
            json!({"type": "content_block_delta", "index": 0,
                "delta": {"type": "signature_delta", "signature": "sig-1"}}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "content_block_start", "index": 1,
                "content_block": {"type": "redacted_thinking", "data": "opaque-1"}}),
            json!({"type": "content_block_stop", "index": 1}),
            json!({"type": "content_block_start", "index": 2,
                "content_block": {"type": "tool_use", "id": "toolu_9", "name": "ls", "input": {}}}),
            json!({"type": "content_block_delta", "index": 2,
                "delta": {"type": "input_json_delta", "partial_json": "{\"dir\":\".\"}"}}),
            json!({"type": "content_block_stop", "index": 2}),
            json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"},
                "usage": {"output_tokens": 5}}),
            json!({"type": "message_stop"}),
        ];
        let stream: String = events
            .iter()
            .map(|event| {
                format!(
                    "event: {}\ndata: {event}\n\n",
                    event["type"].as_str().unwrap()
                )
            })
            .collect();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(stream),
            )
            .mount(&server)
            .await;
        let provider = AnthropicProvider::with_credential(
            server.uri(),
            ApiCredential::explicit(Some("test-key")),
        )
        .unwrap();
        let mut request = editing_request("claude-opus-5-5", true);
        request.reasoning_effort = Some("high".into());
        request.stream = true;
        let step = |request: ChatRequest| {
            let provider = &provider;
            async move {
                let (tx, _rx) = tokio::sync::mpsc::channel(32);
                provider
                    .stream_chat(
                        &request,
                        tx,
                        &tokio_util::sync::CancellationToken::new(),
                        execution(),
                    )
                    .await
                    .unwrap()
            }
        };
        let response = step(request.clone()).await;
        assert_eq!(response.reasoning_content.as_deref(), Some("Look first."));
        let mut assistant = ChatMessage::assistant(response.content.clone());
        assistant.tool_calls = response.tool_calls.clone();
        assistant.reasoning_details = response.reasoning_details.clone();
        request.messages.push(assistant);
        request
            .messages
            .push(ChatMessage::tool_result("toolu_9", "a b"));
        step(request).await;

        let received = server.received_requests().await.unwrap();
        assert_eq!(received.len(), 2);
        let beta = |request: &wiremock::Request| {
            request
                .headers
                .get("anthropic-beta")
                .map(|value| value.to_str().unwrap().to_string())
        };
        assert_eq!(beta(&received[0]).as_deref(), Some(CONTEXT_MANAGEMENT_BETA));
        assert_eq!(
            beta(&received[1]),
            Some(format!(
                "{CONTEXT_MANAGEMENT_BETA},{}",
                anthropic_thinking::THINKING_BINDING_BETA
            ))
        );
        let body: Value = serde_json::from_slice(&received[1].body).unwrap();
        assert_eq!(
            body["messages"][1]["content"],
            json!([
                {"type": "thinking", "thinking": "Look first.", "signature": "sig-1"},
                {"type": "redacted_thinking", "data": "opaque-1"},
                {"type": "tool_use", "id": "toolu_9", "name": "ls", "input": {"dir": "."}},
            ])
        );
        assert_eq!(
            body["thinking"]["block_binding"],
            json!({"prefix_mismatch_behavior": "drop_block"})
        );
    }

    /// The transcript is append-only across a spill and a context-edit cycle:
    /// each request's messages begin with exactly the previous request's
    /// messages, and `context_management` is the same constant every turn, so
    /// the cached prefix is never edited client-side.
    #[test]
    fn transcript_stays_append_only_across_a_spill_and_a_context_edit_cycle() {
        use rsid_harness::tools::truncation::spill_or_truncate;
        let provider = provider_with_key();
        let root = tempfile::tempdir().unwrap();
        let cfg = rsi_common::spill::SpillConfig {
            root: root.path().to_path_buf(),
            max_bytes: 8 * 1024,
            max_lines: 200,
            disabled: false,
        };
        let big = (0..4000)
            .map(|n| format!("test case_{n} ... ok\n"))
            .chain(["test case_9 ... FAILED\n".to_string()])
            .collect::<String>();
        let stub = spill_or_truncate(&cfg, "s4", "shell", Some(101), &big, 1 << 20, false).content;
        assert!(stub.starts_with("[rsi-spill s4/1]"));

        let call = |id: &str| {
            let mut assistant = ChatMessage::assistant("");
            assistant.tool_calls.push(ToolCall {
                id: id.into(),
                name: "shell".into(),
                arguments: "{}".into(),
                hosted: false,
                hosted_result: None,
            });
            assistant
        };
        let mut history = vec![ChatMessage::user("run the tests")];
        history.extend([call("t1"), ChatMessage::tool_result("t1", &stub)]);
        history.push(ChatMessage::assistant("one failure, reading it"));
        let turn = |history: &[ChatMessage]| {
            let mut request = editing_request("claude-opus-5-5", true);
            request.messages = history.to_vec();
            provider.build_request_body(&request)
        };
        let first = turn(&history);

        // A later turn: a second spilled result, then a user turn.
        history.push(ChatMessage::user("now the other crate"));
        history.extend([call("t2"), ChatMessage::tool_result("t2", &stub)]);
        history.push(ChatMessage::assistant("done"));
        let second = turn(&history);

        // The rolling cache checkpoint moves on the wire. It is not transcript
        // content and does not participate in Anthropic's cached-prefix identity.
        let without_checkpoints = |mut body: Value| {
            for message in body["messages"].as_array_mut().unwrap() {
                if let Some(blocks) = message["content"].as_array_mut() {
                    for block in blocks {
                        block.as_object_mut().unwrap().remove("cache_control");
                    }
                }
            }
            body
        };
        let first = without_checkpoints(first);
        let second = without_checkpoints(second);
        let before = first["messages"].as_array().unwrap();
        let after = second["messages"].as_array().unwrap();
        assert!(after.len() > before.len());
        assert_eq!(&after[..before.len()], &before[..]);
        assert_eq!(first["context_management"], second["context_management"]);
        assert_eq!(first["tools"], second["tools"]);
    }

    /// #7542: an endpoint (a proxy here) that refuses `defer_loading` with a
    /// 400 fails only that attempt, as retryable, and latches itself to the
    /// typed reveal: the retried attempt sends the revealed tool as an
    /// ordinary tool and no `tool_reference`, and succeeds. Anthropic's own
    /// endpoint keeps deferred loading, and a 400 naming nothing latches nothing.
    #[tokio::test]
    async fn a_refused_defer_loading_latches_the_endpoint_to_the_typed_reveal_7542() {
        let spec = |name: &str, kind: HarnessToolSpecKind| HarnessToolSpec {
            name: name.into(),
            description: format!("Use {name}"),
            parameters_json: r#"{"type":"object"}"#.into(),
            freeform: None,
            kind,
        };
        let mut request = request("claude-opus-5-5", None);
        request.tools = vec![
            spec(
                rsid_harness::tool_reveal::TOOL_SEARCH,
                HarnessToolSpecKind::Function,
            ),
            spec("mcp__docs__a", HarnessToolSpecKind::Deferred),
            spec("rsi_control_list_jobs", HarnessToolSpecKind::Deferred),
        ];
        let mut search = ChatMessage::assistant("");
        search.tool_calls = vec![ToolCall {
            id: "s1".into(),
            name: rsid_harness::tool_reveal::TOOL_SEARCH.into(),
            arguments: "{}".into(),
            hosted: false,
            hosted_result: None,
        }];
        let found = r#"{"results":[{"name":"rsi_control_list_jobs","server_id":"rsi-control","summary":"x"}],"omitted":0}"#;
        request
            .messages
            .extend([search, ChatMessage::tool_result("s1", found)]);
        let refusal = |message: &str| {
            ResponseTemplate::new(400).set_body_json(json!({"type": "error", "error": {
                "type": "invalid_request_error", "message": message}}))
        };
        let done = ResponseTemplate::new(200).set_body_json(json!({
            "content": [{"type": "text", "text": "done"}], "stop_reason": "end_turn",
            "usage": {"input_tokens": 1, "output_tokens": 1}}));
        let proxy = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(refusal(
                "tools.1.defer_loading: Extra inputs are not permitted",
            ))
            .up_to_n_times(1)
            .mount(&proxy)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(done.clone())
            .mount(&proxy)
            .await;
        let provider =
            AnthropicProvider::with_credential(proxy.uri(), ApiCredential::explicit(Some("k")))
                .unwrap();
        let direct = AnthropicProvider::with_credential(
            "https://api.anthropic.com".into(),
            ApiCredential::explicit(Some("k")),
        )
        .unwrap();
        assert!(
            provider
                .route_capabilities(&request.model)
                .deferred_tool_loading
        );

        let error = provider.chat(&request, execution()).await.unwrap_err();
        let refused = ProviderError::from_daemon_error(&error).unwrap();
        assert_eq!(refused.class, ProviderErrorClass::Transient);
        assert!(refused.retryable());
        assert!(
            !provider
                .route_capabilities(&request.model)
                .deferred_tool_loading
        );
        assert!(
            direct
                .route_capabilities(&request.model)
                .deferred_tool_loading
        );
        let retried = provider.chat(&request, execution()).await.unwrap();
        assert_eq!(retried.content, "done");

        let sent = proxy.received_requests().await.unwrap();
        assert_eq!(sent.len(), 2);
        let first: Value = serde_json::from_slice(&sent[0].body).unwrap();
        let second: Value = serde_json::from_slice(&sent[1].body).unwrap();
        assert_eq!(first["tools"][2]["defer_loading"], json!(true));
        let names: Vec<&str> = (second["tools"].as_array().unwrap().iter())
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["tool_search", "rsi_control_list_jobs"]);
        assert!(
            second["tools"]
                .as_array()
                .unwrap()
                .iter()
                .all(|tool| tool.get("defer_loading").is_none())
        );
        assert_eq!(second["messages"][2]["content"][0]["content"], json!(found));
        let direct_body = direct.build_request_body(&request);
        assert_eq!(direct_body["tools"][2]["defer_loading"], json!(true));

        // A 400 that does not name deferred loading stays a bad request.
        let other = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(refusal("messages.0.content: field required"))
            .mount(&other)
            .await;
        let provider =
            AnthropicProvider::with_credential(other.uri(), ApiCredential::explicit(Some("k")))
                .unwrap();
        let error = provider.chat(&request, execution()).await.unwrap_err();
        assert!(
            !ProviderError::from_daemon_error(&error)
                .unwrap()
                .retryable()
        );
        assert!(
            provider
                .route_capabilities(&request.model)
                .deferred_tool_loading
        );
    }

    /// #7544: a flagged-off endpoint sends no `defer_loading` on its first request.
    #[tokio::test]
    async fn an_opted_out_endpoint_sends_no_defer_loading_on_its_first_request_7544() {
        let spec = |name: &str, kind: HarnessToolSpecKind| HarnessToolSpec {
            name: name.into(),
            description: format!("Use {name}"),
            parameters_json: r#"{"type":"object"}"#.into(),
            freeform: None,
            kind,
        };
        let mut request = request("claude-opus-5-5", None);
        request.tools = vec![
            spec(
                rsid_harness::tool_reveal::TOOL_SEARCH,
                HarnessToolSpecKind::Function,
            ),
            spec("mcp__docs__a", HarnessToolSpecKind::Deferred),
        ];
        let done = ResponseTemplate::new(200).set_body_json(json!({
            "content": [{"type": "text", "text": "done"}], "stop_reason": "end_turn",
            "usage": {"input_tokens": 1, "output_tokens": 1}}));
        let proxy = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(done)
            .mount(&proxy)
            .await;
        let opted_out =
            AnthropicProvider::with_credential(proxy.uri(), ApiCredential::explicit(Some("k")))
                .unwrap()
                .without_deferred_tool_loading();
        let unflagged = AnthropicProvider::with_credential(
            "https://unflagged-7544.example".into(),
            ApiCredential::explicit(Some("k")),
        )
        .unwrap();
        assert!(
            !opted_out
                .route_capabilities(&request.model)
                .deferred_tool_loading
        );
        assert!(
            unflagged
                .route_capabilities(&request.model)
                .deferred_tool_loading
        );

        assert_eq!(
            opted_out.chat(&request, execution()).await.unwrap().content,
            "done"
        );
        let sent = proxy.received_requests().await.unwrap();
        assert_eq!(sent.len(), 1);
        let first: Value = serde_json::from_slice(&sent[0].body).unwrap();
        let names: Vec<&str> = (first["tools"].as_array().unwrap().iter())
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, [rsid_harness::tool_reveal::TOOL_SEARCH]);
        assert!(
            (first["tools"].as_array().unwrap().iter())
                .all(|tool| tool.get("defer_loading").is_none())
        );
        let unflagged_body = unflagged.build_request_body(&request);
        assert_eq!(unflagged_body["tools"][1]["defer_loading"], json!(true));
    }

    /// #7603 (Mac #1378): the 400 the Messages API answers a refused
    /// `tool_reference` result shape with names no field. A request that
    /// declared deferred tools and earns it fails only that attempt, as
    /// retryable, and latches the endpoint to the typed reveal, on the
    /// streaming and the non-streaming call alike: the retried attempt sends
    /// the revealed tool as an ordinary tool and the search result as plain
    /// text. The same body on a request that defers nothing stays a bad request.
    #[tokio::test]
    async fn a_refused_tool_reference_shape_latches_the_typed_reveal_7603() {
        const MIXED: &str =
            "Tool definitions/code execution functions cannot be mixed with other content";
        let spec = |name: &str, kind: HarnessToolSpecKind| HarnessToolSpec {
            name: name.into(),
            description: format!("Use {name}"),
            parameters_json: r#"{"type":"object"}"#.into(),
            freeform: None,
            kind,
        };
        let mut request = request("claude-sonnet-5-5", None);
        request.tools = vec![
            spec(
                rsid_harness::tool_reveal::TOOL_SEARCH,
                HarnessToolSpecKind::Function,
            ),
            spec("mcp__docs__a", HarnessToolSpecKind::Deferred),
            spec("rsi_control_get_issue", HarnessToolSpecKind::Deferred),
        ];
        let mut search = ChatMessage::assistant("");
        search.tool_calls = vec![ToolCall {
            id: "s1".into(),
            name: rsid_harness::tool_reveal::TOOL_SEARCH.into(),
            arguments: r#"{"query":"AgentGetIssue"}"#.into(),
            hosted: false,
            hosted_result: None,
        }];
        let found = r#"{"results":[{"name":"rsi_control_get_issue","server_id":"rsi-control","summary":"x"}],"omitted":0}"#;
        request
            .messages
            .extend([search, ChatMessage::tool_result("s1", found)]);
        let refusal = ResponseTemplate::new(400).set_body_json(json!({"type": "error", "error": {
            "type": "invalid_request_error", "message": MIXED}}));
        let done = ResponseTemplate::new(200).set_body_json(json!({
            "content": [{"type": "text", "text": "done"}], "stop_reason": "end_turn",
            "usage": {"input_tokens": 1, "output_tokens": 1}}));

        // The latch is per endpoint for the whole process and wiremock reuses
        // a dropped server's address, so each provider here gets a base URL no
        // other test (or pass of this loop) can have latched.
        for stream in [false, true] {
            let endpoint = MockServer::start().await;
            let base = format!("/shape-7603-stream-{stream}");
            let messages = format!("{base}/v1/messages");
            Mock::given(method("POST"))
                .and(path(messages.as_str()))
                .respond_with(refusal.clone())
                .up_to_n_times(1)
                .mount(&endpoint)
                .await;
            Mock::given(method("POST"))
                .and(path(messages.as_str()))
                .respond_with(done.clone())
                .mount(&endpoint)
                .await;
            let provider = AnthropicProvider::with_credential(
                format!("{}{base}", endpoint.uri()),
                ApiCredential::explicit(Some("k")),
            )
            .unwrap();
            assert!(
                provider
                    .route_capabilities(&request.model)
                    .deferred_tool_loading
            );

            let error = if stream {
                let mut streaming = request.clone();
                streaming.stream = true;
                let (events, _receiver) = tokio::sync::mpsc::channel(8);
                provider
                    .stream_chat(
                        &streaming,
                        events,
                        &tokio_util::sync::CancellationToken::new(),
                        execution(),
                    )
                    .await
                    .unwrap_err()
            } else {
                provider.chat(&request, execution()).await.unwrap_err()
            };
            let refused = ProviderError::from_daemon_error(&error).unwrap();
            assert_eq!(refused.class, ProviderErrorClass::Transient);
            assert!(refused.retryable());
            assert_eq!(refused.http_status, Some(400));
            assert!(
                !provider
                    .route_capabilities(&request.model)
                    .deferred_tool_loading
            );
            let retried = provider.chat(&request, execution()).await.unwrap();
            assert_eq!(retried.content, "done");

            let sent = endpoint.received_requests().await.unwrap();
            assert_eq!(sent.len(), 2);
            let first: Value = serde_json::from_slice(&sent[0].body).unwrap();
            let second: Value = serde_json::from_slice(&sent[1].body).unwrap();
            // The refused attempt went out with deferred loading: the result
            // was the references alone.
            assert_eq!(first["tools"][2]["defer_loading"], json!(true));
            assert_eq!(
                first["messages"][2]["content"][0]["content"],
                json!([{"type": "tool_reference", "tool_name": "rsi_control_get_issue"}])
            );
            // The retry is the typed reveal.
            let tools: Vec<(&str, bool)> = (second["tools"].as_array().unwrap().iter())
                .map(|tool| {
                    (
                        tool["name"].as_str().unwrap(),
                        tool.get("defer_loading").is_some(),
                    )
                })
                .collect();
            assert_eq!(
                tools,
                [("tool_search", false), ("rsi_control_get_issue", false)]
            );
            assert_eq!(second["messages"][2]["content"][0]["content"], json!(found));
        }

        // A request that defers nothing keeps the refusal a bad request and
        // latches nothing.
        let endpoint = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/shape-7603-plain/v1/messages"))
            .respond_with(refusal)
            .mount(&endpoint)
            .await;
        let provider = AnthropicProvider::with_credential(
            format!("{}/shape-7603-plain", endpoint.uri()),
            ApiCredential::explicit(Some("k")),
        )
        .unwrap();
        let mut plain = request.clone();
        plain.tools.truncate(1);
        let error = provider.chat(&plain, execution()).await.unwrap_err();
        let refused = ProviderError::from_daemon_error(&error).unwrap();
        assert!(!refused.retryable());
        assert!(
            provider
                .route_capabilities(&request.model)
                .deferred_tool_loading
        );
    }
}
