//! #5962 slice 2: what each Harness route's protocol supports, in one place.
//!
//! A route's capability facts answer the questions a model-family profile must
//! never answer for itself: which provider-hosted tools the route runs, which
//! reasoning request fields it carries, which tool-schema dialect it speaks and
//! whether it takes Anthropic server-side context editing. The daemon adapter that
//! owns the transport builds them (`ApiProvider::route_capabilities`); the wire
//! builders and the loop read them instead of re-deriving each fact from a
//! transport flag, a model prefix or a hosted spec's kind.
//!
//! Transport details (authentication, streaming, the output-token field, a route's
//! effort vocabulary, `tool_choice: "none"`) stay in the compatible table's
//! `ProviderQuirks`; these facts never restate them.
//!
//! Only an explicit route grants a capability. The constructors take the route
//! (transport, OpenRouter, an operator-declared Messages endpoint), never a model
//! family, and [`RouteCapabilities::unextended`], what any route that declares
//! nothing gets, has no hosted tool, no reasoning field and no context editing.

use crate::types::{HarnessToolSpec, HarnessToolSpecKind};
use serde::Serialize;

/// The wire protocol a route speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WireProtocol {
    /// Anthropic Messages, direct, at an operator-declared `/v1/messages`
    /// endpoint, or on Bedrock `InvokeModel`.
    AnthropicMessages,
    /// OpenAI Chat Completions: direct OpenAI, OpenRouter, the compatible table and
    /// any other explicit endpoint.
    ChatCompletions,
    /// OpenAI Responses (the Bedrock Responses route).
    Responses,
}

impl WireProtocol {
    /// The surface name hosted tool descriptions carry.
    #[must_use]
    pub fn surface(self) -> &'static str {
        match self {
            Self::AnthropicMessages => "anthropic_messages",
            Self::ChatCompletions => "chat_completions",
            Self::Responses => "openai_responses",
        }
    }

    /// How the protocol carries tool schemas.
    #[must_use]
    pub fn schema_dialect(self) -> SchemaDialect {
        match self {
            Self::AnthropicMessages => SchemaDialect::AnthropicInputSchema,
            Self::ChatCompletions => SchemaDialect::ChatFunctionParameters,
            Self::Responses => SchemaDialect::ResponsesFunctionOrCustom,
        }
    }

    /// The protocol a hosted spec kind belongs to; `None` for a client function.
    #[must_use]
    pub fn of_hosted(kind: &HarnessToolSpecKind) -> Option<Self> {
        match kind {
            HarnessToolSpecKind::Function | HarnessToolSpecKind::Deferred => None,
            HarnessToolSpecKind::AnthropicWebSearch { .. }
            | HarnessToolSpecKind::AnthropicWebFetch { .. } => Some(Self::AnthropicMessages),
            HarnessToolSpecKind::ResponsesWebSearch => Some(Self::Responses),
        }
    }
}

/// The tool-schema dialect of a protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SchemaDialect {
    /// Messages `input_schema`: an object schema at the top level, with a
    /// top-level `allOf`/`anyOf`/`oneOf` flattened (#5975). Hosted tools go as
    /// server tools.
    AnthropicInputSchema,
    /// Chat `function.parameters` as declared. Only client functions are sent; a
    /// freeform tool goes as its function schema and a hosted spec is never sent.
    ChatFunctionParameters,
    /// Responses `function.parameters` as declared; a freeform tool goes as a
    /// `custom` grammar tool and the hosted search as `web_search`.
    ResponsesFunctionOrCustom,
}

/// The reasoning request field a route carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningField {
    /// No reasoning field: the effort is not sent.
    None,
    /// `thinking: {type: adaptive}` plus `output_config.effort`, no temperature.
    AnthropicAdaptive,
    /// `thinking: {type: enabled, budget_tokens}` from the effort.
    AnthropicBudget,
    /// Top-level `reasoning_effort` in the route's own vocabulary
    /// (`ProviderQuirks::reasoning_effort`).
    ChatReasoningEffort,
    /// OpenRouter's normalised `reasoning.effort`.
    OpenRouterReasoning,
    /// Responses `reasoning.effort`.
    ResponsesReasoning,
}

