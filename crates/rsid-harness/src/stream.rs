//! The raw event the harness tools report progress through.

use serde::Deserialize;
use serde_json::Value;

/// Raw event from a provider's stream-json output.
/// Parsed from NDJSON lines.
#[derive(Debug, Clone, Deserialize)]
pub struct StreamEvent {
    #[serde(rename = "type")]
    pub event_type: String,
    #[serde(flatten)]
    pub data: Value,
}

impl StreamEvent {
    pub fn redact_canvas_input(&mut self) {
        if self.event_type == "tool_use" {
            redact_tool_use(&mut self.data);
        }
        if let Some(content) = self
            .data
            .pointer_mut("/message/content")
            .and_then(Value::as_array_mut)
        {
            for block in content {
                if block["type"] == "tool_use" {
                    redact_tool_use(block);
                }
            }
        }
    }
}

fn redact_tool_use(tool: &mut Value) {
    if tool["name"]
        .as_str()
        .is_some_and(rsi_common::canvas::is_publish_tool)
        && let Some(tool) = tool.as_object_mut()
    {
        tool.remove("input");
        tool.remove("arguments");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsi_common::canvas::PUBLISH_TOOL;
    use serde_json::json;

    #[test]
    fn canvas_stream_redaction_preserves_tool_identity_and_other_inputs() {
        let mut standalone = StreamEvent {
            event_type: "tool_use".into(),
            data: json!({"name": PUBLISH_TOOL, "id": "call", "arguments": {"content": "data"}}),
        };
        standalone.redact_canvas_input();
        assert_eq!(standalone.data, json!({"name": PUBLISH_TOOL, "id": "call"}));

        let other_tool = json!({"type": "tool_use", "name": "other", "input": {"value": 1}});
        let mut message = StreamEvent {
            event_type: "assistant".into(),
            data: json!({"message": {"content": [
                {"type": "tool_use", "name": PUBLISH_TOOL, "input": {"content": "data"}},
                other_tool.clone(),
            ]}}),
        };
        message.redact_canvas_input();
        assert_eq!(
            message.data["message"]["content"],
            json!([{"type": "tool_use", "name": PUBLISH_TOOL}, other_tool])
        );
    }
}
