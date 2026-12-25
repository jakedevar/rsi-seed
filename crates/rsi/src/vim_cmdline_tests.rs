//! The engine's command line, 'hlsearch' and messages on every vim surface
//! (#6673). The file viewer drew them first (#6585 S8); these tests cover the
//! prompt overlay, the input modal, the forms and the prompt editor.
//!
//! Each test drives the surface's real key path (`event::step_once`) and
//! draws the whole TUI (`ui::render`) into a test terminal, then asserts what
//! is on screen:
//!
//! - the open `/` (or `?`, `:`) line, with the keys the surface itself binds
//!   (`?` help, Enter, Esc, `q`) typed into the line instead of running,
//! - the matches the typed pattern ('incsearch') and then the last pattern
//!   ('hlsearch') highlight in the text,
//! - the engine's message (`E486: Pattern not found`), and
//! - a `:s` substitute editing the text.

use crate::app::App;
use crate::input_surface::InputSurface;
use crate::types::{OverlayState, Pane};
use crate::ui::session::cmdline_test_support::{highlighted, rows};
use crate::vim_conflict_tests::press;
use ratatui::buffer::Buffer;
use ratatui::{Terminal, backend::TestBackend};
use rsi_tui_base::textarea_cursor::CursorPos;
use uuid::Uuid;

// ---- the screen ----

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

/// `text` is drawn somewhere on screen.
fn drawn(screen: &Buffer, text: &str) -> bool {
    rows(screen).iter().any(|row| row.contains(text))
}

/// Assert `holds`, printing the screen when it does not.
fn check(holds: bool, what: &str, screen: &Buffer) {
    assert!(holds, "{what}\n{}", dump(screen));
}

fn fresh_search_state() -> impl Sized {
    crate::vim_textarea::reset_search_state();
    crate::ui::theme::pin_theme_state()
}

const TEXT: &str = "beta? alpha beta? alpha";
const SUBSTITUTED: &str = "beta? gamma beta? gamma";

// ---- the prompt overlay ----

fn prompt_surface(app: &App) -> &InputSurface {
    match app.focused_input_overlay() {
        Some(OverlayState::Prompt { surface, .. }) => surface,
        _ => panic!("expected the prompt overlay to stay open"),
    }
}

#[tokio::test]
async fn the_prompt_overlay_draws_its_command_line_matches_and_messages() {
    let _theme = fresh_search_state();
    let mut app = Box::new(crate::app::app_test_helpers::with_session_list(1));
    app.prompt_processor = None;
    crate::overlay::open_blank_popup(&mut app);
    press(&mut app, &format!("{TEXT}<Esc>0")).await;

    // `?` is the prompt's help key; in the open line it is a character.
    press(&mut app, "/beta?").await;
    let screen = draw(&mut app);
    check(drawn(&screen, "/beta?"), "the / line is drawn", &screen);
    check(
        highlighted(&screen, "beta?"),
        "'incsearch' highlights the typed pattern",
        &screen,
    );

    // Enter runs the search (it neither submits nor closes the prompt).
    press(&mut app, "<CR>").await;
    assert_eq!(prompt_surface(&app).textarea.cursor_pos(), (0, 12));
    let screen = draw(&mut app);
    check(
        highlighted(&screen, "beta?") && drawn(&screen, " NORMAL "),
        "'hlsearch' keeps the matches highlighted after Enter",
        &screen,
    );

    press(&mut app, "/zzz<CR>").await;
    let screen = draw(&mut app);
    check(
        drawn(&screen, "E486: Pattern not found: zzz"),
        "the engine's message is shown",
        &screen,
    );

    press(&mut app, ":s/alpha/gamma/g<CR>").await;
    assert_eq!(prompt_surface(&app).content(), SUBSTITUTED);

    // Esc cancels the line; the prompt stays open.
    press(&mut app, "/x<Esc>").await;
    let surface = prompt_surface(&app);
    assert!(surface.vim_state.cmdline.is_none());
    assert_eq!(surface.content(), SUBSTITUTED);
}

// ---- the input modal ----

