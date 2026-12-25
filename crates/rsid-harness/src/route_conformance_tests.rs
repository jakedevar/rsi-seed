//! #5962 slice 2: fixture-backed conformance of each route's schema dialect,
//! reasoning fields, hosted-tool denial and fallback, and tool policy, one
//! protocol at a time. `fixtures/route_conformance.json` pins the exact wire form
//! the route facts produce, so a change to a fact that alters an outgoing request
//! fails here.

use super::*;
use crate::errors::from_http;
use crate::hosted_fallback::{self, HostedFallback};
use crate::providers::{anthropic, openai_api, openai_responses};
use crate::tools::policy::ToolPolicyRuntime;
use crate::types::{ChatMessage, ChatRequest, HarnessFreeformToolFormat, ToolCall};
use rsi_common::harness_tool_policy::{HarnessToolPolicy, WebAccessMode};
use serde_json::{Value, json};

fn fixture() -> Value {
    serde_json::from_str(include_str!("fixtures/route_conformance.json"))
        .unwrap_or_else(|error| panic!("route_conformance.json: {error}"))
}

/// The client tools of the fixture: an object schema, a top-level `allOf`, a
/// top-level `oneOf`, a freeform tool and an unparseable schema.
fn fixture_tools(fixture: &Value) -> Vec<HarnessToolSpec> {
    fixture["tools"]
        .as_array()
        .unwrap_or_else(|| panic!("fixture tools"))
        .iter()
        .map(|tool| HarnessToolSpec {
            name: tool["name"].as_str().unwrap_or_default().to_owned(),
            description: tool["description"].as_str().unwrap_or_default().to_owned(),
            parameters_json: match &tool["parameters"] {
                Value::String(raw) => raw.clone(),
                schema => schema.to_string(),
            },
            freeform: tool
                .get("freeform")
                .map(|format| HarnessFreeformToolFormat {
                    r#type: format["type"].as_str().unwrap_or_default().to_owned(),
                    syntax: format["syntax"].as_str().unwrap_or_default().to_owned(),
                    definition: format["definition"].as_str().unwrap_or_default().to_owned(),
                }),
            kind: HarnessToolSpecKind::Function,
        })
        .collect()
}

/// The routes under test, by the fixture's names.
fn route(name: &str) -> (RouteCapabilities, &'static str) {
    match name {
        "anthropic_direct_adaptive" => (
            RouteCapabilities::anthropic_messages(true, "claude-opus-5-5", true),
            "claude-opus-5-5",
        ),
        "anthropic_direct_budget" => (
            RouteCapabilities::anthropic_messages(true, "claude-haiku-4-5", false),
            "claude-haiku-4-5",
        ),
        "anthropic_bedrock" => (
            RouteCapabilities::anthropic_messages(false, "us.anthropic.claude-opus-5-5-v1:0", true),
            "us.anthropic.claude-opus-5-5-v1:0",
        ),
        "chat_unextended" => (RouteCapabilities::unextended(), "glm-5"),
        "chat_top_level_effort" => (
            RouteCapabilities::chat_completions(ReasoningField::ChatReasoningEffort, false),
            "gpt-5",
        ),
        "chat_openrouter" => (
            RouteCapabilities::chat_completions(ReasoningField::OpenRouterReasoning, true),
            "deepseek/deepseek-v4",
        ),
        "responses" => (RouteCapabilities::responses(), "openai.gpt-5.6-sol"),
        other => panic!("unknown fixture route {other}"),
    }
}

/// A chat-completions effort vocabulary standing in for a route's quirks.
fn chat_vocabulary(effort: &str) -> Option<&'static str> {
    match effort {
        "minimal" | "none" | "low" => Some("low"),
        "medium" => Some("medium"),
        "high" | "xhigh" | "max" => Some("high"),
        _ => None,
    }
}

