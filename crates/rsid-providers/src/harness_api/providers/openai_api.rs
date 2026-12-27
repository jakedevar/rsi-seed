//! OpenAI Chat Completions API provider.
//!
//! Extracted from openai.rs::run_agentic_loop with generalized types.
//! Covers OpenAI proper and serves as the base for CompatibleProvider.

use crate::error::DaemonError;
use crate::harness_api::api_key::ApiCredential;
use crate::harness_api::bounded_body;
use crate::harness_api::errors::{self, ProviderError, ProviderErrorClass, ProviderErrorExt};
use crate::harness_api::provider::{ApiProvider, Result, RouteCapabilities};
use crate::harness_api::sse::read_openai_sse_stream;
use crate::harness_api::types::*;
use rsid_harness::StreamBudget;
use rsid_harness::providers::openai_api as openai_wire;
use rsid_harness::route_capabilities::ReasoningField;
use rsid_store::model_control::ModelExecutionCapability;
use rsid_store::store_support::compatible_table::ReasoningEffortWire;
use serde_json::Value;
use tokio::sync::mpsc;

pub struct OpenAiApiProvider {
    http: reqwest::Client,
    credential: ApiCredential,
    base_url: String,
    quirks: ProviderQuirks,
    execution_route: rsid_store::model_control::registry::RuntimeExecutionRoute,
    /// Send the model's earlier thinking back on the current tool-call chain
    /// (#3170). On for the OpenRouter route only.
    replay_reasoning: bool,
    /// #7510: OpenRouter's cache hints (`session_id`, `cache_control`), dropped
    /// once the route refuses one. `None` on every other route.
    cache_hints: Option<errors::FieldLatch>,
    // #9671: profile hard ceiling on every request sent through a catalog route.
    max_output_tokens_ceiling: Option<u32>,
}

/// #7510: OpenRouter refused a cache hint in this daemon process.
static OPENROUTER_CACHE_HINTS_REFUSED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// #7510: the OpenRouter cache-hint latch.
fn openrouter_cache_hints(refused: &'static std::sync::atomic::AtomicBool) -> errors::FieldLatch {
    errors::FieldLatch {
        refused,
        fields: &[
            openai_wire::OPENROUTER_SESSION_ID,
            openai_wire::OPENROUTER_CACHE_CONTROL,
        ],
        origin: "OpenRouter",
    }
}

impl OpenAiApiProvider {
    async fn send_openai_request(
        &self,
        request: &ChatRequest,
        execution: ModelExecutionCapability,
    ) -> Result<(reqwest::Response, Option<String>, bool)> {
        let url = format!("{}/chat/completions", self.base_url.trim_end_matches('/'));
        let body = self.build_request_body(request);
        let mut req = self
            .http
            .post(&url)
            .header("content-type", "application/json")
            .json(&body)
            .timeout(crate::harness_api::net::total_timeout(request.stream));
        let key = self.credential.current();
        let fingerprint = key.as_ref().map(crate::vault::SecretString::fingerprint);
        if let Some(key) = key {
            req = req.bearer_auth(key.expose());
        }
        let response = execution
            .bind_http(
                rsid_store::model_control::registry::RuntimeExecutionRoute::SessionHarnessOpenAiHttp,
                req,
            )
            .send("OpenAI")
            .await
            .map_err(errors::transport)?;
        Ok((response, fingerprint, false))
    }

    async fn send_openrouter_request(
        &self,
        request: &ChatRequest,
        execution: ModelExecutionCapability,
    ) -> Result<(reqwest::Response, Option<String>, bool)> {
        let url = format!("{}/chat/completions", self.base_url.trim_end_matches('/'));
        let mut body = self.build_request_body(request);
        let cache_hints = (self.cache_hints.as_ref()).is_some_and(|latch| latch.apply(&mut body));
        let mut req = self
            .http
            .post(&url)
            .header("content-type", "application/json")
            .json(&body)
            .timeout(crate::harness_api::net::total_timeout(request.stream));
        let key = match &self.credential {
            ApiCredential::Harness(binding) => Some(
                binding
                    .resolve(&url)
                    .map_err(crate::harness_loop::RouteRefusal::into_daemon_error)?,
            ),
            other => other.current(),
        };
        let fingerprint = key.as_ref().map(crate::vault::SecretString::fingerprint);
        if let Some(key) = key {
            req = req.bearer_auth(key.expose());
        } else if !matches!(self.credential, ApiCredential::None) {
            return Err(DaemonError::OpenAiApiError(
                "route credential unavailable".into(),
            ));
        }
        let response = execution
            .bind_http(
                rsid_store::model_control::registry::RuntimeExecutionRoute::SessionHarnessOpenRouterHttp,
                req,
            )
            .send("OpenRouter")
            .await
            .map_err(errors::transport)?;
        Ok((response, fingerprint, cache_hints))
    }
    pub fn new(explicit_key: Option<&str>) -> Result<Self> {
        let credential = ApiCredential::for_slot(explicit_key, Some(crate::vault::Slot::Openai));
        let base_url = rsi_common::identity::env_var("OPENAI_API_BASE_URL")
            .unwrap_or_else(|_| "https://api.openai.com/v1".into());

        let http = crate::harness_api::net::client()?;

        Ok(Self {
            http,
            credential,
            base_url,
            execution_route:
                rsid_store::model_control::registry::RuntimeExecutionRoute::SessionHarnessOpenAiHttp,
            replay_reasoning: false,
            cache_hints: None,
            max_output_tokens_ceiling: None,
            quirks: ProviderQuirks {
                native_tools: true,
                ..Default::default()
            },
        })
    }

