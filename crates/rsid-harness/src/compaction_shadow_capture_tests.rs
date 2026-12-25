//! #8155: stored shadow proposals scored against the events the session later recalled.

use super::*;
use serde_json::json;

fn row(
    sequence: i32,
    event_type: EventType,
    tool: Option<&str>,
    input: Option<serde_json::Value>,
    metadata: Option<serde_json::Value>,
) -> ConversationEvent {
    ConversationEvent {
        id: i64::from(sequence),
        session_id: uuid::Uuid::nil(),
        sequence,
        event_type,
        role: None,
        created_at: chrono::Utc::now(),
        content: String::new(),
        tool_name: tool.map(str::to_owned),
        tool_input: input.map(Box::new),
        offload_id: None,
        tool_use_id: None,
        metadata: metadata.map(Box::new),
    }
}

fn boundary(sequence: i32, span_first: u64, keep: &[usize], grade: u8) -> ConversationEvent {
    let capture = ShadowCapture {
        span_first,
        exchanges: (0..4)
            .map(|index| StoredExchange {
                index,
                tokens: 100,
                event_offset: index * 2,
                event_count: 2,
            })
            .collect(),
        keep: keep.to_vec(),
        recap_grade: Some(grade),
        missing: vec!["paths".into()],
        failure: None,
    };
    row(
        sequence,
        EventType::Compressed,
        None,
        None,
        Some(json!({"reset": {"applied": true, "shadow": capture}})),
    )
}

fn recall(sequence: i32, events: &str) -> ConversationEvent {
    row(
        sequence,
        EventType::ToolUse,
        Some(RECALL_TOOL),
        Some(json!({"events": events})),
        None,
    )
}

#[test]
fn recalled_numbers_read_the_events_argument_clamped_to_the_span() {
    assert_eq!(recalled_numbers(&recall(2, "3:5"), 8), vec![3, 4, 5]);
    assert_eq!(recalled_numbers(&recall(2, "7"), 8), vec![7]);
    assert_eq!(recalled_numbers(&recall(2, "7:"), 8), vec![7, 8]);
    assert!(recalled_numbers(&recall(2, "oops"), 8).is_empty());
    let search = row(
        2,
        EventType::ToolUse,
        Some(RECALL_TOOL),
        Some(json!({"query": "port"})),
        None,
    );
    assert!(recalled_numbers(&search, 8).is_empty());
    let other = row(
        2,
        EventType::ToolUse,
        Some("grep"),
        Some(json!({"events": "1:2"})),
        None,
    );
    assert!(recalled_numbers(&other, 8).is_empty());
}

#[test]
fn a_boundary_is_scored_on_the_recalls_after_it() {
    let rows = vec![
        recall(1, "1:2"),
        boundary(2, 1, &[0], 4),
        recall(3, "5:6"),
        recall(4, "7"),
    ];
    let (boundaries, scores) = boundary_scores(&rows);
    assert_eq!(boundaries, 1);
    assert_eq!(scores.len(), 1);
    let score = &scores[0];
    assert_eq!(score.needed, 2);
    assert_eq!(score.later_recalls, 3);
    assert_eq!(score.recap_grade, Some(4));
    assert!((score.shadow_coverage - 0.0).abs() < f64::EPSILON);
    assert!((score.newest_coverage - 0.5).abs() < f64::EPSILON);
}

#[test]
fn a_boundary_without_later_recalls_or_with_a_failed_review_is_not_scored() {
    let mut failed = boundary(5, 1, &[0], 3);
    if let Some(metadata) = failed.metadata.as_mut() {
        metadata["reset"]["shadow"]["failure"] = json!("no_json");
    }
    let rows = vec![
        boundary(1, 1, &[0], 3),
        failed,
        recall(2, "9:12"),
        row(6, EventType::Message, None, None, None),
    ];
    let (boundaries, scores) = boundary_scores(&rows);
    assert_eq!(boundaries, 1);
    assert!(scores.is_empty());
}

#[test]
fn the_report_over_stored_rows_is_insufficient_data_below_the_floor() {
    let rows = vec![boundary(1, 1, &[1], 5), recall(2, "3")];
    let text = render_report(&[rows]);
    assert!(text.contains("insufficient data"), "{text}");
}
