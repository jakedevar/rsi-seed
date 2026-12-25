//! Debug trace of the reasoning effort an outgoing Harness request carries
//! (#1358). The summary is read back from the built request body, so it names
//! what is on the wire, not what was requested. It holds the route and the
//! effort value only: never the prompt, messages, tools, headers or a key.

use serde_json::Value;

/// The Harness wire an outgoing request is built for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EffortRoute {
    /// Anthropic Messages, adaptive thinking with `output_config.effort`.
    AnthropicAdaptive,
    /// Anthropic Messages, `thinking.budget_tokens` for the three legacy levels.
    AnthropicBudget,
    /// OpenAI-style Chat Completions with a top-level `reasoning_effort`.
    OpenAiChat,
    /// OpenAI Responses with `reasoning.effort`.
    OpenAiResponses,
    /// OpenRouter chat with `reasoning.effort`.
    OpenRouter,
}

impl EffortRoute {
    pub const fn label(self) -> &'static str {
        match self {
            Self::AnthropicAdaptive => "anthropic_adaptive",
            Self::AnthropicBudget => "anthropic_budget",
            Self::OpenAiChat => "openai_chat",
            Self::OpenAiResponses => "openai_responses",
            Self::OpenRouter => "openrouter",
        }
    }
}

/// The effort of one outgoing request: the route and the value on the wire.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EffortOnWire {
    pub route: &'static str,
    /// The wire value, `budget_tokens=N` for the Anthropic budget route, or
    /// `none sent`.
    pub effort: String,
}

/// What `body` (the request body just built for `route`) carries as effort.
pub fn effort_on_wire(route: EffortRoute, body: &Value) -> EffortOnWire {
    let text = |value: &Value| value.as_str().map(str::to_string);
    let effort = match route {
        EffortRoute::AnthropicAdaptive => text(&body["output_config"]["effort"]),
        EffortRoute::AnthropicBudget => body["thinking"]["budget_tokens"]
            .as_u64()
            .map(|budget| format!("budget_tokens={budget}")),
        EffortRoute::OpenAiChat => text(&body["reasoning_effort"]),
        EffortRoute::OpenAiResponses | EffortRoute::OpenRouter => {
            text(&body["reasoning"]["effort"])
        }
    };
    EffortOnWire {
        route: route.label(),
        effort: effort.unwrap_or_else(|| "none sent".to_string()),
    }
}

/// Debug-log the effort `body` carries for `route`.
pub fn trace_effort_on_wire(route: EffortRoute, body: &Value) {
    let wire = effort_on_wire(route, body);
    tracing::debug!(
        target: "rsid_harness::effort_trace",
        route = wire.route,
        effort = %wire.effort,
        "outgoing harness request effort"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn wire(route: &'static str, effort: &str) -> EffortOnWire {
        EffortOnWire {
            route,
            effort: effort.to_string(),
        }
    }

    #[test]
    fn summary_carries_route_and_wire_effort_only_1358() {
        let adaptive = json!({
            "thinking": {"type": "adaptive"},
            "output_config": {"effort": "high"},
            "messages": [{"role": "user", "content": "private prompt text"}],
        });
        assert_eq!(
            effort_on_wire(EffortRoute::AnthropicAdaptive, &adaptive),
            wire("anthropic_adaptive", "high")
        );
        let budget = json!({"thinking": {"type": "enabled", "budget_tokens": 4096}});
        assert_eq!(
            effort_on_wire(EffortRoute::AnthropicBudget, &budget),
            wire("anthropic_budget", "budget_tokens=4096")
        );
        assert_eq!(
            effort_on_wire(
                EffortRoute::OpenAiChat,
                &json!({"reasoning_effort": "medium"})
            ),
            wire("openai_chat", "medium")
        );
        let nested = json!({"reasoning": {"effort": "low"}});
        assert_eq!(
            effort_on_wire(EffortRoute::OpenAiResponses, &nested),
            wire("openai_responses", "low")
        );
        assert_eq!(
            effort_on_wire(EffortRoute::OpenRouter, &nested),
            wire("openrouter", "low")
        );
        for route in [
            EffortRoute::AnthropicAdaptive,
            EffortRoute::AnthropicBudget,
            EffortRoute::OpenAiChat,
            EffortRoute::OpenAiResponses,
            EffortRoute::OpenRouter,
        ] {
            assert_eq!(effort_on_wire(route, &json!({})).effort, "none sent");
        }
    }
}