fn modal_app() -> Box<App> {
    let (mut app, id) = crate::app::app_test_helpers::with_session_detail();
    *app.focused_pane_mut().unwrap() = Pane::SessionDetail { session_id: id };
    app.prompt_processor = None;
    app.overlay = OverlayState::InputModal {
        overlay_id: Uuid::new_v4(),
        surface: InputSurface::new_insert(),
        session_id: id,
    };
    Box::new(app)
}

fn modal_surface(app: &App) -> &InputSurface {
    match &app.overlay {
        OverlayState::InputModal { surface, .. } => surface,
        _ => panic!("expected the input modal to stay open"),
    }
}

#[tokio::test]
async fn the_input_modal_draws_its_command_line_matches_and_messages() {
    let _theme = fresh_search_state();
    let mut app = modal_app();
    press(&mut app, &format!("{TEXT}<Esc>$")).await;

    // `?` searches backward here (no RSI binding takes it).
    press(&mut app, "?alpha").await;
    let screen = draw(&mut app);
    check(drawn(&screen, "?alpha"), "the ? line is drawn", &screen);
    check(
        highlighted(&screen, "alpha"),
        "'incsearch' highlights the typed pattern",
        &screen,
    );
    press(&mut app, "<CR>").await;
    assert_eq!(modal_surface(&app).textarea.cursor_pos(), (0, 18));
    let screen = draw(&mut app);
    check(
        highlighted(&screen, "alpha"),
        "'hlsearch' keeps the matches highlighted",
        &screen,
    );

    press(&mut app, "/zzz<CR>").await;
    let screen = draw(&mut app);
    check(
        drawn(&screen, "E486: Pattern not found: zzz"),
        "the engine's message is shown",
        &screen,
    );

    // `q` closes the modal in normal mode; in the line it is typed.
    press(&mut app, ":q").await;
    let screen = draw(&mut app);
    check(drawn(&screen, ":q"), "the : line is drawn", &screen);
    press(&mut app, "<Esc>:s/alpha/gamma/g<CR>").await;
    assert_eq!(modal_surface(&app).content(), SUBSTITUTED);
}

// ---- the forms ----

async fn entity_form_app() -> Box<App> {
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
    app
}

fn entity_body(app: &App) -> &InputSurface {
    match &app.overlay {
        OverlayState::CreateEntityForm { body, .. } => body,
        _ => panic!("expected the create-entity form to stay open"),
    }
}

#[tokio::test]
async fn the_create_entity_form_draws_its_command_line_matches_and_messages() {
    let _theme = fresh_search_state();
    let mut app = entity_form_app().await;
    press(&mut app, &format!("i{TEXT}<Esc>0")).await;

    press(&mut app, "/beta?").await;
    let screen = draw(&mut app);
    check(drawn(&screen, "/beta?"), "the / line is drawn", &screen);
    check(
        highlighted(&screen, "beta?"),
        "'incsearch' highlights the typed pattern",
        &screen,
    );

    // Esc cancels the line; at rest in normal mode it would close the form.
    press(&mut app, "<Esc>").await;
    assert!(entity_body(&app).vim_state.cmdline.is_none());
    assert_eq!(entity_body(&app).textarea.cursor_pos(), (0, 0));

    press(&mut app, "/beta?<CR>").await;
    assert_eq!(entity_body(&app).textarea.cursor_pos(), (0, 12));
    let screen = draw(&mut app);
    check(
        highlighted(&screen, "beta?"),
        "'hlsearch' keeps the matches highlighted",
        &screen,
    );

    press(&mut app, "/zzz<CR>").await;
    let screen = draw(&mut app);
    check(
        drawn(&screen, "E486: Pattern not found: zzz"),
        "the engine's message is shown",
        &screen,
    );

    press(&mut app, ":s/alpha/gamma/g<CR>").await;
    assert_eq!(entity_body(&app).content(), SUBSTITUTED);
}

fn project_name(app: &App) -> &str {
    match &app.overlay {
        OverlayState::ProjectForm { name, .. } => name,
        _ => panic!("expected the project form to stay open"),
    }
}