    /// Create with explicit base URL and credential (for compatible
    /// providers). The credential is evaluated on every request.
    pub fn with_config(
        base_url: String,
        credential: ApiCredential,
        quirks: ProviderQuirks,
    ) -> Result<Self> {
        let http = crate::harness_api::net::client()?;

        Ok(Self {
            http,
            credential,
            base_url,
            quirks,
            execution_route:
                rsid_store::model_control::registry::RuntimeExecutionRoute::SessionHarnessOpenAiHttp,
            replay_reasoning: false,
            cache_hints: None,
            max_output_tokens_ceiling: None,
        })
    }

    /// #4556: the route's top-level `reasoning_effort` vocabulary, resolved
    /// per model by `resolve_provider`.
    pub fn with_reasoning_wire(
        mut self,
        wire: rsid_store::store_support::compatible_table::ReasoningEffortWire,
    ) -> Self {
        self.quirks.reasoning_effort = wire;
        self
    }

    /// A test route that replays reasoning without the OpenRouter transport.
    #[cfg(any(test, feature = "test-seam"))]
    pub fn with_reasoning_replay(mut self, replay: bool) -> Self {
        self.replay_reasoning = replay;
        self
    }

    pub fn openrouter() -> Result<Self> {
        Self::openrouter_with(
            crate::openrouter::OPENROUTER_API_BASE_URL.to_string(),
            ApiCredential::for_slot_only(crate::vault::Slot::Openrouter),
        )
    }

    pub(crate) fn catalog_route(
        base_url: String,
        credential: ApiCredential,
        quirks: ProviderQuirks,
        max_output_tokens: u32,
    ) -> Result<Self> {
        use crate::harness_api::net::{CONNECT_TIMEOUT, OVERALL_CAP};
        let http = rsi_common::http_client::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(OVERALL_CAP)
            .build()
            .map_err(|e| DaemonError::Process(format!("HTTP client build error: {e}")))?;
        Ok(Self::chat_completions(
            http,
            base_url,
            credential,
            quirks,
            Some(max_output_tokens),
        ))
    }

    fn openrouter_with(base_url: String, credential: ApiCredential) -> Result<Self> {
        Ok(Self::chat_completions(
            crate::harness_api::net::client()?,
            base_url,
            credential,
            ProviderQuirks {
                native_tools: true,
                ..Default::default()
            },
            None,
        ))
    }

    fn chat_completions(
        http: reqwest::Client,
        base_url: String,
        credential: ApiCredential,
        quirks: ProviderQuirks,
        max_output_tokens_ceiling: Option<u32>,
    ) -> Self {
        Self {
            http,
            credential,
            base_url,
            quirks,
            execution_route:
                rsid_store::model_control::registry::RuntimeExecutionRoute::SessionHarnessOpenRouterHttp,
            replay_reasoning: true,
            cache_hints: Some(openrouter_cache_hints(&OPENROUTER_CACHE_HINTS_REFUSED)),
            max_output_tokens_ceiling,
        }
    }

    /// #5962: the route's reasoning field. OpenRouter normalises it under
    /// `reasoning.effort`; a route whose quirks name an effort vocabulary takes a
    /// top-level `reasoning_effort`; any other route sends no effort.
    fn reasoning_field(&self) -> ReasoningField {
        if self.execution_route
            == rsid_store::model_control::registry::RuntimeExecutionRoute::SessionHarnessOpenRouterHttp
        {
            ReasoningField::OpenRouterReasoning
        } else if self.quirks.reasoning_effort != ReasoningEffortWire::None {
            ReasoningField::ChatReasoningEffort
        } else {
            ReasoningField::None
        }
    }