/// A provider-hosted tool the route runs: the name the loop and the tool policy
/// know it by and the versioned wire type the protocol names it with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct HostedTool {
    pub name: &'static str,
    pub wire_type: &'static str,
}

/// Anthropic's hosted web search on the Messages API, the basic variant every
/// model takes.
pub const ANTHROPIC_WEB_SEARCH: HostedTool = HostedTool {
    name: "web_search",
    wire_type: "web_search_20250305",
};
/// Anthropic's hosted web fetch on the Messages API, the basic variant every
/// model takes.
pub const ANTHROPIC_WEB_FETCH: HostedTool = HostedTool {
    name: "web_fetch",
    wire_type: "web_fetch_20250910",
};
/// The dynamic-filtering web search variant (no beta header), offered only on
/// the models in [`DYNAMIC_FILTERING_WEB_MODELS`].
pub const ANTHROPIC_WEB_SEARCH_DYNAMIC: HostedTool = HostedTool {
    name: "web_search",
    wire_type: "web_search_20260209",
};
/// The dynamic-filtering web fetch variant (no beta header), offered only on
/// the models in [`DYNAMIC_FILTERING_WEB_MODELS`].
pub const ANTHROPIC_WEB_FETCH_DYNAMIC: HostedTool = HostedTool {
    name: "web_fetch",
    wire_type: "web_fetch_20260209",
};

/// #1247 (hub #5966): the Anthropic models that take the `_20260209` web
/// search / web fetch variants, per the Claude API reference (checked
/// 2026-11-09): Opus 5.5, 5, 4.8, 4.7, 4.6 and Sonnet 5.5, 5, 4.6. Entries are
/// exact model names (optionally with a `-YYYYMMDD` snapshot suffix), never
/// prefixes: Fable, Haiku and every model not listed here keep the basic
/// variants, so an unknown model never receives the new type.
const DYNAMIC_FILTERING_WEB_MODELS: [&str; 8] = [
    "claude-opus-5-5",
    "claude-opus-5",
    "claude-opus-4-8",
    "claude-opus-4-7",
    "claude-opus-4-6",
    "claude-sonnet-5-5",
    "claude-sonnet-5",
    "claude-sonnet-4-6",
];

/// Whether `model` takes the `_20260209` hosted web tool variants.
#[must_use]
pub fn supports_dynamic_filtering_web_tools(model: &str) -> bool {
    let model = model.trim();
    DYNAMIC_FILTERING_WEB_MODELS.iter().any(|name| {
        model == *name
            || model.strip_prefix(name).is_some_and(|suffix| {
                suffix
                    .strip_prefix('-')
                    .is_some_and(|date| date.len() == 8 && date.bytes().all(|b| b.is_ascii_digit()))
            })
    })
}

/// #7536: whether a Claude `model` takes tool search (`defer_loading` and
/// `tool_reference`): Claude 4.5 and later, per the tool-search docs (checked
/// 2026-11-21; Opus 4.1 and earlier do not). The name may carry a Bedrock
/// prefix (`us.anthropic.`) and a date or version suffix; any other family
/// or an unreadable name is `false`.
#[must_use]
pub fn supports_tool_search(model: &str) -> bool {
    let Some((_, rest)) = model.trim().split_once("claude-") else {
        return false;
    };
    let mut parts = rest.split('-');
    if !matches!(parts.next(), Some("opus" | "sonnet" | "haiku")) {
        return false;
    }
    let number = |part: Option<&str>| {
        part.filter(|part| (1..=2).contains(&part.len()))
            .and_then(|part| part.parse::<u32>().ok())
    };
    let Some(major) = number(parts.next()) else {
        return false;
    };
    (major, number(parts.next()).unwrap_or(0)) >= (4, 5)
}

/// The Responses hosted web search.
pub const RESPONSES_WEB_SEARCH: HostedTool = HostedTool {
    name: "web_search",
    wire_type: "web_search",
};

