use crate::stream::StreamEvent;
use rsi_common::types::{ConversationEvent, EventType};
use serde_json::{Map, Value};
use uuid::Uuid;

// #7978: these carry no `content`, so the monitor's generic path would store no row.
pub fn stored_row(
    stream: &StreamEvent,
    session_id: Uuid,
    sequence: &mut i32,
) -> Option<ConversationEvent> {
    if stream.event_type != "system" {
        return None;
    }
    let subtype = stream.data.get("subtype")?.as_str()?;
    let data = stream.data.get("data").cloned().unwrap_or_default();
    let text = |key: &str| data.get(key).and_then(Value::as_str).unwrap_or("?");
    let content = match subtype {
        "harness_eval_profile" => format!("Harness eval profile applied: {data}"),
        "harness_eval_profile_invalid" => {
            format!("Harness eval profile not applied: {}", text("reason"))
        }
        "mcp_server_unavailable" => format!("MCP server unavailable: {}", text("server_id")),
        _ => return None,
    };
    *sequence += 1;
    Some(ConversationEvent {
        id: 0,
        session_id,
        sequence: *sequence,
        event_type: EventType::System,
        role: None,
        content,
        tool_name: None,
        tool_input: None,
        created_at: chrono::Utc::now(),
        offload_id: None,
        tool_use_id: None,
        metadata: Some(Box::new(Value::Object(Map::from_iter([(
            subtype.to_owned(),
            data,
        )])))),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn another_system_event_is_left_to_the_generic_path_without_a_sequence_number() {
        let mut sequence = 7;
        for (event_type, data) in [
            ("system", json!({"subtype": "init"})),
            (
                "system",
                json!({"subtype": "mcp_tool_list_changed", "data": {"server_id": "docs"}}),
            ),
            ("assistant", json!({"subtype": "mcp_server_unavailable"})),
        ] {
            let stream = StreamEvent {
                event_type: event_type.into(),
                data,
            };
            assert_eq!(
                stored_row(&stream, Uuid::nil(), &mut sequence).map(|row| row.content),
                None,
                "{stream:?}"
            );
        }
        assert_eq!(sequence, 7);
    }
}
