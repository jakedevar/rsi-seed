//! Session transcript text and the observation-extraction prompt and parser
//! (#6891): pure helpers shared by `rsid`'s memory index and observation
//! extractor and by the dreamer. `rsid` re-exports each at its old path
//! (`memory::session_text`, `observation::extractor`).

use rsi_common::types::{ConversationEvent, EventType, Role};

/// Normalize session event text: collapse whitespace and newlines to single spaces, trim.
fn normalize_session_text(value: &str) -> String {
    let mut result = String::with_capacity(value.len());
    let mut prev_was_space = true; // start true to trim leading
    for ch in value.chars() {
        if ch.is_whitespace() {
            if !prev_was_space {
                result.push(' ');
                prev_was_space = true;
            }
            continue;
        }
        result.push(ch);
        prev_was_space = false;
    }
    // trim trailing space
    if result.ends_with(' ') {
        result.pop();
    }
    result
}

/// Extract indexable plaintext from a session's conversation events.
///
/// Filters events to `Message` type with `User` or `Assistant` role,
/// concatenates their content as labeled lines (`"User: ..."` / `"Assistant: ..."`),
/// and produces a line map that maps each output line (0-indexed) back to the
/// source event's sequence number.
///
/// Returns `None` if no qualifying events are found.
pub fn extract_session_text(events: &[ConversationEvent]) -> Option<(String, Vec<u32>)> {
    let mut collected: Vec<String> = Vec::new();
    let mut line_map: Vec<u32> = Vec::new();

    for event in events {
        if event.event_type != EventType::Message {
            continue;
        }

        let label = match event.role {
            Some(Role::User) => "User",
            Some(Role::Assistant) => "Assistant",
            _ => continue,
        };

        let normalized = normalize_session_text(&event.content);
        if normalized.is_empty() {
            continue;
        }

        collected.push(format!("{label}: {normalized}"));
        line_map.push(event.sequence as u32);
    }

    if collected.is_empty() {
        return None;
    }

    Some((collected.join("\n"), line_map))
}

/// Build the extraction prompt from session text and query.
pub fn build_extraction_prompt(session_text: &str, query: &str) -> String {
    let truncated_query = if query.len() > 400 {
        let mut end = 400;
        while !query.is_char_boundary(end) {
            end -= 1;
        }
        &query[..end]
    } else {
        query
    };

    format!(
        "You are an observation extraction engine. Given a coding session transcript, extract atomic factual observations.\n\n\
         Rules:\n\
         - Each observation is a single, self-contained factual statement\n\
         - Extract 3-15 observations per session (more for longer sessions)\n\
         - Focus on: what was worked on, decisions made, coding patterns, tools used, errors encountered, project state changes\n\
         - Do NOT extract opinions, speculation, or emotional content\n\
         - Each observation should be useful for remembering what happened in this session\n\n\
         Output format: JSON array of strings, one per observation.\n\
         Example: [\"User refactored the overlay system in rsi TUI\", \"Session used ratatui Constraint for layout\", \"User prefers vim-style keybindings\"]\n\n\
         Session query: {truncated_query}\n\n\
         Transcript:\n\
         {session_text}"
    )
}