/// The protocol capability facts of one route for one model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RouteCapabilities {
    pub protocol: WireProtocol,
    pub reasoning: ReasoningField,
    /// The route takes an assistant message's `reasoning` / `reasoning_details`
    /// back: Chat Completions on the current turn's tool-call chain (#3170),
    /// Messages thinking blocks (#7281) and Responses reasoning items (#7289)
    /// in their place in each turn.
    pub reasoning_replay: bool,
    /// The route takes Messages `context_management` (server-side tool-result
    /// clearing) and its beta header.
    pub server_context_editing: bool,
    /// The hosted tools this route runs, in advertisement order. Empty unless the
    /// route explicitly declares them.
    pub hosted_tools: Vec<HostedTool>,
    /// #7536: the route takes `defer_loading` tool definitions and expands a
    /// `tool_reference` block in a tool result, so a hidden tool is declared once
    /// and a reveal never edits `tools[]`. Anthropic Messages, direct or on
    /// Bedrock `InvokeModel`, for a model with tool search
    /// ([`supports_tool_search`]).
    pub deferred_tool_loading: bool,
}

impl RouteCapabilities {
    /// A Chat Completions route that declares no extension: no hosted tool, no
    /// reasoning field, no replay, no context editing. The default of a route
    /// that says nothing about itself.
    #[must_use]
    pub fn unextended() -> Self {
        Self::chat_completions(ReasoningField::None, false)
    }

    /// The Anthropic Messages route. `direct` is the Messages HTTP API (Anthropic's
    /// own or an operator-declared `/v1/messages` endpoint), as opposed to Bedrock,
    /// which offers neither the hosted server tools nor context editing.
    /// `adaptive_thinking` comes from the model capability table.
    #[must_use]
    pub fn anthropic_messages(direct: bool, model: &str, adaptive_thinking: bool) -> Self {
        Self {
            protocol: WireProtocol::AnthropicMessages,
            reasoning: if adaptive_thinking {
                ReasoningField::AnthropicAdaptive
            } else {
                ReasoningField::AnthropicBudget
            },
            // #7281: every Messages route takes thinking blocks back in place.
            reasoning_replay: true,
            server_context_editing: direct && model.starts_with("claude"),
            hosted_tools: if direct && supports_dynamic_filtering_web_tools(model) {
                vec![ANTHROPIC_WEB_SEARCH_DYNAMIC, ANTHROPIC_WEB_FETCH_DYNAMIC]
            } else if direct {
                vec![ANTHROPIC_WEB_SEARCH, ANTHROPIC_WEB_FETCH]
            } else {
                Vec::new()
            },
            deferred_tool_loading: supports_tool_search(model),
        }
    }

    /// A Chat Completions route with its reasoning field and replay. Chat
    /// Completions has no hosted tools and no context editing.
    #[must_use]
    pub fn chat_completions(reasoning: ReasoningField, reasoning_replay: bool) -> Self {
        Self {
            protocol: WireProtocol::ChatCompletions,
            reasoning,
            reasoning_replay,
            server_context_editing: false,
            hosted_tools: Vec::new(),
            deferred_tool_loading: false,
        }
    }

    /// The OpenAI Responses route.
    #[must_use]
    pub fn responses() -> Self {
        Self {
            protocol: WireProtocol::Responses,
            reasoning: ReasoningField::ResponsesReasoning,
            // #7289: a turn's reasoning items go back in place.
            reasoning_replay: true,
            server_context_editing: false,
            hosted_tools: vec![RESPONSES_WEB_SEARCH],
            deferred_tool_loading: false,
        }
    }

    /// The tool-schema dialect of this route's protocol.
    #[must_use]
    pub fn schema_dialect(&self) -> SchemaDialect {
        self.protocol.schema_dialect()
    }

    /// Whether the route runs a hosted tool of this name.
    #[must_use]
    pub fn hosts(&self, name: &str) -> bool {
        self.hosted_tools.iter().any(|tool| tool.name == name)
    }

    /// The hosted tool names, in advertisement order.
    #[must_use]
    pub fn hosted_names(&self) -> Vec<String> {
        self.hosted_tools
            .iter()
            .map(|tool| tool.name.to_owned())
            .collect()
    }