    /// The error of a failed response. #7510: a 400 that names a cache hint the
    /// request carried latches the hints off and fails the attempt as retryable.
    async fn failed(
        &self,
        resp: reqwest::Response,
        fingerprint: Option<String>,
        cache_hints: bool,
    ) -> DaemonError {
        let status = resp.status().as_u16();
        let (mut error, body) = errors::classify_response_body(resp).await;
        // A provider may quote the Authorization header in its error message.
        if matches!(self.credential, ApiCredential::Harness(_))
            && let DaemonError::StructuredRpc { data, .. } = &mut error
            && let Some(fields) = data.as_object_mut()
        {
            fields.remove("provider_message");
        }
        if let Some(retry) =
            (self.cache_hints.as_ref()).and_then(|latch| latch.refusal(cache_hints, status, &body))
        {
            return retry;
        }
        if matches!(
            ProviderError::from_daemon_error(&error).map(|error| error.class),
            Some(ProviderErrorClass::CreditExhausted)
        ) && let Some(fingerprint) = fingerprint
        {
            self.credential.mark_exhausted(&fingerprint, status);
        }
        error
    }

    /// The wire shape lives in `rsid-harness`; the route and quirks are resolved here.
    fn build_request_body(&self, request: &ChatRequest) -> Value {
        let route = self.route_capabilities(&request.model);
        // The field is the route's fact; the vocabulary stays the quirks' (transport truth).
        let reasoning_effort = if route.reasoning == ReasoningField::ChatReasoningEffort {
            self.quirks.reasoning_effort
        } else {
            ReasoningEffortWire::None
        };
        let mut body = openai_wire::build_request_body(
            request,
            &openai_wire::ChatCompletionsWire {
                merge_system_into_user: self.quirks.merge_system_into_user,
                native_tools: self.quirks.native_tools,
                max_tokens_field: self.quirks.max_tokens_field.field_name(),
                tool_choice_none: self.quirks.tool_choice_none,
                disable_streaming: self.quirks.disable_streaming,
                openrouter_reasoning: route.reasoning == ReasoningField::OpenRouterReasoning,
                // #3170: OpenRouter takes the model's earlier thinking back on
                // the tool-call chain; every other route is unchanged.
                replay_reasoning: route.reasoning_replay,
                reasoning_effort_wire: &|effort| reasoning_effort.wire_value(effort),
            },
        );
        if let Some(ceiling) = self.max_output_tokens_ceiling {
            let field = self.quirks.max_tokens_field.field_name();
            let requested = request
                .max_tokens
                .or(self.quirks.default_max_output_tokens)
                .unwrap_or(ceiling);
            body[field] = serde_json::json!(requested.min(ceiling));
        }
        rsid_harness::effort_trace::trace_effort_on_wire(
            if route.reasoning == ReasoningField::OpenRouterReasoning {
                rsid_harness::effort_trace::EffortRoute::OpenRouter
            } else {
                rsid_harness::effort_trace::EffortRoute::OpenAiChat
            },
            &body,
        );
        body
    }
}

#[async_trait::async_trait]
impl ApiProvider for OpenAiApiProvider {
    async fn chat(
        &self,
        request: &ChatRequest,
        execution: ModelExecutionCapability,
    ) -> Result<ChatResponse> {
        let (resp, fingerprint, cache_hints) = if self.execution_route
            == rsid_store::model_control::registry::RuntimeExecutionRoute::SessionHarnessOpenRouterHttp
        {
            self.send_openrouter_request(request, execution).await?
        } else {
            self.send_openai_request(request, execution).await?
        };

        if !resp.status().is_success() {
            return Err(self.failed(resp, fingerprint, cache_hints).await);
        }

        let json: Value = bounded_body::read_json_bounded(resp, "OpenAI").await?;

        openai_wire::parse_chat_response(&json)
            .map_err(|message| DaemonError::Process(message.into()))
    }

    async fn stream_chat(
        &self,
        request: &ChatRequest,
        chunk_tx: mpsc::Sender<StreamChunk>,
        cancel: &tokio_util::sync::CancellationToken,
        execution: ModelExecutionCapability,
    ) -> Result<ChatResponse> {
        if self.quirks.disable_streaming {
            let response = self.chat(request, execution).await?;
            let _ = chunk_tx
                .send(StreamChunk {
                    delta_text: response.content.clone(),
                    tool_call_deltas: Vec::new(),
                    is_final: true,
                    usage: Some(response.usage.clone()),
                    stop_reason: response.stop_reason.clone(),
                    warning: None,
                })
                .await;
            return Ok(response);
        }

        let (resp, fingerprint, cache_hints) = if self.execution_route
            == rsid_store::model_control::registry::RuntimeExecutionRoute::SessionHarnessOpenRouterHttp
        {
            self.send_openrouter_request(request, execution).await?
        } else {
            self.send_openai_request(request, execution).await?
        };

        if !resp.status().is_success() {
            return Err(self.failed(resp, fingerprint, cache_hints).await);
        }

        let streamed = read_openai_sse_stream(
            resp,
            &chunk_tx,
            cancel,
            StreamBudget::for_max_output_tokens(
                request
                    .max_tokens
                    .or(self.default_max_output_tokens())
                    .map(|n| self.max_output_tokens_ceiling.map_or(n, |cap| n.min(cap))),
            ),
        )
        .await?;

        let tool_calls = openai_wire::convert_tool_calls(streamed.tool_calls);

        Ok(ChatResponse {
            content: streamed.content,
            tool_calls,
            usage: streamed.usage,
            reasoning_content: streamed.reasoning,
            reasoning_details: streamed.reasoning_details,
            stop_reason: streamed.finish_reason,
        })
    }

