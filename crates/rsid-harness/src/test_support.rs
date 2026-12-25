//! Test fixtures shared by the moved tool tests.

use tempfile::TempDir;

/// A fresh temporary directory under `$CARGO_TARGET_DIR` (or the workspace
/// `target/`), canonicalized, never under `$TMPDIR`. `label` becomes the
/// directory-name prefix. Mirrors the daemon's fixture of the same name.
pub(crate) fn disk_backed_tempdir(label: &str) -> TempDir {
    let base = rsi_common::identity::env_var_os("CARGO_TARGET_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::Path::new(rsi_common::manifest_dir!()).join("../../target"))
        .join("rsid-test-fixtures");
    std::fs::create_dir_all(&base).expect("create disk-backed test fixture root");
    let base = std::fs::canonicalize(&base).expect("canonicalize disk-backed test fixture root");
    tempfile::Builder::new()
        .prefix(label)
        .tempdir_in(base)
        .expect("create disk-backed test fixture")
}

/// A one-pixel PNG tool-result image, as the daemon's provider tests build it.
pub(crate) fn test_png_image_block(detail: Option<&str>) -> crate::types::ToolContentBlock {
    let mut bytes = Vec::new();
    image::RgbImage::from_pixel(1, 1, image::Rgb([12, 34, 56]))
        .write_to(
            &mut std::io::Cursor::new(&mut bytes),
            image::ImageFormat::Png,
        )
        .expect("encode test PNG");
    crate::types::ToolContentBlock::Image {
        media_type: "image/png".into(),
        data: {
            use base64::Engine as _;
            base64::engine::general_purpose::STANDARD.encode(bytes)
        },
        detail: detail.map(str::to_string),
        reference: Some("small.png".into()),
        width: Some(1),
        height: Some(1),
    }
}

/// Distinct sentinels of a compacted history (#7279): the launch instructions,
/// the task, the compaction summary and the newest instruction.
pub(crate) const BASE_SENTINEL: &str = "BASE-SENTINEL launch instructions";
pub(crate) const TASK_SENTINEL: &str = "TASK-SENTINEL the task";
pub(crate) const SUMMARY_SENTINEL: &str = "SUMMARY-SENTINEL what happened";
pub(crate) const LATEST_SENTINEL: &str = "LATEST-SENTINEL newest instruction";

/// One stored conversation row for a history-rebuild fixture.
fn stored_event(
    sequence: i32,
    event_type: rsi_common::types::EventType,
    role: Option<rsi_common::types::Role>,
    content: &str,
    metadata: Option<serde_json::Value>,
) -> rsi_common::types::ConversationEvent {
    rsi_common::types::ConversationEvent {
        id: i64::from(sequence),
        session_id: uuid::Uuid::nil(),
        sequence,
        event_type,
        role,
        created_at: chrono::Utc::now(),
        content: content.to_owned(),
        tool_name: None,
        tool_input: None,
        offload_id: None,
        tool_use_id: None,
        metadata: metadata.map(Box::new),
    }
}

/// The same compacted history built two ways (#7279): `fresh` by the live
/// compaction of an in-memory history, `resumed` by rebuilding the stored rows
/// of that session and putting the launch instructions first, as the daemon
/// does for a continued session (`base_prompt::with_system_prompt`).
pub(crate) fn compacted_histories() -> [(&'static str, Vec<crate::types::ChatMessage>); 2] {
    use crate::types::ChatMessage;
    use rsi_common::types::{EventType, Role};
    let mut fresh = vec![
        ChatMessage::system(BASE_SENTINEL),
        ChatMessage::user(TASK_SENTINEL),
        ChatMessage::assistant("early answer"),
        ChatMessage::user("middle instruction"),
        ChatMessage::assistant("middle answer"),
        ChatMessage::user(LATEST_SENTINEL),
        ChatMessage::assistant("recent answer"),
    ];
    crate::compaction::compact_in_place(
        &mut fresh,
        5,
        Some(ChatMessage::system(format!(
            "[Conversation summary: {SUMMARY_SENTINEL}]"
        ))),
    );
    let events = [
        stored_event(1, EventType::Message, Some(Role::User), TASK_SENTINEL, None),
        stored_event(
            2,
            EventType::Message,
            Some(Role::Assistant),
            "early answer",
            None,
        ),
        stored_event(
            3,
            EventType::Message,
            Some(Role::User),
            "middle instruction",
            None,
        ),
        stored_event(
            4,
            EventType::Message,
            Some(Role::Assistant),
            "middle answer",
            None,
        ),
        stored_event(
            5,
            EventType::Message,
            Some(Role::User),
            LATEST_SENTINEL,
            None,
        ),
        stored_event(
            6,
            EventType::Message,
            Some(Role::Assistant),
            "recent answer",
            None,
        ),
        stored_event(
            7,
            EventType::Compressed,
            None,
            SUMMARY_SENTINEL,
            Some(serde_json::json!({"kept_messages": 2})),
        ),
    ];
    let mut resumed = crate::history::rebuild_history(&events);
    resumed.insert(0, ChatMessage::system(BASE_SENTINEL));
    [("fresh", fresh), ("resumed", resumed)]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::MessageRole;

    /// #7279: the live compaction and the stored-row rebuild give one history:
    /// the launch instructions, the task, the middle instruction, the summary
    /// and the kept tail, so a wire test over either sees the same input.
    #[test]
    fn fresh_and_resumed_compacted_histories_agree() {
        let [(_, fresh), (_, resumed)] = compacted_histories();
        let shape = |history: &[crate::types::ChatMessage]| {
            history
                .iter()
                .map(|message| (message.role, message.content.clone()))
                .collect::<Vec<_>>()
        };
        assert_eq!(shape(&fresh), shape(&resumed));
        assert_eq!(
            shape(&fresh),
            vec![
                (MessageRole::System, BASE_SENTINEL.to_owned()),
                (MessageRole::User, TASK_SENTINEL.to_owned()),
                (MessageRole::User, "middle instruction".to_owned()),
                (
                    MessageRole::System,
                    format!("[Conversation summary: {SUMMARY_SENTINEL}]")
                ),
                (MessageRole::User, LATEST_SENTINEL.to_owned()),
                (MessageRole::Assistant, "recent answer".to_owned()),
            ]
        );
    }
}