/// The outgoing body for `request` on `route`, composed from the route facts the
/// way the daemon adapters compose it.
fn body_for(route: &RouteCapabilities, request: &ChatRequest) -> Value {
    match route.protocol {
        WireProtocol::AnthropicMessages => {
            let body = anthropic::build_request_body_with(
                request,
                &anthropic::MessagesWire {
                    context_editing_active: anthropic::context_editing_active(request, route),
                    adaptive_thinking: route.reasoning == ReasoningField::AnthropicAdaptive,
                    replay_thinking: route.reasoning_replay,
                },
            );
            // Bedrock is the Messages transport without hosted tools.
            if route.hosted_tools.is_empty() {
                anthropic::bedrock_body(body)
            } else {
                body
            }
        }
        WireProtocol::ChatCompletions => {
            let top_level = route.reasoning == ReasoningField::ChatReasoningEffort;
            openai_api::build_request_body(
                request,
                &openai_api::ChatCompletionsWire {
                    merge_system_into_user: false,
                    native_tools: true,
                    max_tokens_field: "max_tokens",
                    tool_choice_none: false,
                    disable_streaming: false,
                    openrouter_reasoning: route.reasoning == ReasoningField::OpenRouterReasoning,
                    replay_reasoning: route.reasoning_replay,
                    reasoning_effort_wire: &|effort| {
                        if top_level {
                            chat_vocabulary(effort)
                        } else {
                            None
                        }
                    },
                },
            )
        }
        WireProtocol::Responses => openai_responses::request_body(request),
    }
}

fn request(model: &str, tools: Vec<HarnessToolSpec>) -> ChatRequest {
    ChatRequest {
        messages: vec![ChatMessage::user("conformance")],
        model: model.to_owned(),
        temperature: Some(0.5),
        max_tokens: Some(1024),
        tools,
        stream: false,
        reasoning_effort: Some("high".into()),
        context_editing: true,
        tool_choice_none: false,
        reasoning_max_tokens: None,
        provider_order: None,
        cache: Default::default(),
    }
}

fn route_names(fixture: &Value) -> Vec<String> {
    fixture["routes"]
        .as_object()
        .unwrap_or_else(|| panic!("fixture routes"))
        .keys()
        .cloned()
        .collect()
}

/// Each route's facts are the fixture's: protocol, schema dialect, reasoning
/// field, replay, context editing and hosted tools.
#[test]
fn every_route_declares_exactly_the_fixture_facts() {
    let fixture = fixture();
    for name in route_names(&fixture) {
        let (route, _) = route(&name);
        let expected = &fixture["routes"][&name]["facts"];
        let actual = json!({
            "protocol": route.protocol,
            "schema_dialect": route.schema_dialect(),
            "reasoning": route.reasoning,
            "reasoning_replay": route.reasoning_replay,
            "server_context_editing": route.server_context_editing,
            "hosted_tools": route.hosted_tools,
        });
        assert_eq!(&actual, expected, "{name}");
    }
}

/// Schema conformance: the fixture tools plus the route's hosted tools go on the
/// wire exactly as pinned. Anthropic flattens top-level combinators into an object
/// schema and sends hosted tools as server tools; Chat sends client functions only,
/// schemas as declared; Responses sends the freeform tool as `custom`.
#[test]
fn every_route_sends_the_pinned_tool_wire_for_its_schema_dialect() {
    let fixture = fixture();
    for name in route_names(&fixture) {
        let (route, model) = route(&name);
        let mut tools = fixture_tools(&fixture);
        tools.extend(route.hosted_specs());
        let body = body_for(&route, &request(model, tools));
        // Routes that share a wire form name one pinned set.
        let pinned = fixture["routes"][&name]["wire_tools"]
            .as_str()
            .unwrap_or_else(|| panic!("{name}: wire_tools names a set"));
        assert_eq!(
            body["tools"], fixture["wire_tools"][pinned],
            "{name}: {}",
            body["tools"]
        );
        if route.schema_dialect() == SchemaDialect::AnthropicInputSchema {
            for tool in body["tools"].as_array().into_iter().flatten() {
                let Some(schema) = tool.get("input_schema") else {
                    continue;
                };
                assert_eq!(schema["type"], "object", "{name}: {tool}");
                for keyword in crate::providers::input_schema::TOP_LEVEL_COMBINATORS {
                    assert!(schema.get(keyword).is_none(), "{name}: {tool}");
                }
            }
        }
    }
}

