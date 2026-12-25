use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::types::{ConversationEvent, EventType, Role};

const OPEN: &str = "<docregblock>";
const CLOSE: &str = "</docregblock>";
const RESUME_HANDOFF: &str = "resume_handoff";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AutoResumeLaunch {
    pub source_session_id: Uuid,
    pub command_ordinal: u32,
}

pub fn assistant_docregblock_commands(events: &[ConversationEvent]) -> Vec<String> {
    let mut commands = Vec::new();
    for event in events.iter().filter(|event| is_assistant_message(event)) {
        let content = event.content.as_str();
        let mut cursor = 0;
        while let Some(found) = content[cursor..].find(OPEN) {
            let open = cursor + found;
            let body_start = open + OPEN.len();
            if !starts_line(content, open) {
                cursor = body_start;
                continue;
            }
            let Some(close) = content[body_start..].find(CLOSE) else {
                break;
            };
            let command = content[body_start..body_start + close].trim();
            if !command.is_empty() {
                commands.push(command.to_string());
            }
            cursor = body_start + close + CLOSE.len();
        }
    }
    commands
}

// #7738: tool output, user text and quoted fixtures must never become launchable commands.
fn is_assistant_message(event: &ConversationEvent) -> bool {
    event.event_type == EventType::Message && event.role == Some(Role::Assistant)
}

fn starts_line(content: &str, offset: usize) -> bool {
    offset == 0 || content[..offset].ends_with('\n')
}

pub fn resume_handoff_query(command: &str) -> Option<String> {
    let command = command.trim();
    let head = command.split_whitespace().next()?;
    if head.strip_prefix('/').unwrap_or(head) != RESUME_HANDOFF {
        return None;
    }
    let path = command
        .strip_prefix("/resume_handoff")
        .unwrap_or(command)
        .trim()
        .trim_start_matches('@');
    Some(format!("resume handoff @{path}"))
}

pub fn resume_handoff_queries(events: &[ConversationEvent]) -> Vec<String> {
    assistant_docregblock_commands(events)
        .iter()
        .filter_map(|command| resume_handoff_query(command))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(event_type: EventType, role: Option<Role>, content: String) -> ConversationEvent {
        ConversationEvent {
            id: 0,
            session_id: Uuid::nil(),
            sequence: 0,
            event_type,
            role,
            created_at: chrono::Utc::now(),
            content,
            tool_name: None,
            tool_input: None,
            offload_id: None,
            tool_use_id: None,
            metadata: None,
        }
    }

    fn wrapped(command: &str) -> String {
        format!("{OPEN}{command}{CLOSE}")
    }

    #[test]
    fn resume_handoff_queries_keep_line_anchored_assistant_order() {
        let events = vec![
            event(
                EventType::Message,
                Some(Role::Assistant),
                format!(
                    "{}\nquoted {}\n{}",
                    wrapped("/resume_handoff @a.md"),
                    wrapped("/resume_handoff @quoted.md"),
                    wrapped("/implement @plan.md"),
                ),
            ),
            event(
                EventType::ToolResult,
                None,
                wrapped("/resume_handoff @tool.md"),
            ),
            event(
                EventType::Message,
                Some(Role::User),
                wrapped("/resume_handoff @user.md"),
            ),
            event(
                EventType::Message,
                Some(Role::Assistant),
                wrapped("/resume_handoff @b.md"),
            ),
        ];
        assert_eq!(
            assistant_docregblock_commands(&events),
            vec![
                "/resume_handoff @a.md".to_string(),
                "/implement @plan.md".to_string(),
                "/resume_handoff @b.md".to_string(),
            ]
        );
        assert_eq!(
            resume_handoff_queries(&events),
            vec![
                "resume handoff @a.md".to_string(),
                "resume handoff @b.md".to_string(),
            ]
        );
    }

    #[test]
    fn auto_resume_launch_round_trips_and_refuses_unknown_fields() {
        let claim = AutoResumeLaunch {
            source_session_id: Uuid::from_u128(7),
            command_ordinal: 1,
        };
        let value = serde_json::to_value(claim).unwrap();
        assert_eq!(
            serde_json::from_value::<AutoResumeLaunch>(value).unwrap(),
            claim
        );
        let extra = serde_json::json!({
            "source_session_id": Uuid::from_u128(7),
            "command_ordinal": 1,
            "query": "anything",
        });
        assert!(serde_json::from_value::<AutoResumeLaunch>(extra).is_err());
    }
}
