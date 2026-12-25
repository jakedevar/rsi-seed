//! #4556: the effort of every Harness route, as one table. For each route and
//! each requested effort the table holds three facts: the effort RSI admits
//! under a ceiling (`effort_within_ceiling_with`, the manager authority
//! check), the effort the real request builder puts on the wire, and whether
//! the route sends one at all. Invariant: an effort admitted under a
//! bounding ceiling is exactly the effort on the wire; a route that sends no
//! effort admits none and says so (`Unpinnable`) rather than dropping a
//! requested one unnoticed.

use rsi_common::model_control::{EffortPinSupport, effort_pin_support, effort_within_ceiling_with};
use rsi_common::types::SessionProvider;
use rsid_harness::providers::{anthropic, openai_api, openai_responses};
use rsid_harness::types::ChatRequest;
use rsid_store::store_support::compatible_table::harness_chat_effort_wire;
use rsid_store::store_support::provider_defaults::uses_adaptive_thinking;
use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Route {
    AnthropicAdaptive,
    AnthropicBudget,
    ResponsesBedrock,
    OpenRouter,
    Chat,
}

fn request(model: &str, effort: Option<&str>) -> ChatRequest {
    ChatRequest {
        messages: Vec::new(),
        model: model.to_string(),
        temperature: None,
        max_tokens: None,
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

/// The effort the real request builder of `route` puts on the wire.
fn wire_effort(route: Route, model: &str, effort: Option<&str>) -> Option<String> {
    let text = |value: &Value| value.as_str().map(str::to_string);
    let request = request(model, effort);
    match route {
        Route::AnthropicAdaptive | Route::AnthropicBudget => {
            let adaptive = uses_adaptive_thinking(model);
            assert_eq!(adaptive, route == Route::AnthropicAdaptive, "{model}");
            let body = anthropic::build_request_body(&request, false, adaptive);
            text(&body["output_config"]["effort"]).or_else(|| {
                match body["thinking"]["budget_tokens"].as_u64() {
                    Some(1024) => Some("low".into()),
                    Some(4096) => Some("medium".into()),
                    Some(8192) => Some("high".into()),
                    _ => None,
                }
            })
        }
        Route::ResponsesBedrock => {
            text(&openai_responses::request_body(&request)["reasoning"]["effort"])
        }
        Route::OpenRouter | Route::Chat => {
            let chat = harness_chat_effort_wire(model);
            let route_wire = |level: &str| chat.wire_value(level);
            let no_wire = |_: &str| None;
            let wire_fn: &dyn Fn(&str) -> Option<&'static str> = if route == Route::OpenRouter {
                &no_wire
            } else {
                &route_wire
            };
            let body = openai_api::build_request_body(
                &request,
                &openai_api::ChatCompletionsWire {
                    merge_system_into_user: false,
                    native_tools: true,
                    max_tokens_field: "max_tokens",
                    tool_choice_none: false,
                    disable_streaming: false,
                    openrouter_reasoning: route == Route::OpenRouter,
                    replay_reasoning: false,
                    reasoning_effort_wire: wire_fn,
                },
            );
            text(&body["reasoning"]["effort"]).or_else(|| text(&body["reasoning_effort"]))
        }
    }
}

/// `carried`: the levels the route hands over unchanged (empty: it sends no
/// effort). `coarsened`: a level the wire sends changed, so it is never
/// admitted under a ceiling.
struct Row {
    provider: SessionProvider,
    model: &'static str,
    route: Route,
    carried: &'static [&'static str],
    coarsened: &'static [(&'static str, &'static str)],
}

const LMH: &[&str] = &["low", "medium", "high"];
const TOP_TO_HIGH: &[(&str, &str)] = &[("xhigh", "high"), ("max", "high")];

