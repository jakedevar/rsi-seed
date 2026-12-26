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

// ---- a line longer than its row ----

const NARROW: (u16, u16) = (50, 30);

fn draw_narrow(app: &mut App) -> Buffer {
    let mut terminal = Terminal::new(TestBackend::new(NARROW.0, NARROW.1)).unwrap();
    terminal
        .draw(|frame| crate::ui::render(frame, app))
        .unwrap();
    terminal.backend().buffer().clone()
}

/// The cells of row `y` from column `from` up to `to`, as text.
fn cells(screen: &Buffer, y: u16, from: u16, to: u16) -> String {
    (from..to).map(|x| screen[(x, y)].symbol()).collect()
}

/// The columns of row `y` from `from` up to `to` that are drawn reversed.
fn reversed(screen: &Buffer, y: u16, from: u16, to: u16) -> Vec<u16> {
    use ratatui::style::Modifier;
    (from..to)
        .filter(|x| screen[(*x, y)].modifier.contains(Modifier::REVERSED))
        .collect()
}

/// The one place `shown` is drawn, a character a cell: the column of its
/// first cell, and its row.
fn drawn_at(screen: &Buffer, shown: &str) -> (u16, u16) {
    let wide = u16::try_from(shown.chars().count()).unwrap();
    let found: Vec<(u16, u16)> = (0..screen.area.height)
        .flat_map(|y| (0..=screen.area.width - wide).map(move |x| (x, y)))
        .filter(|(x, y)| cells(screen, *y, *x, *x + wide) == shown)
        .collect();
    assert_eq!(found.len(), 1, "{shown:?} is drawn once\n{}", dump(screen));
    found[0]
}

/// A line typed past the end of the cells a surface has for it.
struct LongLine {
    /// The opener and the characters typed first: a line that fits.
    short: &'static str,
    /// What is typed after them.
    rest: String,
    /// What the row shows between the pop-up's padding and the line.
    lead: &'static str,
    /// The cells the line has, from its first to the pop-up's padding.
    cells: u16,
    /// Those cells once all of the line is typed.
    row: String,
}

/// `short` and fifty digits in `cells` cells: the opener, `…`, the end of
/// the line and the cursor's blank.
fn fifty_digits_after(short: &'static str, lead: &'static str, cells: u16) -> LongLine {
    let rest = "0123456789".repeat(5);
    let line = format!("{short}{rest}");
    let run = &line[line.len() - (usize::from(cells) - 3)..];
    let row = format!("{}…{run} ", &short[..1]);
    LongLine {
        short,
        rest,
        lead,
        cells,
        row,
    }
}

/// Types `case` into the focused surface of `app`, which is in normal mode,
/// and draws the whole TUI on a [`NARROW`] screen after its short line and
/// after all of it.
async fn typed_past_its_cells_the_line_ends_on_its_cursor(app: &mut App, case: &LongLine) {
    press(app, case.short).await;
    let at_rest = draw_narrow(app);
    let (x, y) = drawn_at(&at_rest, case.short);
    let lead = u16::try_from(case.lead.len()).unwrap();
    let (left, end) = (x - lead - 2, x + case.cells);
    let border = at_rest[(left, y)].symbol().to_string();
    check(
        border != " "
            && cells(&at_rest, y, left + 1, x) == format!(" {}", case.lead)
            && cells(&at_rest, y, end, end + 2) == format!(" {border}"),
        &format!(
            "the line has {} cells: the pop-up's border, a blank and {:?} are left of it, a \
             blank and the border right of it",
            case.cells, case.lead
        ),
        &at_rest,
    );
    let is_border = |row: &u16| at_rest[(left, *row)].symbol() == border;
    let top = (0..y).rev().find(|row| !is_border(row)).unwrap();
    let bottom = (y + 1..NARROW.1).find(|row| !is_border(row)).unwrap();
    check(
        top + 2 < y,
        "the pop-up has rows above the line's",
        &at_rest,
    );
    let after_short = u16::try_from(case.short.len()).unwrap();
    assert_eq!(
        reversed(&at_rest, y, x, end),
        [x + after_short],
        "a line that fits is drawn from its start, its cursor after it\n{}",
        dump(&at_rest)
    );

    press(app, &case.rest).await;
    let long = draw_narrow(app);
    for row in (top..=bottom).filter(|row| *row != y) {
        check(
            cells(&long, row, left, end + 2) == cells(&at_rest, row, left, end + 2),
            &format!("row {row} of the pop-up does not move"),
            &long,
        );
    }
    check(
        cells(&long, y, left, x) == cells(&at_rest, y, left, x)
            && cells(&long, y, end, end + 2) == cells(&at_rest, y, end, end + 2),
        "on the line's row nothing but the line moves",
        &long,
    );
    check(
        cells(&long, y, x, end) == case.row,
        &format!("the line's cells are {:?}", case.row),
        &long,
    );
    assert_eq!(
        reversed(&long, y, x, end),
        [end - 1],
        "the cursor is the last cell the line has\n{}",
        dump(&long)
    );
}