/// Reasoning conformance: each route carries only its own reasoning field (and
/// keeps or drops temperature accordingly), and context editing only where the
/// route takes it.
#[test]
fn every_route_carries_only_its_own_reasoning_field() {
    let fixture = fixture();
    for name in route_names(&fixture) {
        let (route, model) = route(&name);
        let expected = &fixture["routes"][&name];
        let body = body_for(&route, &request(model, Vec::new()));
        for (key, value) in expected["reasoning_present"]
            .as_object()
            .into_iter()
            .flatten()
        {
            assert_eq!(&body[key], value, "{name}: {key} in {body}");
        }
        for key in expected["reasoning_absent"]
            .as_array()
            .into_iter()
            .flatten()
        {
            let key = key.as_str().unwrap_or_default();
            assert!(body.get(key).is_none(), "{name}: {key} in {body}");
        }
        assert_eq!(
            body.get("context_management").is_some(),
            route.server_context_editing,
            "{name}"
        );
    }
}

fn decision(fallback: Option<HostedFallback>) -> &'static str {
    match fallback {
        None => "surface",
        Some(HostedFallback::DropTools { .. }) => "drop_tools",
        Some(HostedFallback::RecordFailedCall { .. }) => "record_failed_call",
    }
}

/// Denial: a provider error is a hosted-tool rejection only on a route that sent
/// hosted tools, and on Anthropic only when the provider named one. Chat sends no
/// hosted tool, so every error surfaces there.
#[test]
fn hosted_rejections_are_decided_per_route_as_pinned() {
    let fixture = fixture();
    for case in fixture["hosted_rejections"]
        .as_array()
        .unwrap_or_else(|| panic!("fixture hosted_rejections"))
    {
        let status = u16::try_from(case["status"].as_u64().unwrap_or_default()).unwrap_or(0);
        let error = from_http(status, case["body"].as_str().unwrap_or_default(), None);
        for name in route_names(&fixture) {
            let (route, _) = route(&name);
            let mut tools = fixture_tools(&fixture);
            tools.extend(route.hosted_specs());
            let expected = case["expect"][route.protocol.surface()]
                .as_str()
                .unwrap_or("surface");
            let expected = if route.hosted_tools.is_empty() {
                "surface"
            } else {
                expected
            };
            assert_eq!(
                decision(hosted_fallback::decide(&error, &tools)),
                expected,
                "{name}: {}",
                case["name"]
            );
        }
    }
}