    fn supports_native_tools(&self) -> bool {
        self.quirks.native_tools
    }

    fn default_max_output_tokens(&self) -> Option<u32> {
        self.quirks.default_max_output_tokens
    }

    fn accepts_tool_choice_none(&self) -> bool {
        self.quirks.native_tools && self.quirks.tool_choice_none
    }

    fn supports_image_input(&self, model: &str) -> bool {
        crate::provider_capabilities::supports_image_input(model)
    }

    /// Chat Completions has no hosted tools or context editing on any route.
    fn route_capabilities(&self, _model: &str) -> RouteCapabilities {
        RouteCapabilities::chat_completions(self.reasoning_field(), self.replay_reasoning)
    }

    fn name(&self) -> &str {
        "openai"
    }

    fn supports_streaming(&self) -> bool {
        !self.quirks.disable_streaming
    }
}

#[cfg(test)]
mod route_tests {
    use super::*;
    use rsid_store::store_support::compatible_table::ReasoningEffortWire;
    use serde_json::json;

    fn request(messages: Vec<ChatMessage>) -> ChatRequest {
        ChatRequest {
            messages,
            model: "test-model".into(),
            temperature: None,
            max_tokens: None,
            tools: Vec::new(),
            stream: false,
            reasoning_effort: None,
            context_editing: false,
            tool_choice_none: false,
            reasoning_max_tokens: None,
            provider_order: None,
            cache: Default::default(),
        }
    }

    #[test]
    fn stored_follow_up_replays_calls_on_direct_and_openrouter_routes() {
        use rsi_common::types::{ConversationEvent, EventType};
        use rsid_harness::normalize::{RepairCount, normalize_history};

        let events: Vec<ConversationEvent> = serde_json::from_str(include_str!(
            "../../../../rsid-harness/src/fixtures/follow_up_stored_events.json"
        ))
        .unwrap();
        let mut messages = rsid_harness::history::rebuild_history(&events[..12]);
        assert_eq!(normalize_history(&mut messages), RepairCount::default());
        let mut req = request(messages);
        req.reasoning_effort = Some("low".into());
        let direct = OpenAiApiProvider::with_config(
            "https://api.inceptionlabs.ai/v1".into(),
            ApiCredential::None,
            ProviderQuirks {
                native_tools: true,
                ..Default::default()
            },
        )
        .unwrap();
        let router = OpenAiApiProvider::openrouter().unwrap();
        for (provider, model) in [(&direct, "mercury-2.5"), (&router, "test/reasoner")] {
            req.model = model.into();
            let body = provider.build_request_body(&req);
            let wire = body["messages"].as_array().unwrap();
            let calls: Vec<_> = wire
                .iter()
                .flat_map(|m| m["tool_calls"].as_array().into_iter().flatten())
                .collect();
            let results: Vec<_> = wire.iter().filter(|m| m["role"] == "tool").collect();
            assert_eq!(calls.len(), 4, "{model}");
            assert_eq!(results.len(), 4, "{model}");
            assert!(wire.iter().any(|m| {
                m["tool_calls"]
                    .as_array()
                    .is_some_and(|calls| calls.len() == 2)
            }));
            for (call, row) in calls.iter().zip(
                events
                    .iter()
                    .filter(|e| e.sequence < 11 && e.event_type == EventType::ToolUse),
            ) {
                assert_eq!(call["id"].as_str(), row.tool_use_id.as_deref());
                assert_eq!(call["function"]["name"].as_str(), row.tool_name.as_deref());
                assert_eq!(
                    call["function"]["arguments"],
                    row.tool_input.as_ref().unwrap().to_string()
                );
                let result = results
                    .iter()
                    .find(|m| m["tool_call_id"] == call["id"])
                    .unwrap();
                let stored = events
                    .iter()
                    .find(|e| {
                        e.event_type == EventType::ToolResult && e.tool_use_id == row.tool_use_id
                    })
                    .unwrap();
                if stored.metadata.as_ref().unwrap()["is_error"] == true {
                    let error: Value =
                        serde_json::from_str(result["content"].as_str().unwrap()).unwrap();
                    assert_eq!(error["error"]["type"], "tool_execution");
                    assert_eq!(error["error"]["message"], stored.content);
                } else {
                    assert_eq!(result["content"], stored.content);
                }
            }
            assert_eq!(wire.last().unwrap()["role"], "user");
        }
        assert_eq!(
            router.build_request_body(&req)["reasoning"]["effort"],
            "low"
        );
    }

