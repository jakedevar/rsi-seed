//! Dream-cycle observation extractor.

use crate::observation_text::{
    build_extraction_prompt, extract_session_text, parse_observations_response,
};
use rsi_common::types::{ConversationEvent, Observation, ObservationLevel};
use uuid::Uuid;

pub(crate) const EXTRACTION_SYSTEM_PROMPT: &str = "You are an observation extraction engine. Extract atomic factual observations from the coding session transcript provided. Output format: JSON array of strings, one per observation.";

pub(crate) fn build_dream_extraction_prompt(
    events: &[ConversationEvent],
    query: &str,
    min_events: usize,
    max_input_chars: usize,
) -> Option<String> {
    if events.len() < min_events {
        return None;
    }

    let (session_text, _line_map) = extract_session_text(events)?;
    let truncated = if session_text.len() > max_input_chars {
        let mut end = max_input_chars;
        while !session_text.is_char_boundary(end) {
            end -= 1;
        }
        session_text[..end].to_string()
    } else {
        session_text
    };

    Some(build_extraction_prompt(&truncated, query))
}

pub(crate) fn parse_dream_extraction_response(
    session_id: Uuid,
    project_id: Option<Uuid>,
    raw_response: &str,
) -> Vec<Observation> {
    let observation_strings = parse_observations_response(raw_response);
    if observation_strings.is_empty() {
        return Vec::new();
    }

    let now = chrono::Utc::now();
    observation_strings
        .into_iter()
        .map(|content| Observation {
            id: Uuid::new_v4(),
            session_id,
            project_id,
            level: ObservationLevel::Explicit,
            content,
            source_ids: vec![],
            confidence: None,
            times_derived: 1,
            created_at: now,
            updated_at: now,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsi_common::types::{EventType, Role};

    fn message(sequence: i32, role: Role, content: &str) -> ConversationEvent {
        ConversationEvent {
            id: 0,
            session_id: Uuid::nil(),
            sequence,
            event_type: EventType::Message,
            role: Some(role),
            content: content.to_string(),
            tool_name: None,
            tool_input: None,
            created_at: chrono::Utc::now(),
            offload_id: None,
            tool_use_id: None,
            metadata: None,
        }
    }

    #[test]
    fn dream_prompt_needs_min_events_and_truncates_on_a_char_boundary() {
        let events = vec![
            message(1, Role::User, "héllo"),
            message(2, Role::Assistant, "world"),
        ];
        assert_eq!(build_dream_extraction_prompt(&events, "q", 3, 1_000), None);

        let full = build_dream_extraction_prompt(&events, "fix bug", 2, 1_000).expect("prompt");
        assert!(full.contains("Session query: fix bug"));
        assert!(full.ends_with("User: héllo\nAssistant: world"));

        // "User: h" is 7 bytes; byte 8 falls inside the two-byte 'é'.
        let cut = build_dream_extraction_prompt(&events, "q", 2, 8).expect("prompt");
        assert!(cut.ends_with("Transcript:\nUser: h"));
    }

    #[test]
    fn dream_response_becomes_explicit_observations_of_the_session() {
        let session_id = Uuid::new_v4();
        let project_id = Some(Uuid::new_v4());
        let observations = parse_dream_extraction_response(
            session_id,
            project_id,
            r#"["first fact", "second fact"]"#,
        );
        assert_eq!(observations.len(), 2);
        assert_eq!(observations[0].content, "first fact");
        assert_eq!(observations[1].content, "second fact");
        for observation in &observations {
            assert_eq!(observation.session_id, session_id);
            assert_eq!(observation.project_id, project_id);
            assert_eq!(observation.level, ObservationLevel::Explicit);
            assert_eq!(observation.times_derived, 1);
        }
        assert!(parse_dream_extraction_response(session_id, None, "   ").is_empty());
    }
}