/// Fallback: the retry after a rejection drops the hosted tools and never puts a
/// transcript on the wire that the route refuses. On Anthropic a hosted call is a
/// provider-issued `server_tool_use`, so a failed hosted call and its client result
/// never reach the wire; on Responses the failed call stays a `web_search_call` item
/// with no client output.
#[test]
fn the_fallback_retry_drops_hosted_tools_and_sends_no_refused_pair() {
    let fixture = fixture();
    for name in ["anthropic_direct_adaptive", "responses"] {
        let (route, model) = route(name);
        let tools = fixture_tools(&fixture);
        let mut retry = request(model, tools.clone());
        let failed = ToolCall {
            id: "hosted-web_search-failed".into(),
            name: "web_search".into(),
            arguments: "{}".into(),
            hosted: true,
            hosted_result: None,
        };
        let mut assistant = ChatMessage::assistant("");
        assistant.tool_calls.push(failed.clone());
        retry.messages.push(assistant);
        retry.messages.push(ChatMessage::tool_error_result(
            &failed.id,
            "Error: hosted tool web_search was rejected by the provider",
        ));
        let body = body_for(&route, &retry);
        let wire = body.to_string();
        match route.protocol {
            WireProtocol::AnthropicMessages => {
                assert!(!wire.contains("server_tool_use"), "{name}: {wire}");
                assert!(!wire.contains(&failed.id), "{name}: {wire}");
                assert_eq!(
                    body["tools"].as_array().map(Vec::len),
                    Some(tools.len()),
                    "{name}"
                );
            }
            WireProtocol::Responses => {
                let input = body["input"].as_array().cloned().unwrap_or_default();
                assert!(input.contains(&json!({"type":"web_search_call", "id":failed.id})));
                assert!(
                    !input
                        .iter()
                        .any(|item| item.get("call_id") == Some(&json!(failed.id))),
                    "{name}: {wire}"
                );
                assert!(
                    !body["tools"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .any(|tool| tool["type"] == "web_search"),
                    "{name}: {wire}"
                );
            }
            WireProtocol::ChatCompletions => panic!("{name}: Chat Completions has no hosted tools"),
        }
    }
}

/// Tool policy: the session policy only narrows a route's hosted tools; it never
/// adds one the route lacks, and the route facts never add one the policy denies.
#[test]
fn tool_policy_only_narrows_each_routes_hosted_tools() {
    let fixture = fixture();
    let policies = [
        ("default", HarnessToolPolicy::default()),
        (
            "web_disabled",
            HarnessToolPolicy {
                web_access: Some(WebAccessMode::Disabled),
                ..HarnessToolPolicy::default()
            },
        ),
        (
            "deny_web_fetch",
            HarnessToolPolicy {
                denied_tools: vec!["web_fetch".into()],
                ..HarnessToolPolicy::default()
            },
        ),
        (
            "enable_every_web_tool",
            HarnessToolPolicy {
                enabled_tools: Some(vec!["web_search".into(), "web_fetch".into()]),
                ..HarnessToolPolicy::default()
            },
        ),
    ];
    for name in route_names(&fixture) {
        let (route, _) = route(&name);
        for (policy_name, policy) in &policies {
            let runtime = ToolPolicyRuntime::new(policy.clone());
            let advertised: Vec<String> = route
                .hosted_specs()
                .into_iter()
                .filter(|spec| runtime.hosted_spec_allowed(&spec.name))
                .map(|spec| spec.name)
                .collect();
            let expected: Vec<String> = fixture["routes"][&name]["hosted_by_policy"][policy_name]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|name| name.as_str().map(str::to_owned))
                .collect();
            assert_eq!(advertised, expected, "{name} under {policy_name}");
            assert!(advertised.iter().all(|tool| route.hosts(tool)), "{name}");
        }
    }
}

/// A model family never grants a protocol capability: the facts come from the
/// route alone, and every profile this build defines leaves them untouched (the
/// profile seams take no route facts as input).
#[test]
fn a_model_family_never_changes_a_routes_facts() {
    use crate::profile::{ProfileFamily, ProfileId, effective};
    for family in [
        ProfileFamily::Base,
        ProfileFamily::Anthropic,
        ProfileFamily::OpenAi,
        ProfileFamily::DeepSeek,
        ProfileFamily::ZAi,
        ProfileFamily::Google,
    ] {
        let profile = effective(ProfileId::latest(family)).unwrap_or_else(|| panic!("{family:?}"));
        assert_eq!(profile.hosted, crate::profile::HostedPreference::Base);
        assert_eq!(profile.reasoning, crate::profile::ReasoningPreference::Base);
    }
    // The same family's model on a route that declares nothing gets nothing.
    let unextended = RouteCapabilities::unextended();
    assert!(unextended.hosted_specs().is_empty());
    assert_eq!(unextended.reasoning, ReasoningField::None);
    assert!(!unextended.server_context_editing);
    assert!(!unextended.reasoning_replay);
    // A non-Claude model on a direct Messages route keeps the route's hosted
    // tools (the route, not the family, declares them) but never context editing.
    let gpt_on_messages = RouteCapabilities::anthropic_messages(true, "gpt-5", false);
    assert_eq!(gpt_on_messages.hosted_names(), ["web_search", "web_fetch"]);
    assert!(!gpt_on_messages.server_context_editing);
    // A hosted name on a protocol that has no such hosted tool is never advertised.
    let chat_with_a_stray_tool = RouteCapabilities {
        hosted_tools: vec![ANTHROPIC_WEB_SEARCH],
        ..RouteCapabilities::unextended()
    };
    assert!(chat_with_a_stray_tool.hosted_specs().is_empty());
}