    /// #1061: OpenRouter requests carry the reasoning effort as
    /// `reasoning.effort`; other chat-completions routes do not.
    #[test]
    fn openrouter_body_carries_reasoning_effort() {
        let mut req = request(vec![ChatMessage::user("hi")]);
        req.reasoning_effort = Some("low".into());
        let body = OpenAiApiProvider::openrouter()
            .unwrap()
            .build_request_body(&req);
        assert_eq!(body["reasoning"], json!({"effort": "low"}));
        let body = OpenAiApiProvider::new(Some("key"))
            .unwrap()
            .build_request_body(&req);
        assert!(body.get("reasoning").is_none());
    }

    /// #7286: a separate reasoning budget and a pinned upstream reach the
    /// OpenRouter body (the budget replaces the effort); another route sends
    /// neither, and a request without them is unchanged.
    #[test]
    fn openrouter_body_carries_the_reasoning_budget_and_the_upstream_pin() {
        let mut req = request(vec![ChatMessage::user("hi")]);
        req.reasoning_effort = Some("high".into());
        let router = OpenAiApiProvider::openrouter().unwrap();
        let plain = router.build_request_body(&req);
        assert_eq!(plain["reasoning"], json!({"effort": "high"}));
        assert!(plain.get("provider").is_none());
        req.reasoning_max_tokens = Some(4096);
        req.provider_order = Some(vec!["deepseek".into(), "novita".into()]);
        let body = router.build_request_body(&req);
        assert_eq!(body["reasoning"], json!({"max_tokens": 4096}));
        assert_eq!(
            body["provider"],
            json!({"order": ["deepseek", "novita"], "allow_fallbacks": false})
        );
        let direct = OpenAiApiProvider::new(Some("key"))
            .unwrap()
            .build_request_body(&req);
        assert!(direct.get("reasoning").is_none());
        assert!(direct.get("provider").is_none());
    }

    /// #4509, #4511: OpenRouter and Bedrock sessions may run on the Harness
    /// loop instead of the Codex CLI. The effort RSI pins for them under a
    /// ceiling, for a model RSI has no ladder for, is one both routes carry:
    /// OpenRouter's `reasoning.effort` and the Bedrock Responses
    /// `reasoning.effort`.
    #[test]
    fn the_effort_pinned_under_a_ceiling_reaches_the_harness_routed_requests() {
        use rsi_common::harness_manager_v2::ManagerLaunchChoiceV2;
        use rsi_common::types::SessionProvider;
        let pin = |provider, model: &str| {
            ManagerLaunchChoiceV2 {
                provider,
                model: model.into(),
                effort: None,
            }
            .pinned_under(Some("max"))
            .effort
        };
        let mut req = request(vec![ChatMessage::user("hi")]);
        req.reasoning_effort = pin(SessionProvider::OpenRouter, "acme/reasoner-1");
        assert_eq!(req.reasoning_effort.as_deref(), Some("high"));
        let body = OpenAiApiProvider::openrouter()
            .unwrap()
            .build_request_body(&req);
        assert_eq!(body["reasoning"], json!({"effort": "high"}));
        req.reasoning_effort = pin(SessionProvider::Bedrock, "acme.reasoner-v1:0");
        assert_eq!(req.reasoning_effort.as_deref(), Some("high"));
        let body = rsid_harness::providers::openai_responses::request_body(&req);
        assert_eq!(body["reasoning"], json!({"effort": "high"}));
    }

    #[test]
    fn direct_openai_and_openrouter_routes_carry_the_effort_they_can_4556() {
        use rsid_store::store_support::compatible_table::harness_chat_effort_wire;
        let direct = |model: &str, effort: &str| {
            let mut req = request(vec![ChatMessage::user("hi")]);
            req.model = model.into();
            req.reasoning_effort = Some(effort.into());
            OpenAiApiProvider::new(Some("key"))
                .unwrap()
                .with_reasoning_wire(harness_chat_effort_wire(model))
                .build_request_body(&req)
        };
        assert_eq!(
            direct("gpt-5.6-sol", "medium")["reasoning_effort"],
            "medium"
        );
        assert_eq!(direct("gpt-5.6-sol", "xhigh")["reasoning_effort"], "xhigh");
        assert_eq!(direct("gpt-5.6-sol", "max")["reasoning_effort"], "max");
        assert_eq!(direct("o3-mini", "low")["reasoning_effort"], "low");
        assert!(direct("gpt-4o", "low").get("reasoning_effort").is_none());
        let mut req = request(vec![ChatMessage::user("hi")]);
        for (asked, sent) in [("xhigh", "high"), ("max", "high"), ("medium", "medium")] {
            req.reasoning_effort = Some(asked.into());
            let body = OpenAiApiProvider::openrouter()
                .unwrap()
                .build_request_body(&req);
            assert_eq!(body["reasoning"], json!({"effort": sent}), "{asked}");
        }
        req.reasoning_effort = Some("ultra".into());
        let body = OpenAiApiProvider::openrouter()
            .unwrap()
            .build_request_body(&req);
        assert!(body.get("reasoning").is_none());
    }

