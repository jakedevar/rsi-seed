//! `recording @r` on every vim surface that records a macro (#6703).
//!
//! While `VimState::macros.recording()` is `Some(r)`, each surface draws
//! `recording @r` beside its mode label and keeps the label whole. Each test
//! drives the surface's real key path (`event::step_once`) and draws the whole
//! TUI (`ui::render`) into a test terminal. The file viewer, the prompt
//! creator and the question modal bind `q` to close, so they never record
//! (`VimCap::MacroRecord` is off there, #6585 S11).

use crate::app::App;
use crate::input_surface::InputSurface;
use crate::types::{OverlayState, Pane, PopupMode};
use crate::ui::session::cmdline_test_support::rows;
use crate::vim_conflict_tests::press;
use ratatui::buffer::Buffer;
use ratatui::{Terminal, backend::TestBackend};
use uuid::Uuid;

fn draw(app: &mut App) -> Buffer {
    let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
    terminal
        .draw(|frame| crate::ui::render(frame, app))
        .unwrap();
    terminal.backend().buffer().clone()
}

fn dump(screen: &Buffer) -> String {
    rows(screen).join("\n")
}

/// Assert every needle is drawn, on the same screen row when `same_row`.
fn check_drawn(screen: &Buffer, needles: &[&str], same_row: bool) {
    let found = if same_row {
        rows(screen)
            .iter()
            .any(|row| needles.iter().all(|n| row.contains(n)))
    } else {
        needles
            .iter()
            .all(|n| rows(screen).iter().any(|row| row.contains(n)))
    };
    assert!(found, "expected {needles:?} on screen:\n{}", dump(screen));
}

fn pinned() -> impl Sized {
    crate::vim_textarea::reset_search_state();
    crate::ui::theme::pin_theme_state()
}

// ---- the session input bar ----

#[tokio::test]
async fn the_input_bar_draws_recording_beside_its_whole_mode_label() {
    let _theme = pinned();
    let (mut app, id) = crate::app::app_test_helpers::with_session_detail();
    *app.focused_pane_mut().unwrap() = Pane::SessionDetail { session_id: id };
    app.prompt_processor = None;
    let mut app = Box::new(app);
    {
        let surface = &mut app.sessions.get_mut(&id).unwrap().input_bar.surface;
        surface.textarea.insert_str("alpha beta");
        surface.mode = PopupMode::Normal;
    }
    press(&mut app, "qa").await;
    let surface = &app.sessions[&id].input_bar.surface;
    assert_eq!(surface.vim_state.macros.recording(), Some('a'));

    let screen = draw(&mut app);
    check_drawn(&screen, &["recording @a"], false);
    check_drawn(&screen, &["NORMAL ›"], true);

    // The register follows the key: `q` ends it, `qb` starts another.
    press(&mut app, "q").await;
    press(&mut app, "qb").await;
    let screen = draw(&mut app);
    check_drawn(&screen, &["recording @b"], false);
    check_drawn(&screen, &["NORMAL ›"], true);
}

#[tokio::test]
async fn the_input_bar_keeps_a_wide_label_whole_while_recording() {
    let _theme = pinned();
    let (mut app, id) = crate::app::app_test_helpers::with_session_detail();
    *app.focused_pane_mut().unwrap() = Pane::SessionDetail { session_id: id };
    app.prompt_processor = None;
    let mut app = Box::new(app);
    {
        let surface = &mut app.sessions.get_mut(&id).unwrap().input_bar.surface;
        surface.textarea.insert_str("alpha beta");
        surface.mode = PopupMode::Normal;
    }
    // INSERT (via `i`) is the label in the fixed-width prompt column.
    press(&mut app, "qai").await;
    let screen = draw(&mut app);
    check_drawn(&screen, &["recording @a"], false);
    check_drawn(&screen, &["INSERT ›"], true);
}

// ---- the prompt overlay ----

#[tokio::test]
async fn the_prompt_overlay_draws_recording_beside_its_mode_label() {
    let _theme = pinned();
    let mut app = Box::new(crate::app::app_test_helpers::with_session_list(1));
    app.prompt_processor = None;
    crate::overlay::open_blank_popup(&mut app);
    press(&mut app, "alpha<Esc>0qa").await;
    match app.focused_input_overlay() {
        Some(OverlayState::Prompt { surface, .. }) => {
            assert_eq!(surface.vim_state.macros.recording(), Some('a'));
        }
        _ => panic!("expected the prompt overlay to stay open"),
    }
    let screen = draw(&mut app);
    check_drawn(&screen, &[" NORMAL ", "recording @a"], true);
}

// ---- the input modal ----

#[tokio::test]
async fn the_input_modal_draws_recording_beside_its_mode_label() {
    let _theme = pinned();
    let (mut app, id) = crate::app::app_test_helpers::with_session_detail();
    *app.focused_pane_mut().unwrap() = Pane::SessionDetail { session_id: id };
    app.prompt_processor = None;
    app.overlay = OverlayState::InputModal {
        overlay_id: Uuid::new_v4(),
        surface: InputSurface::new_insert(),
        session_id: id,
    };
    let mut app = Box::new(app);
    press(&mut app, "alpha<Esc>0qa").await;
    match &app.overlay {
        OverlayState::InputModal { surface, .. } => {
            assert_eq!(surface.vim_state.macros.recording(), Some('a'));
        }
        _ => panic!("expected the input modal to stay open"),
    }
    let screen = draw(&mut app);
    check_drawn(&screen, &[" NORMAL ", "recording @a"], true);
}

// ---- the forms ----

#[tokio::test]
async fn the_create_entity_form_draws_recording_beside_its_mode() {
    let _theme = pinned();
    let mut app = Box::new(crate::app::app_test_helpers::with_session_list(1));
    app.create_entity_draft = None;
    crate::overlay::create_entity_form::open_create_entity_form(
        &mut app,
        rsi_common::types::SessionKind::Standard,
        None,
    )
    .await;
    if let OverlayState::CreateEntityForm { focused_field, .. } = &mut app.overlay {
        *focused_field = crate::types::CreateEntityField::Body;
    }
    press(&mut app, "ialpha<Esc>0qa").await;
    match &app.overlay {
        OverlayState::CreateEntityForm { body, .. } => {
            assert_eq!(body.vim_state.macros.recording(), Some('a'));
        }
        _ => panic!("expected the create-entity form to stay open"),
    }
    let screen = draw(&mut app);
    check_drawn(&screen, &["-- NORMAL --", "recording @a"], true);
}
