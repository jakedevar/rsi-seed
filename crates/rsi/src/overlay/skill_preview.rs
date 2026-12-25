//! Read-only scrolling text overlay: the `SKILL.md` preview, and any other
//! text an operator must be able to read to its last line.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::app::App;
use crate::types::OverlayState;

/// Open the SKILL.md preview overlay on `content`, the text the daemon's
/// `GetSkill` returned for user skill `name`.
pub fn open_skill_preview(app: &mut App, name: &str, content: String) {
    open_text_preview(app, format!("SKILL: {name}"), content);
}

/// Open the same read-only scrolling view on any text, under `title`. Lines
/// are drawn as given, never wrapped: a caller that must show every character
/// keeps its lines within `TEXT_PREVIEW_MIN_LINE_CHARS`.
pub fn open_text_preview(app: &mut App, title: String, content: String) {
    app.overlay = OverlayState::SkillPreview {
        name: title,
        content,
        scroll_offset: 0,
    };
}

/// A line of at most this many characters is drawn whole at every size the
/// overlay takes on a terminal of 60 columns or more: the overlay is at least
/// 60 cells wide, and its border and padding take four of them.
pub const TEXT_PREVIEW_MIN_LINE_CHARS: usize = 52;

/// Handle keys inside the SkillPreview overlay.
pub(super) fn handle_skill_preview_key(app: &mut App, key: KeyEvent) {
    let total_lines = match &app.overlay {
        OverlayState::SkillPreview { content, .. } => content.lines().count(),
        _ => return,
    };

    match key.code {
        KeyCode::Char('j') | KeyCode::Down => {
            if let OverlayState::SkillPreview { scroll_offset, .. } = &mut app.overlay {
                if *scroll_offset + 1 < total_lines {
                    *scroll_offset += 1;
                }
            }
        }
        KeyCode::Char('k') | KeyCode::Up => {
            if let OverlayState::SkillPreview { scroll_offset, .. } = &mut app.overlay {
                *scroll_offset = scroll_offset.saturating_sub(1);
            }
        }
        KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            if let OverlayState::SkillPreview { scroll_offset, .. } = &mut app.overlay {
                *scroll_offset = (*scroll_offset + 10).min(total_lines.saturating_sub(1));
            }
        }
        KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            if let OverlayState::SkillPreview { scroll_offset, .. } = &mut app.overlay {
                *scroll_offset = scroll_offset.saturating_sub(10);
            }
        }
        KeyCode::Char('G') | KeyCode::End => {
            if let OverlayState::SkillPreview { scroll_offset, .. } = &mut app.overlay {
                *scroll_offset = total_lines.saturating_sub(1);
            }
        }
        KeyCode::Char('g') | KeyCode::Home => {
            if let OverlayState::SkillPreview { scroll_offset, .. } = &mut app.overlay {
                *scroll_offset = 0;
            }
        }
        KeyCode::Char('q') | KeyCode::Esc => {
            app.overlay = OverlayState::None;
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn preview(app: &App) -> (String, String, usize) {
        match &app.overlay {
            OverlayState::SkillPreview {
                name,
                content,
                scroll_offset,
            } => (name.clone(), content.clone(), *scroll_offset),
            _ => panic!("the preview overlay is open"),
        }
    }

    #[test]
    fn a_skill_preview_is_titled_as_a_skill_and_a_text_preview_as_given() {
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        open_skill_preview(&mut app, "review", "# Review\n".to_string());
        assert_eq!(
            preview(&app),
            ("SKILL: review".to_string(), "# Review\n".to_string(), 0)
        );
        open_text_preview(
            &mut app,
            "MCP server docs".to_string(),
            "one\ntwo".to_string(),
        );
        assert_eq!(
            preview(&app),
            ("MCP server docs".to_string(), "one\ntwo".to_string(), 0)
        );
    }

    #[test]
    fn every_line_of_a_text_preview_can_be_scrolled_to_and_the_view_closes() {
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        open_text_preview(&mut app, "text".to_string(), "one\ntwo\nthree".to_string());
        for expected in [1, 2, 2] {
            handle_skill_preview_key(&mut app, key(KeyCode::Char('j')));
            assert_eq!(preview(&app).2, expected);
        }
        handle_skill_preview_key(&mut app, key(KeyCode::Char('g')));
        assert_eq!(preview(&app).2, 0);
        handle_skill_preview_key(&mut app, key(KeyCode::Char('G')));
        assert_eq!(preview(&app).2, 2);
        handle_skill_preview_key(&mut app, key(KeyCode::Esc));
        assert!(matches!(app.overlay, OverlayState::None));
    }
}
