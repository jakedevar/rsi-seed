use super::*;
use crate::tool_search::LiveToolSearch;
use crate::types::HarnessToolSpecKind;
use std::sync::{Arc, RwLock};

const MCP: &str = "mcp__docs__lookup";
const CONTROL: &str = "rsi_control_list_jobs";

fn reveal(bridge: bool) -> ToolReveal {
    let mut reveal = ToolReveal::default();
    if bridge {
        reveal.enable_bridge();
    }
    reveal.defer_searchable(
        [("docs".into(), MCP.into(), "Looks up a key".into())],
        false,
    );
    reveal.defer_searchable(
        [(
            crate::control_scope::CONTROL_SERVER.into(),
            CONTROL.into(),
            "Lists jobs".into(),
        )],
        true,
    );
    reveal
}

fn spec(name: &str) -> Option<HarnessToolSpec> {
    [MCP, CONTROL, "read_file"]
        .contains(&name)
        .then(|| HarnessToolSpec {
            name: name.into(),
            description: "Looks up a key".into(),
            parameters_json: r#"{"type":"object","properties":{"limit":{"type":"integer"}}}"#
                .into(),
            freeform: None,
            kind: HarnessToolSpecKind::Function,
        })
}

fn answered(route: Route) -> ToolResult {
    match route {
        Route::Answered(result) => result,
        other => panic!("expected an answer, got {other:?}"),
    }
}

fn error(result: &ToolResult) -> &str {
    result.error_msg.as_deref().unwrap_or_default()
}

#[test]
fn describe_returns_the_definition_and_call_runs_the_coerced_target_7538() {
    let reveal = reveal(true);
    let described = answered(route(TOOL_DESCRIBE, json!({"name": MCP}), &reveal, spec));
    assert!(described.success, "{described:?}");
    let definition: Value = serde_json::from_str(&described.output).expect("json");
    assert_eq!(definition["name"], MCP);
    assert_eq!(
        definition["parameters"]["properties"]["limit"]["type"],
        "integer"
    );
    let called = route(
        TOOL_CALL,
        json!({"name": MCP, "arguments": {"limit": "3"}}),
        &reveal,
        spec,
    );
    let Route::Bridged { target, arguments } = called else {
        panic!("expected a bridged call, got {called:?}");
    };
    assert_eq!((target.as_str(), arguments), (MCP, json!({"limit": 3})));
}

#[test]
fn a_control_tool_and_a_loaded_tool_stay_typed_7538() {
    let reveal = reveal(true);
    for tool in [CONTROL, "read_file"] {
        for bridge_tool in [TOOL_DESCRIBE, TOOL_CALL] {
            let args = if bridge_tool == TOOL_CALL {
                json!({"name": tool, "arguments": {}})
            } else {
                json!({"name": tool})
            };
            let refused = answered(route(bridge_tool, args, &reveal, spec));
            assert!(!refused.success);
            assert!(error(&refused).starts_with(NOT_BRIDGED), "{refused:?}");
        }
    }
}

#[test]
fn search_reveals_a_control_tool_and_never_a_bridged_one_7538() {
    let state = Arc::new(RwLock::new(reveal(true)));
    let search = LiveToolSearch::new(Arc::clone(&state));
    assert!(
        search.description().contains(TOOL_CALL),
        "{}",
        search.description()
    );
    let found = search
        .search(&format!("{MCP},{CONTROL}"), None)
        .expect("search");
    assert_eq!(found.results.len(), 2);
    let reveal = state.read().expect("reveal");
    assert_eq!(reveal.revealed(), [CONTROL]);
    assert!(reveal.is_hidden(MCP) && reveal.refuses_call(MCP));
}

#[test]
fn the_typed_reveal_search_is_unchanged_without_the_bridge_7538() {
    let state = Arc::new(RwLock::new(reveal(false)));
    let search = LiveToolSearch::new(Arc::clone(&state));
    assert!(!search.description().contains(TOOL_CALL));
    search.search(MCP, None).expect("search");
    assert_eq!(state.read().expect("reveal").revealed(), [MCP]);
}

#[test]
fn unknown_targets_and_bad_arguments_are_told_apart_7538() {
    let reveal = reveal(true);
    let unknown = route(
        TOOL_CALL,
        json!({"name": "mcp__docs__missing", "arguments": {}}),
        &reveal,
        spec,
    );
    assert!(matches!(unknown, Route::Unknown(name) if name == "mcp__docs__missing"));
    let bad = answered(route(TOOL_CALL, json!({"name": MCP}), &reveal, spec));
    assert!(
        error(&bad).starts_with("invalid arguments for tool `tool_call`"),
        "{bad:?}"
    );
}

#[test]
fn without_the_bridge_every_call_is_direct_7538() {
    let reveal = reveal(false);
    let args = json!({"name": MCP, "arguments": {}});
    let routed = route(TOOL_CALL, args.clone(), &reveal, spec);
    assert!(matches!(routed, Route::Direct(same) if same == args));
    assert!(!reveal.is_bridged(MCP));
}