    fn mercury_provider() -> OpenAiApiProvider {
        let entry = rsid_store::store_support::compatible_table::lookup("mercury-2")
            .expect("the mercury table entry");
        OpenAiApiProvider::with_config(
            entry.base_url.to_string(),
            ApiCredential::None,
            entry.quirks.clone(),
        )
        .unwrap()
    }

    fn probe_spec() -> HarnessToolSpec {
        HarnessToolSpec {
            name: "probe_tool".into(),
            description: "Probe.".into(),
            parameters_json: r#"{"type":"object"}"#.into(),
            freeform: None,
            kind: HarnessToolSpecKind::Function,
        }
    }

    /// #2253: the Mercury route sends `reasoning_effort` and
    /// `max_completion_tokens`, and never `max_tokens`, `diffusing`,
    /// `parallel_tool_calls` or a `developer` role.
    #[test]
    fn mercury_body_carries_effort_and_completion_cap_and_nothing_it_must_not_get() {
        let mut req = request(vec![
            ChatMessage::system("You are an agent."),
            ChatMessage::user("hi"),
        ]);
        req.model = "mercury-2".into();
        req.max_tokens = Some(16_384);
        req.reasoning_effort = Some("low".into());
        req.tools = vec![probe_spec()];
        req.stream = true;
        let body = mercury_provider().build_request_body(&req);

        assert_eq!(body["reasoning_effort"], "low");
        assert_eq!(body["max_completion_tokens"], 16_384);
        for absent in [
            "max_tokens",
            "diffusing",
            "parallel_tool_calls",
            "reasoning",
            "tool_choice",
            "temperature",
        ] {
            assert!(body.get(absent).is_none(), "{absent} in {body}");
        }
        assert_eq!(body["tools"][0]["function"]["name"], "probe_tool");
        assert!(body["tools"][0]["function"].get("strict").is_none());
        assert!(
            body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .all(|message| message["role"] != "developer")
        );
        // Another route keeps today's body: `max_tokens`, no effort.
        let plain = OpenAiApiProvider::with_config(
            "http://localhost".into(),
            ApiCredential::None,
            ProviderQuirks {
                native_tools: true,
                ..Default::default()
            },
        )
        .unwrap()
        .build_request_body(&req);
        assert_eq!(plain["max_tokens"], 16_384);
        assert!(plain.get("max_completion_tokens").is_none());
        assert!(plain.get("reasoning_effort").is_none());
    }