/// A `FormText` form (the Issue editor and the project form):
/// the line takes Enter (the project form's save) and the substitute is
/// copied back into the form's field.
#[tokio::test]
async fn a_form_text_field_draws_its_command_line_matches_and_messages() {
    let _theme = fresh_search_state();
    let mut app = Box::new(crate::app::app_test_helpers::with_session_list(0));
    app.overlay = OverlayState::ProjectForm {
        focused_field: 0,
        name: String::new(),
        path: "/srv/app".to_string(),
        color_index: 0,
        editing_id: None,
        text: Default::default(),
    };
    crate::overlay::project_form::sync_project_text(&mut app);
    press(&mut app, &format!("{TEXT}<Esc>0")).await;
    assert_eq!(project_name(&app), TEXT);

    press(&mut app, "/beta?").await;
    let screen = draw(&mut app);
    check(drawn(&screen, "/beta?"), "the / line is drawn", &screen);
    check(
        highlighted(&screen, "beta?"),
        "'incsearch' highlights the typed pattern",
        &screen,
    );

    press(&mut app, "<CR>").await;
    let screen = draw(&mut app);
    check(
        highlighted(&screen, "beta?"),
        "Enter searched, the form did not save, and the matches stay highlighted",
        &screen,
    );

    press(&mut app, "/zzz<CR>").await;
    let screen = draw(&mut app);
    check(
        drawn(&screen, "E486: Pattern not found: zzz"),
        "the engine's message is shown",
        &screen,
    );

    press(&mut app, ":s/alpha/gamma/g<CR>").await;
    assert_eq!(project_name(&app), SUBSTITUTED);
}

// ---- the prompt editor ----

fn creator_app(text: &str) -> Box<App> {
    let mut app = Box::new(crate::app::app_test_helpers::with_session_list(1));
    app.prompt_creator_viewer = Some(crate::types::FileViewerState::new(
        std::path::PathBuf::from("/tmp/vim-cmdline-prompt.md"),
        text.to_string(),
    ));
    app.prompt_creator_state.editing = true;
    *app.focused_pane_mut().unwrap() = Pane::PromptCreator;
    app
}

fn creator_text(app: &App) -> String {
    app.prompt_creator_viewer
        .as_ref()
        .expect("expected the prompt editor to stay open")
        .surface
        .content()
}

#[tokio::test]
async fn the_prompt_editor_draws_its_command_line_matches_and_messages() {
    let _theme = fresh_search_state();
    let mut app = creator_app("beta? alpha\nbeta? alpha");

    // `q` closes the editor in normal mode; in the line it is typed.
    press(&mut app, "/beta?q").await;
    let screen = draw(&mut app);
    check(drawn(&screen, "/beta?q"), "the / line is drawn", &screen);
    press(&mut app, "<BS>").await;
    let screen = draw(&mut app);
    check(
        highlighted(&screen, "beta?"),
        "'incsearch' highlights the typed pattern",
        &screen,
    );

    press(&mut app, "<CR>").await;
    let viewer = app.prompt_creator_viewer.as_ref().unwrap();
    assert_eq!(viewer.surface.textarea.cursor_pos(), (1, 0));
    let screen = draw(&mut app);
    check(
        highlighted(&screen, "beta?"),
        "'hlsearch' keeps the matches highlighted",
        &screen,
    );

    press(&mut app, "/zzz<CR>").await;
    let screen = draw(&mut app);
    check(
        drawn(&screen, "E486: Pattern not found: zzz"),
        "the engine's message is shown",
        &screen,
    );

    press(&mut app, ":s/alpha/gamma/<CR>").await;
    assert_eq!(creator_text(&app), "beta? alpha\nbeta? gamma");

    // `:q` with unsaved changes is refused as in neovim; `:q!` closes.
    press(&mut app, ":q<CR>").await;
    let screen = draw(&mut app);
    check(
        drawn(&screen, "E37: No write since last change"),
        ":q keeps the unsaved prompt open",
        &screen,
    );
    assert!(app.prompt_creator_state.editing);
    press(&mut app, ":q!<CR>").await;
    assert!(!app.prompt_creator_state.editing);
}