#[test]
fn every_harness_route_admits_only_the_effort_it_puts_on_the_wire_4556() {
    crate::harness_api::provider::install_harness_route_effort_source();
    let rows = [
        Row {
            provider: SessionProvider::Harness,
            model: "claude-opus-5-5",
            route: Route::AnthropicAdaptive,
            carried: LMH,
            coarsened: &[],
        },
        Row {
            provider: SessionProvider::Harness,
            model: "claude-3-7-sonnet-20250219",
            route: Route::AnthropicBudget,
            carried: LMH,
            // #1386: the budget route gives `xhigh` and `max` high's budget.
            coarsened: TOP_TO_HIGH,
        },
        Row {
            provider: SessionProvider::Harness,
            model: "gpt-5.6-sol",
            route: Route::Chat,
            carried: &["low", "medium", "high", "xhigh", "max"],
            coarsened: &[],
        },
        Row {
            provider: SessionProvider::Harness,
            model: "gpt-5.5",
            route: Route::Chat,
            carried: &["low", "medium", "high", "xhigh"],
            coarsened: &[("max", "high")],
        },
        Row {
            provider: SessionProvider::Harness,
            model: "o3-mini",
            route: Route::Chat,
            carried: LMH,
            coarsened: TOP_TO_HIGH,
        },
        // Inception Mercury's own wire.
        Row {
            provider: SessionProvider::Harness,
            model: "mercury-2",
            route: Route::Chat,
            carried: LMH,
            coarsened: TOP_TO_HIGH,
        },
        // Routes that send no effort: stated, not refused as a surprise and
        // not dropped silently.
        Row {
            provider: SessionProvider::Harness,
            model: "gpt-4o",
            route: Route::Chat,
            carried: &[],
            coarsened: &[],
        },
        Row {
            provider: SessionProvider::Harness,
            model: "gpt-oss-120b",
            route: Route::Chat,
            carried: &[],
            coarsened: &[],
        },
        Row {
            provider: SessionProvider::Harness,
            model: "deepseek-reasoner",
            route: Route::Chat,
            carried: &[],
            coarsened: &[],
        },
        // The Bedrock OpenAI Responses route sends `reasoning.effort`.
        Row {
            provider: SessionProvider::Harness,
            model: "global.openai.gpt-5.6-sol",
            route: Route::ResponsesBedrock,
            carried: LMH,
            coarsened: &[],
        },
        Row {
            provider: SessionProvider::Bedrock,
            model: "global.openai.gpt-5.6-sol",
            route: Route::ResponsesBedrock,
            carried: LMH,
            coarsened: &[],
        },
        // OpenRouter's Harness route: `xhigh` and `max` are the route's top
        // level, never dropped.
        Row {
            provider: SessionProvider::OpenRouter,
            model: "openai/gpt-5.2",
            route: Route::OpenRouter,
            carried: LMH,
            coarsened: TOP_TO_HIGH,
        },
    ];
    let requested = [
        None,
        Some("minimal"),
        Some("low"),
        Some("medium"),
        Some("high"),
        Some("xhigh"),
        Some("max"),
        Some("ultra"),
    ];
    let mut admitted_cells = 0;
    for row in &rows {
        let support = effort_pin_support(row.provider, row.model, None);
        match (&support, row.carried.is_empty()) {
            (EffortPinSupport::Unpinnable, true) => {}
            (EffortPinSupport::Levels(levels), false) => {
                assert_eq!(levels, row.carried, "{} {}", row.model, "pin levels");
            }
            // The Claude and OpenRouter routes also narrow by the model's
            // compiled ladder; every level they list must still be carried.
            other => panic!("{:?} {}: {other:?}", row.provider, row.model),
        }
        for ceiling in ["low", "high", "max"] {
            for effort in requested {
                let cell = format!(
                    "{:?} {} {effort:?} under {ceiling}",
                    row.provider, row.model
                );
                let wire = wire_effort(row.route, row.model, effort);
                let admitted = effort_within_ceiling_with(
                    row.provider,
                    row.model,
                    effort,
                    Some(ceiling),
                    || None,
                );
                if admitted {
                    admitted_cells += 1;
                    assert_eq!(
                        wire.as_deref(),
                        effort,
                        "{cell}: admitted, but the wire carries {wire:?}"
                    );
                }
                let expected = effort.is_some_and(|effort| {
                    row.carried.contains(&effort)
                        && rsi_common::model_control::effort_ceiling_rank(effort)
                            <= rsi_common::model_control::effort_ceiling_rank(ceiling)
                });
                assert_eq!(admitted, expected, "{cell}");
                if let Some(effort) = effort
                    && let Some((_, sent)) =
                        row.coarsened.iter().find(|(level, _)| *level == effort)
                {
                    assert_eq!(wire.as_deref(), Some(*sent), "{cell}: coarsened wire");
                    assert!(!admitted, "{cell}: a coarsened effort is never admitted");
                }
                if row.carried.is_empty() {
                    assert!(!admitted, "{cell}: a route with no effort admits none");
                    assert_eq!(wire, None, "{cell}: a route with no effort sends none");
                }
            }
        }
    }
    // The table is not vacuous: every effort-carrying row admitted something.
    assert!(admitted_cells >= 3 * 9, "{admitted_cells}");
}