#[tokio::test]
async fn on_a_narrow_screen_a_line_typed_past_the_prompt_overlays_mode_row_ends_on_its_cursor() {
    let _theme = fresh_search_state();
    let mut app = Box::new(crate::app::app_test_helpers::with_session_list(1));
    app.prompt_processor = None;
    crate::overlay::open_blank_popup(&mut app);
    press(&mut app, "alpha beta<Esc>").await;

    let case = fifty_digits_after(":zq", "", 36);
    assert_eq!(case.row, ":…789012345678901234567890123456789 ");
    typed_past_its_cells_the_line_ends_on_its_cursor(&mut app, &case).await;

    press(&mut app, "<Esc>").await;
    let surface = prompt_surface(&app);
    assert!(surface.vim_state.cmdline.is_none());
    assert_eq!(surface.content(), "alpha beta");
}

#[tokio::test]
async fn on_a_narrow_screen_a_search_typed_past_the_input_modals_hint_row_ends_on_its_cursor() {
    let _theme = fresh_search_state();
    let mut app = modal_app();
    press(&mut app, "alpha beta<Esc>").await;

    let case = fifty_digits_after("/zq", "", 36);
    assert_eq!(case.row, "/…789012345678901234567890123456789 ");
    typed_past_its_cells_the_line_ends_on_its_cursor(&mut app, &case).await;

    press(&mut app, "<Esc>").await;
    let surface = modal_surface(&app);
    assert!(surface.vim_state.cmdline.is_none());
    assert_eq!(surface.content(), "alpha beta");
}

fn provider_name(app: &App) -> &InputSurface {
    match &app.overlay {
        OverlayState::ProviderForm { name, .. } => name,
        _ => panic!("expected the provider form to stay open"),
    }
}

#[tokio::test]
async fn on_a_narrow_screen_a_line_of_wide_characters_typed_past_the_provider_forms_hint_row_ends_on_its_cursor()
 {
    let _theme = fresh_search_state();
    let mut app = Box::new(crate::app::app_test_helpers::with_session_list(1));
    crate::overlay::provider_form::open_provider_form(&mut app, None);
    press(&mut app, "alpha beta<Esc>").await;

    let rest = "東京都港区".repeat(6);
    let last_21: String = rest.chars().skip(9).flat_map(|ch| [ch, ' ']).collect();
    let case = LongLine {
        short: ":zq",
        rest,
        lead: "",
        cells: 46,
        row: format!(":… {last_21} "),
    };
    typed_past_its_cells_the_line_ends_on_its_cursor(&mut app, &case).await;

    press(&mut app, "<Esc>").await;
    let name = provider_name(&app);
    assert!(name.vim_state.cmdline.is_none());
    assert_eq!(name.content(), "alpha beta");
}

#[tokio::test]
async fn on_a_narrow_screen_a_line_typed_past_the_create_entity_forms_body_row_ends_on_its_cursor()
{
    let _theme = fresh_search_state();
    let mut app = entity_form_app().await;
    press(&mut app, "ialpha beta<Esc>").await;

    let case = fifty_digits_after(":zq", "  Body: -- NORMAL --  ", 24);
    assert_eq!(case.row, ":…901234567890123456789 ");
    typed_past_its_cells_the_line_ends_on_its_cursor(&mut app, &case).await;

    press(&mut app, "<Esc>").await;
    assert!(entity_body(&app).vim_state.cmdline.is_none());
    assert_eq!(entity_body(&app).content(), "alpha beta");
}