    /// The specs the loop advertises for the route's hosted tools (before the
    /// session tool policy narrows them). A protocol without hosted tools yields
    /// none whatever `hosted_tools` says.
    #[must_use]
    pub fn hosted_specs(&self) -> Vec<HarnessToolSpec> {
        self.hosted_tools
            .iter()
            .filter_map(|tool| {
                let kind = match (self.protocol, tool.name) {
                    (WireProtocol::AnthropicMessages, "web_search") => {
                        HarnessToolSpecKind::AnthropicWebSearch {
                            wire_type: tool.wire_type.to_owned(),
                        }
                    }
                    (WireProtocol::AnthropicMessages, "web_fetch") => {
                        HarnessToolSpecKind::AnthropicWebFetch {
                            wire_type: tool.wire_type.to_owned(),
                        }
                    }
                    (WireProtocol::Responses, "web_search") => {
                        HarnessToolSpecKind::ResponsesWebSearch
                    }
                    _ => return None,
                };
                Some(HarnessToolSpec {
                    name: tool.name.to_owned(),
                    description: format!(
                        "Provider-hosted {name} on {surface}",
                        name = tool.name,
                        surface = self.protocol.surface()
                    ),
                    parameters_json: "{}".to_owned(),
                    freeform: None,
                    kind,
                })
            })
            .collect()
    }
}

#[cfg(test)]
#[path = "route_conformance_tests.rs"]
mod route_conformance_tests;

#[cfg(test)]
mod dynamic_web_tools_tests {
    use super::*;

    #[test]
    fn only_listed_models_take_the_dynamic_web_variants() {
        for model in DYNAMIC_FILTERING_WEB_MODELS {
            assert!(supports_dynamic_filtering_web_tools(model), "{model}");
        }
        for model in [
            "claude-haiku-4-5",
            "claude-haiku-5-5",
            "claude-fable-5-1",
            "claude-opus-4-5",
            "claude-opus-5-9",
            "claude-opus-5-5-v1",
            "claude-opus-5-5-2026040",
            "gpt-5",
            "",
        ] {
            assert!(!supports_dynamic_filtering_web_tools(model), "{model}");
        }
    }

    /// #7536: tool search is Claude 4.5 and later, on every Messages route.
    #[test]
    fn deferred_tool_loading_is_claude_4_5_and_later_on_messages_routes_7536() {
        for model in [
            "claude-opus-5-5",
            "claude-haiku-4-5",
            "claude-haiku-4-5-20251001",
            "claude-sonnet-4-6",
            "claude-opus-5",
            "us.anthropic.claude-opus-5-5-v1:0",
        ] {
            assert!(supports_tool_search(model), "{model}");
        }
        for model in [
            "claude-opus-4-1",
            "claude-sonnet-4-20250514",
            "claude-3-7-sonnet-20250219",
            "gpt-5",
            "",
        ] {
            assert!(!supports_tool_search(model), "{model}");
        }
        assert!(
            RouteCapabilities::anthropic_messages(true, "claude-opus-5-5", true)
                .deferred_tool_loading
        );
        assert!(
            RouteCapabilities::anthropic_messages(false, "us.anthropic.claude-sonnet-4-6", true)
                .deferred_tool_loading
        );
        assert!(!RouteCapabilities::anthropic_messages(true, "gpt-5", false).deferred_tool_loading);
        assert!(!RouteCapabilities::responses().deferred_tool_loading);
        assert!(!RouteCapabilities::unextended().deferred_tool_loading);
    }

    #[test]
    fn direct_routes_pick_the_variant_per_model_and_bedrock_offers_none() {
        let wire = |route: &RouteCapabilities| -> Vec<&'static str> {
            route
                .hosted_tools
                .iter()
                .map(|tool| tool.wire_type)
                .collect()
        };
        assert_eq!(
            wire(&RouteCapabilities::anthropic_messages(
                true,
                "claude-opus-5-5",
                true
            )),
            ["web_search_20260209", "web_fetch_20260209"]
        );
        assert_eq!(
            wire(&RouteCapabilities::anthropic_messages(
                true,
                "claude-haiku-4-5",
                false
            )),
            ["web_search_20250305", "web_fetch_20250910"]
        );
        assert_eq!(
            wire(&RouteCapabilities::anthropic_messages(
                true,
                "unknown-model",
                false
            )),
            ["web_search_20250305", "web_fetch_20250910"]
        );
        assert!(
            RouteCapabilities::anthropic_messages(false, "claude-opus-5-5", true)
                .hosted_tools
                .is_empty()
        );
    }
}
