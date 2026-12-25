use crate::arguments;
use crate::tool_reveal::{TOOL_SEARCH, ToolReveal};
use crate::tools::HarnessTool;
use crate::types::{HarnessToolSpec, ToolResult};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;

pub const TOOL_DESCRIBE: &str = "tool_describe";
pub const TOOL_CALL: &str = "tool_call";
pub const DIRECT_CALL: &str = "tool_bridge_direct_call";
pub const NOT_BRIDGED: &str = "tool_bridge_not_bridged";
pub const NATIVE_ROUTE: &str = "tool_bridge_native_route";
pub const NOTHING_DEFERRED: &str = "tool_bridge_nothing_deferred";
pub const NAME_TAKEN: &str = "tool_bridge_name_taken";

const DESCRIBE_PARAMETERS: &str = r#"{"type":"object","properties":{"name":{"type":"string","minLength":1,"maxLength":128}},"required":["name"],"additionalProperties":false}"#;
const CALL_PARAMETERS: &str = r#"{"type":"object","properties":{"name":{"type":"string","minLength":1,"maxLength":128},"arguments":{"type":"object"}},"required":["name","arguments"],"additionalProperties":false}"#;

struct BridgeTool {
    name: &'static str,
    description: &'static str,
    parameters: &'static str,
}

#[async_trait::async_trait]
impl HarnessTool for BridgeTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        self.description
    }

    fn parameters_json(&self) -> &str {
        self.parameters
    }

    async fn execute(&self, _args: Value, _working_dir: &Path) -> ToolResult {
        refused(format!(
            "{NOT_BRIDGED}: {} runs only through the tool registry",
            self.name
        ))
    }
}

#[must_use]
pub fn tools() -> [Arc<dyn HarnessTool>; 2] {
    [
        Arc::new(BridgeTool {
            name: TOOL_DESCRIBE,
            description: "Return the description and JSON parameter schema of one tool that \
                          tool_search found and that is not in your tool list.",
            parameters: DESCRIBE_PARAMETERS,
        }),
        Arc::new(BridgeTool {
            name: TOOL_CALL,
            description: "Run one tool that tool_search found and that is not in your tool \
                          list, by its exact name with its arguments object; read its \
                          parameters with tool_describe first.",
            parameters: CALL_PARAMETERS,
        }),
    ]
}

#[derive(Debug)]
pub enum Route {
    Direct(Value),
    Bridged { target: String, arguments: Value },
    Unknown(String),
    Answered(ToolResult),
}

pub fn route(
    name: &str,
    mut args: Value,
    reveal: &ToolReveal,
    definition: impl Fn(&str) -> Option<HarnessToolSpec>,
) -> Route {
    let parameters = match name {
        TOOL_DESCRIBE => DESCRIBE_PARAMETERS,
        TOOL_CALL => CALL_PARAMETERS,
        _ => return Route::Direct(args),
    };
    if !reveal.bridges() {
        return Route::Direct(args);
    }
    let schema: Value = serde_json::from_str(parameters).unwrap_or_default();
    arguments::coerce_with_schema(&mut args, &schema);
    let problems = arguments::validate_with_schema(&args, &schema);
    if !problems.is_empty() {
        return Route::Answered(refused(arguments::invalid_arguments_message(
            name, &args, &schema, &problems,
        )));
    }
    let target = args["name"].as_str().unwrap_or_default().to_string();
    let Some(spec) = definition(&target) else {
        return Route::Unknown(target);
    };
    if !reveal.is_bridged(&target) {
        return Route::Answered(refused(format!(
            "{NOT_BRIDGED}: `{target}` is not behind the bridge; call it by its own name \
             (find it with {TOOL_SEARCH} if it is not in your tool list)"
        )));
    }
    let parameters: Value = serde_json::from_str(&spec.parameters_json).unwrap_or_default();
    if name == TOOL_DESCRIBE {
        let text = json!({
            "name": target,
            "description": spec.description,
            "parameters": parameters,
        });
        return Route::Answered(ToolResult {
            success: true,
            output: text.to_string(),
            error_msg: None,
        });
    }
    let mut call = args["arguments"].take();
    arguments::coerce_with_schema(&mut call, &parameters);
    Route::Bridged {
        target,
        arguments: call,
    }
}

#[must_use]
pub fn direct_call_refusal(name: &str) -> ToolResult {
    refused(format!(
        "{DIRECT_CALL}: `{name}` is not in your tool list; run it with {TOOL_CALL}"
    ))
}

fn refused(error: String) -> ToolResult {
    ToolResult {
        success: false,
        output: String::new(),
        error_msg: Some(error),
    }
}

#[cfg(test)]
#[path = "tool_bridge_tests.rs"]
mod tests;
