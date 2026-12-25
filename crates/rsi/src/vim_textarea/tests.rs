//! Vim textarea tests that drive the emulation through this crate's
//! `input_surface`; the rest live beside the module in `rsi-tui-base` (#4228).

use super::*;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui_textarea::TextArea;
use rsi_tui_base::textarea_cursor::CursorPos;

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn make_textarea(text: &str) -> TextArea<'static> {
    let lines: Vec<String> = text.lines().map(|l| l.to_string()).collect();
    if lines.is_empty() {
        TextArea::default()
    } else {
        TextArea::new(lines)
    }
}

fn text_content(ta: &TextArea<'_>) -> String {
    ta.lines().join("\n")
}

fn surface_key(surface: &mut crate::input_surface::InputSurface, code: KeyCode) {
    let config = crate::input_surface::InputSurfaceConfig {
        pass_through_unhandled: false,
        available_commands: &[],
        working_dir: None,
        submit_on_enter: false,
        standard_editing: false,
        vim_caps: crate::vim_textarea::VimCaps::ALL,
    };
    assert!(matches!(
        crate::input_surface::handle_key(surface, key(code), &config),
        crate::input_surface::InputAction::Consumed
    ));
}

fn change_and_escape(text: &str, col: usize, command: &str) -> String {
    let mut surface = crate::input_surface::InputSurface::default();
    *surface.textarea = make_textarea(text);
    move_cursor_to(&mut surface.textarea, 0, col);
    for ch in command.chars() {
        surface_key(&mut surface, KeyCode::Char(ch));
    }
    assert_eq!(surface.mode, crate::types::PopupMode::Insert);
    surface_key(&mut surface, KeyCode::Char('X'));
    surface_key(&mut surface, KeyCode::Esc);
    assert_eq!(surface.mode, crate::types::PopupMode::Normal);
    text_content(&surface.textarea)
}

#[test]
fn test_cw_last_word_preserves_line_break() {
    for first_line in ["hello world", "hello a", "a", "hello café"] {
        let col = first_line
            .chars()
            .position(|ch| ch == ' ')
            .map_or(0, |c| c + 1);
        let prefix: String = first_line.chars().take(col).collect();
        for suffix in ["", "\nsecond line"] {
            let text = format!("{first_line}{suffix}");
            assert_eq!(
                change_and_escape(&text, col, "cw"),
                format!("{prefix}X{suffix}"),
                "cw on {text:?}"
            );
        }
    }
}

#[test]
fn test_cw_keeps_following_spaces_and_word_boundaries() {
    for (text, col, expected) in [
        ("hello world  \nsecond line", 6, "hello X  \nsecond line"),
        ("hello world", 0, "X world"),
        ("hello world", 4, "hellX world"),
        ("one   two\nsecond line", 3, "oneXtwo\nsecond line"),
        ("one_two.rest\nsecond line", 0, "X.rest\nsecond line"),
        ("one...rest\nsecond line", 3, "oneXrest\nsecond line"),
    ] {
        assert_eq!(change_and_escape(text, col, "cw"), expected, "{text:?}");
    }
}

#[test]
fn test_counted_cw_changes_through_last_word_end() {
    for command in ["2cw", "c2w"] {
        assert_eq!(
            change_and_escape("one two three\nsecond line", 0, command),
            "X three\nsecond line"
        );
        assert_eq!(
            change_and_escape("one two\nsecond line", 0, command),
            "X\nsecond line"
        );
    }
}

#[test]
fn test_cw_and_word_change_share_line_end_boundaries() {
    for suffix in ["", "\n  second.line"] {
        for command in ["$cw", "$cW"] {
            assert_eq!(
                change_and_escape(&format!("one two.three{suffix}"), 0, command),
                format!("one two.threX{suffix}"),
                "{command} with suffix {suffix:?}"
            );
        }
        for command in ["2cW", "c2W"] {
            assert_eq!(
                change_and_escape(&format!("one.two three.four  {suffix}"), 0, command),
                format!("X  {suffix}"),
                "{command} with suffix {suffix:?}"
            );
        }
    }
}

#[test]
fn test_operator_dollar_still_includes_last_character() {
    for suffix in ["", "\nsecond line"] {
        let text = format!("hello world{suffix}");
        assert_eq!(
            change_and_escape(&text, 6, "c$"),
            format!("hello X{suffix}")
        );
        let mut ta = make_textarea(&text);
        let mut state = VimState::default();
        move_cursor_to(&mut ta, 0, 6);
        for ch in ['d', '$'] {
            handle_vim_normal(&mut ta, &mut state, key(KeyCode::Char(ch)), None);
        }
        assert_eq!(text_content(&ta), format!("hello {suffix}"));
    }
}

#[test]
fn test_ce_retains_inclusive_word_end_semantics() {
    for suffix in ["", "\nsecond line"] {
        assert_eq!(
            change_and_escape(&format!("hello world{suffix}"), 6, "ce"),
            format!("hello X{suffix}")
        );
        assert_eq!(
            change_and_escape(&format!("hello a{suffix}"), 6, "ce"),
            if suffix.is_empty() {
                "hello X"
            } else {
                "hello X line"
            }
        );
    }
}

#[test]
fn test_append_end_keeps_insert_position_after_last_character() {
    for first_line in ["hello world", "hello a", "a", "hello café", ""] {
        for suffix in ["", "\nsecond line"] {
            assert_eq!(
                change_and_escape(&format!("{first_line}{suffix}"), 0, "A"),
                format!("{first_line}X{suffix}")
            );
        }
    }
}

#[test]
fn test_word_change_through_shared_input_surface() {
    use crate::input_surface::{InputAction, InputSurface, InputSurfaceConfig, handle_key};
    use crate::types::PopupMode;

    for pass_through_unhandled in [false, true] {
        let config = InputSurfaceConfig {
            pass_through_unhandled,
            available_commands: &[],
            working_dir: None,
            submit_on_enter: false,
            standard_editing: false,
            vim_caps: crate::vim_textarea::VimCaps::ALL,
        };
        // Esc leaves the cursor on the typed X, as neovim does (#6585 S5).
        for (text, start, command, expected, cursor) in [
            ("foo.bar baz", 0, "cW", "X baz", (0, 0)),
            ("foo.bar\nnext.line", 0, "cW", "X\nnext.line", (0, 0)),
            (
                "foo.bar  \nnext.line",
                6,
                "cW",
                "foo.baX  \nnext.line",
                (0, 6),
            ),
            ("foo.bar baz tail", 0, "c2W", "X tail", (0, 0)),
        ] {
            let mut surface = InputSurface::default();
            *surface.textarea = make_textarea(text);
            surface.mode = PopupMode::Normal;
            move_cursor_to(&mut surface.textarea, 0, start);
            for ch in command.chars() {
                assert!(matches!(
                    handle_key(&mut surface, key(KeyCode::Char(ch)), &config),
                    InputAction::Consumed,
                ));
            }
            assert_eq!(surface.mode, PopupMode::Insert);
            handle_key(&mut surface, key(KeyCode::Char('X')), &config);
            handle_key(&mut surface, key(KeyCode::Esc), &config);
            assert_eq!(surface.mode, PopupMode::Normal);
            assert_eq!(text_content(&surface.textarea), expected);
            assert_eq!(surface.textarea.cursor_pos(), cursor);
        }
    }
}