/// Parse LLM response into observation strings.
/// Tries JSON array first, falls back to newline-separated plain text.
pub fn parse_observations_response(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return vec![];
    }

    // Try JSON array parse first
    if let Ok(observations) = serde_json::from_str::<Vec<String>>(trimmed) {
        return observations
            .into_iter()
            .filter(|s| !s.trim().is_empty())
            .collect();
    }

    // Try to find JSON array embedded in response (LLMs sometimes add preamble)
    if let Some(start) = trimmed.find('[')
        && let Some(end) = trimmed.rfind(']')
        && end > start
    {
        let slice = &trimmed[start..=end];
        if let Ok(observations) = serde_json::from_str::<Vec<String>>(slice) {
            return observations
                .into_iter()
                .filter(|s| !s.trim().is_empty())
                .collect();
        }
    }

    // Fallback: newline-separated plain text, stripping bullets/numbers
    trimmed
        .lines()
        .map(|line| {
            let stripped = line.trim();
            // Strip leading bullets: "- ", "* ", "1. ", "2) ", etc.
            let stripped = stripped
                .strip_prefix("- ")
                .or_else(|| stripped.strip_prefix("* "))
                .unwrap_or(stripped);
            // Strip leading numbered lists: "1. ", "2. ", "1) ", etc.
            let stripped = if stripped.len() > 2 {
                let first_char = stripped.chars().next().unwrap_or(' ');
                if first_char.is_ascii_digit() {
                    stripped
                        .trim_start_matches(|c: char| c.is_ascii_digit())
                        .trim_start_matches(['.', ')'])
                        .trim_start()
                } else {
                    stripped
                }
            } else {
                stripped
            };
            stripped.to_string()
        })
        .filter(|s| !s.is_empty())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use uuid::Uuid;

    fn make_event(
        sequence: i32,
        event_type: EventType,
        role: Option<Role>,
        content: &str,
    ) -> ConversationEvent {
        ConversationEvent {
            id: 0,
            session_id: Uuid::nil(),
            sequence,
            event_type,
            role,
            content: content.to_string(),
            tool_name: None,
            tool_input: None,
            created_at: Utc::now(),
            offload_id: None,
            tool_use_id: None,
            metadata: None,
        }
    }

    // --- normalize_session_text tests ---

    #[test]
    fn test_normalize_session_text_basic() {
        assert_eq!(normalize_session_text("hello  world"), "hello world");
    }

    #[test]
    fn test_normalize_session_text_newlines() {
        assert_eq!(normalize_session_text("line1\n\nline2"), "line1 line2");
    }

    #[test]
    fn test_normalize_session_text_tabs() {
        assert_eq!(normalize_session_text("a\t\tb"), "a b");
    }

    #[test]
    fn test_normalize_session_text_empty() {
        assert_eq!(normalize_session_text(""), "");
    }

    #[test]
    fn test_normalize_session_text_only_whitespace() {
        assert_eq!(normalize_session_text("  \n\n  "), "");
    }

    // --- extract_session_text tests ---

    #[test]
    fn test_extract_empty_events() {
        assert!(extract_session_text(&[]).is_none());
    }

    #[test]
    fn test_extract_no_messages() {
        let events = vec![
            make_event(1, EventType::ToolUse, None, "tool call"),
            make_event(2, EventType::System, None, "system msg"),
        ];
        assert!(extract_session_text(&events).is_none());
    }

    #[test]
    fn test_extract_single_user_message() {
        let events = vec![make_event(1, EventType::Message, Some(Role::User), "hello")];
        let (text, map) = extract_session_text(&events).unwrap();
        assert_eq!(text, "User: hello");
        assert_eq!(map, vec![1]);
    }

    #[test]
    fn test_extract_single_assistant_message() {
        let events = vec![make_event(
            3,
            EventType::Message,
            Some(Role::Assistant),
            "hi",
        )];
        let (text, map) = extract_session_text(&events).unwrap();
        assert_eq!(text, "Assistant: hi");
        assert_eq!(map, vec![3]);
    }

    #[test]
    fn test_extract_mixed_events() {
        let events = vec![
            make_event(1, EventType::Message, Some(Role::User), "question"),
            make_event(2, EventType::Thinking, None, "thinking..."),
            make_event(3, EventType::ToolUse, None, "tool"),
            make_event(4, EventType::ToolResult, None, "result"),
            make_event(5, EventType::Message, Some(Role::Assistant), "answer"),
            make_event(6, EventType::System, None, "system"),
        ];
        let (text, map) = extract_session_text(&events).unwrap();
        assert_eq!(text, "User: question\nAssistant: answer");
        assert_eq!(map, vec![1, 5]);
    }

    #[test]
    fn test_extract_whitespace_normalization() {
        let events = vec![make_event(
            1,
            EventType::Message,
            Some(Role::User),
            "hello  \n\n  world",
        )];
        let (text, _) = extract_session_text(&events).unwrap();
        assert_eq!(text, "User: hello world");
    }

    #[test]
    fn test_extract_empty_content_skipped() {
        let events = vec![
            make_event(1, EventType::Message, Some(Role::User), ""),
            make_event(2, EventType::Message, Some(Role::Assistant), "reply"),
        ];
        let (text, map) = extract_session_text(&events).unwrap();
        assert_eq!(text, "Assistant: reply");
        assert_eq!(map, vec![2]);
    }

    #[test]
    fn test_extract_whitespace_only_content() {
        let events = vec![make_event(
            1,
            EventType::Message,
            Some(Role::User),
            "   \n\n  ",
        )];
        assert!(extract_session_text(&events).is_none());
    }

    #[test]
    fn test_extract_line_map_correctness() {
        let events = vec![
            make_event(1, EventType::Message, Some(Role::User), "a"),
            make_event(5, EventType::Message, Some(Role::Assistant), "b"),
            make_event(10, EventType::Message, Some(Role::User), "c"),
        ];
        let (_, map) = extract_session_text(&events).unwrap();
        assert_eq!(map, vec![1, 5, 10]);
    }

    #[test]
    fn test_extract_preserves_order() {
        let events = vec![
            make_event(1, EventType::Message, Some(Role::User), "first"),
            make_event(2, EventType::Message, Some(Role::Assistant), "second"),
            make_event(3, EventType::Message, Some(Role::User), "third"),
        ];
        let (text, _) = extract_session_text(&events).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "User: first");
        assert_eq!(lines[1], "Assistant: second");
        assert_eq!(lines[2], "User: third");
    }

    #[test]
    fn test_extract_unicode_content() {
        let events = vec![make_event(
            1,
            EventType::Message,
            Some(Role::User),
            "こんにちは 🌍",
        )];
        let (text, _) = extract_session_text(&events).unwrap();
        assert_eq!(text, "User: こんにちは 🌍");
    }

    // --- Prompt construction tests ---

    #[test]
    fn test_build_extraction_prompt_contains_key_elements() {
        let prompt = build_extraction_prompt("User: hello\nAssistant: hi", "fix bug");
        assert!(prompt.contains("observation extraction engine"));
        assert!(prompt.contains("fix bug"));
        assert!(prompt.contains("User: hello"));
        assert!(prompt.contains("JSON array"));
    }

    #[test]
    fn test_build_extraction_prompt_truncates_long_query() {
        let long_query = "a".repeat(500);
        let prompt = build_extraction_prompt("text", &long_query);
        // Query should be truncated to 400 chars
        assert!(!prompt.contains(&long_query));
        assert!(prompt.contains(&"a".repeat(400)));
    }

    // --- Parsing tests ---

    #[test]
    fn test_parse_valid_json_array() {
        let raw = r#"["Observation one", "Observation two", "Observation three"]"#;
        let obs = parse_observations_response(raw);
        assert_eq!(obs.len(), 3);
        assert_eq!(obs[0], "Observation one");
        assert_eq!(obs[1], "Observation two");
        assert_eq!(obs[2], "Observation three");
    }

    #[test]
    fn test_parse_json_array_with_empty_strings() {
        let raw = r#"["Good observation", "", "Another one", "  "]"#;
        let obs = parse_observations_response(raw);
        assert_eq!(obs.len(), 2);
        assert_eq!(obs[0], "Good observation");
        assert_eq!(obs[1], "Another one");
    }

    #[test]
    fn test_parse_embedded_json_array() {
        let raw = r#"Here are the observations:
["First fact", "Second fact"]
Hope that helps!"#;
        let obs = parse_observations_response(raw);
        assert_eq!(obs.len(), 2);
        assert_eq!(obs[0], "First fact");
    }

    #[test]
    fn test_parse_newline_separated_fallback() {
        let raw = "Observation one\nObservation two\nObservation three";
        let obs = parse_observations_response(raw);
        assert_eq!(obs.len(), 3);
        assert_eq!(obs[0], "Observation one");
    }

    #[test]
    fn test_parse_bullet_list_fallback() {
        let raw = "- First observation\n- Second observation\n- Third observation";
        let obs = parse_observations_response(raw);
        assert_eq!(obs.len(), 3);
        assert_eq!(obs[0], "First observation");
        assert_eq!(obs[1], "Second observation");
    }

    #[test]
    fn test_parse_numbered_list_fallback() {
        let raw = "1. First observation\n2. Second observation\n3. Third observation";
        let obs = parse_observations_response(raw);
        assert_eq!(obs.len(), 3);
        assert_eq!(obs[0], "First observation");
        assert_eq!(obs[1], "Second observation");
    }

    #[test]
    fn test_parse_asterisk_list_fallback() {
        let raw = "* First\n* Second";
        let obs = parse_observations_response(raw);
        assert_eq!(obs.len(), 2);
        assert_eq!(obs[0], "First");
    }

    #[test]
    fn test_parse_empty_response() {
        assert!(parse_observations_response("").is_empty());
        assert!(parse_observations_response("   ").is_empty());
    }

    #[test]
    fn test_parse_malformed_json() {
        // Invalid JSON should fall through to line-based parsing
        let raw = r#"["incomplete array"#;
        let obs = parse_observations_response(raw);
        // Falls back to line parsing; the raw text itself becomes observations
        assert!(!obs.is_empty());
    }
}