    /// #2253: RSI efforts map onto Mercury's `instant|low|medium|high`.
    #[test]
    fn mercury_effort_mapping_table() {
        let provider = mercury_provider();
        for (rsi_effort, wire) in [
            ("minimal", Some("instant")),
            ("none", Some("instant")),
            ("low", Some("low")),
            ("medium", Some("medium")),
            ("high", Some("high")),
            ("xhigh", Some("high")),
            ("max", Some("high")),
            ("MAX", Some("high")),
            ("ultra", None),
            ("diffusing", None),
        ] {
            let mut req = request(vec![ChatMessage::user("hi")]);
            req.reasoning_effort = Some(rsi_effort.into());
            let body = provider.build_request_body(&req);
            assert_eq!(
                body.get("reasoning_effort").and_then(Value::as_str),
                wire,
                "RSI effort {rsi_effort}"
            );
        }
        // No session effort, no parameter: Mercury's own default applies.
        let body = provider.build_request_body(&request(vec![ChatMessage::user("hi")]));
        assert!(body.get("reasoning_effort").is_none());

        // The plain OpenAI-style wire has no `instant`.
        let mut req = request(vec![ChatMessage::user("hi")]);
        req.reasoning_effort = Some("minimal".into());
        let openai_style = OpenAiApiProvider::with_config(
            "http://localhost".into(),
            ApiCredential::None,
            ProviderQuirks {
                native_tools: true,
                reasoning_effort: ReasoningEffortWire::OpenAi,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            openai_style.build_request_body(&req)["reasoning_effort"],
            "low"
        );
    }

    /// #2603: the Local/custom helper route asks a reasoning model for no
    /// reasoning with a top-level `reasoning_effort: "none"`; a route without
    /// the quirk sends nothing.
    #[test]
    fn local_helper_wire_carries_reasoning_effort_none() {
        let mut req = request(vec![ChatMessage::user("title this")]);
        req.model = "gemma4:e4b".into();
        req.max_tokens = Some(200);
        req.reasoning_effort = Some("none".into());
        let local = OpenAiApiProvider::with_config(
            "http://localhost:11434/v1".into(),
            ApiCredential::None,
            ProviderQuirks {
                reasoning_effort: ReasoningEffortWire::OpenAiWithNone,
                ..Default::default()
            },
        )
        .unwrap();
        let body = local.build_request_body(&req);
        assert_eq!(body["reasoning_effort"], "none");
        assert_eq!(body["max_tokens"], 200);

        let plain = OpenAiApiProvider::with_config(
            "http://localhost:11434/v1".into(),
            ApiCredential::None,
            ProviderQuirks::default(),
        )
        .unwrap();
        assert!(
            plain
                .build_request_body(&req)
                .get("reasoning_effort")
                .is_none()
        );
    }

    /// #2253: `tool_choice: "none"` goes out only with tools, only when the
    /// loop asks, and only on a route whose quirk allows it.
    #[test]
    fn tool_choice_none_is_gated_by_the_route_quirk_and_needs_tools() {
        let mut req = request(vec![ChatMessage::user("hi")]);
        req.tools = vec![probe_spec()];
        req.tool_choice_none = true;
        let mercury = mercury_provider();
        assert!(mercury.accepts_tool_choice_none());
        assert_eq!(mercury.build_request_body(&req)["tool_choice"], "none");

        // Without the loop asking, or without tools, nothing is sent.
        req.tool_choice_none = false;
        assert!(
            mercury
                .build_request_body(&req)
                .get("tool_choice")
                .is_none()
        );
        req.tool_choice_none = true;
        req.tools.clear();
        assert!(
            mercury
                .build_request_body(&req)
                .get("tool_choice")
                .is_none()
        );

        // A route without the quirk never sends it, and tells the loop so.
        req.tools = vec![probe_spec()];
        let plain = OpenAiApiProvider::with_config(
            "http://localhost".into(),
            ApiCredential::None,
            ProviderQuirks {
                native_tools: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!plain.accepts_tool_choice_none());
        assert!(plain.build_request_body(&req).get("tool_choice").is_none());
        assert_eq!(mercury.default_max_output_tokens(), Some(16_384));
        assert_eq!(plain.default_max_output_tokens(), None);
    }

    // #9671: a catalog route lets recovery calls reach its ceiling while keeping smaller-capped profiles bounded.
    #[test]
    fn catalog_route_allows_recovery_ceiling_and_clamps_above_it_9671() {
        let shipped = OpenAiApiProvider::catalog_route(
            "http://127.0.0.1:1/api/v1".into(),
            ApiCredential::None,
            ProviderQuirks {
                native_tools: true,
                default_max_output_tokens: Some(8_192),
                ..Default::default()
            },
            32_768,
        )
        .unwrap();
        let mut req = request(vec![ChatMessage::user("go")]);
        req.max_tokens = Some(8_192);
        assert_eq!(shipped.build_request_body(&req)["max_tokens"], 8_192);
        req.max_tokens = Some(32_768);
        assert_eq!(shipped.build_request_body(&req)["max_tokens"], 32_768);
        req.max_tokens = Some(65_536);
        assert_eq!(shipped.build_request_body(&req)["max_tokens"], 32_768);

        let bounded = OpenAiApiProvider::catalog_route(
            "http://127.0.0.1:1/api/v1".into(),
            ApiCredential::None,
            ProviderQuirks {
                native_tools: true,
                max_tokens_field:
                    rsid_store::store_support::compatible_table::MaxTokensField::MaxCompletionTokens,
                default_max_output_tokens: Some(713),
                ..Default::default()
            },
            713,
        )
        .unwrap();
        req.max_tokens = Some(32_768);
        let body = bounded.build_request_body(&req);
        assert_eq!(body["max_completion_tokens"], 713);
        assert!(body.get("max_tokens").is_none());
    }

    #[test]
    fn openrouter_harness_uses_openrouter_endpoint_and_vault_slot() {
        let provider = OpenAiApiProvider::openrouter().unwrap();
        assert_eq!(
            provider.base_url,
            crate::openrouter::OPENROUTER_API_BASE_URL
        );
        assert_eq!(
            provider.execution_route,
            rsid_store::model_control::registry::RuntimeExecutionRoute::SessionHarnessOpenRouterHttp
        );
        assert!(matches!(
            provider.credential,
            ApiCredential::VaultSlotOnly {
                slot: crate::vault::Slot::Openrouter,
                ..
            }
        ));
        assert!(provider.supports_native_tools());

        // #3170: only the OpenRouter route replays reasoning.
        let mut thinking = ChatMessage::assistant("");
        thinking.reasoning = Some("earlier thoughts".into());
        let req = ChatRequest {
            messages: vec![ChatMessage::user("task"), thinking],
            model: "deepseek/deepseek-v4.1-flash".into(),
            temperature: None,
            max_tokens: None,
            tools: Vec::new(),
            stream: false,
            reasoning_effort: None,
            context_editing: false,
            tool_choice_none: false,
            reasoning_max_tokens: None,
            provider_order: None,
            cache: Default::default(),
        };
        assert_eq!(
            provider.build_request_body(&req)["messages"][1]["reasoning"],
            "earlier thoughts"
        );
        let other = OpenAiApiProvider::with_config(
            "http://localhost".into(),
            ApiCredential::None,
            ProviderQuirks::default(),
        )
        .unwrap();
        assert!(
            !other
                .build_request_body(&req)
                .to_string()
                .contains("earlier thoughts")
        );
    }

    #[test]
    fn chat_completions_local_unknown_and_openrouter_routes_have_no_hosted_tools() {
        for base_url in [
            "http://localhost:11434/v1",
            "https://unknown-compatible-route.test/v1",
            "https://openrouter.ai/api/v1",
        ] {
            let provider = OpenAiApiProvider::with_config(
                base_url.into(),
                ApiCredential::None,
                ProviderQuirks::default(),
            )
            .unwrap();
            let capabilities = provider.route_capabilities("test-model");
            assert!(capabilities.hosted_tools.is_empty(), "{base_url}");

            let mut request = request(vec![ChatMessage::user("search")]);
            request.tools = capabilities.hosted_specs();
            let body = provider.build_request_body(&request);
            assert!(body.get("tools").is_none(), "{base_url}");
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod cache_hint_tests {
    use super::*;
    use rsid_store::model_control::registry::RuntimeExecutionRoute;
    use serde_json::json;
    use std::sync::atomic::{AtomicBool, Ordering};
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path},
    };

    fn openrouter_at(uri: String, latch: &'static AtomicBool) -> OpenAiApiProvider {
        let mut provider = OpenAiApiProvider::with_config(
            uri,
            ApiCredential::explicit(Some("test-openrouter-key")),
            ProviderQuirks {
                native_tools: true,
                ..Default::default()
            },
        )
        .unwrap();
        provider.execution_route = RuntimeExecutionRoute::SessionHarnessOpenRouterHttp;
        provider.cache_hints = Some(openrouter_cache_hints(latch));
        provider
    }

    fn keyed(model: &str) -> ChatRequest {
        ChatRequest {
            cache: RequestCache {
                session_key: Some("rsi-0123".into()),
                ..RequestCache::default()
            },
            ..ChatRequest::one_off(model, vec![ChatMessage::user("go")], Some(64))
        }
    }

    fn execution() -> ModelExecutionCapability {
        ModelExecutionCapability::for_test(RuntimeExecutionRoute::SessionHarnessOpenRouterHttp)
    }

    /// #7510: OpenRouter sends `session_id` and, for an Anthropic upstream, the
    /// request-level `cache_control`. A 400 that names neither stays a bad
    /// request; a 400 that names one latches both off and fails the attempt as
    /// retryable, and the retried attempt goes out without them.
    #[tokio::test]
    async fn a_refused_cache_hint_latches_openrouter_off_it() {
        let request = keyed("anthropic/claude-sonnet-5");
        let latch: &'static AtomicBool = Box::leak(Box::new(AtomicBool::new(false)));

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({"error":{
                "message":"max_tokens is too large", "code":400,
            }})))
            .mount(&server)
            .await;
        let error = openrouter_at(server.uri(), latch)
            .chat(&request, execution())
            .await
            .unwrap_err();
        assert_eq!(
            ProviderError::from_daemon_error(&error).unwrap().class,
            ProviderErrorClass::BadRequest
        );
        assert!(!latch.load(Ordering::Relaxed));
        let sent: Value =
            serde_json::from_slice(&server.received_requests().await.unwrap()[0].body).unwrap();
        assert_eq!(sent["session_id"], "rsi-0123");
        assert_eq!(sent["cache_control"], json!({"type":"ephemeral"}));

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({"error":{
                "message":"Unrecognized request argument supplied: session_id", "code":400,
            }})))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "choices":[{"message":{"role":"assistant","content":"done"},"finish_reason":"stop"}],
            })))
            .mount(&server)
            .await;
        let provider = openrouter_at(server.uri(), latch);
        let error = provider.chat(&request, execution()).await.unwrap_err();
        let refused = ProviderError::from_daemon_error(&error).unwrap();
        assert_eq!(refused.class, ProviderErrorClass::Transient);
        assert!(refused.retryable());
        assert!(latch.load(Ordering::Relaxed));
        assert_eq!(
            provider.chat(&request, execution()).await.unwrap().content,
            "done"
        );
        let recorded = server.received_requests().await.unwrap();
        let retried: Value = serde_json::from_slice(&recorded[1].body).unwrap();
        assert!(retried.get("session_id").is_none(), "{retried}");
        assert!(retried.get("cache_control").is_none(), "{retried}");
        assert_eq!(retried["model"], "anthropic/claude-sonnet-5");
    }
}
