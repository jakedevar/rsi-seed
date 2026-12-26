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
use crossterm::event::{KeyCode, KeyEvent};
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

const PROMPT_NAME: &str = "vim-cmdline-prompt.md";

/// What the prompt editor's title row draws right after the prompt's name.
fn after_the_prompt_name(screen: &Buffer) -> String {
    rows(screen)
        .iter()
        .find_map(|row| {
            row.split_once(PROMPT_NAME)
                .map(|(_, after)| after.to_string())
        })
        .unwrap_or_else(|| panic!("the prompt's name is drawn\n{}", dump(screen)))
}

#[tokio::test]
async fn the_prompt_editors_title_shows_the_unsaved_mark_after_one_typed_character_and_not_after_i_and_esc()
 {
    let _theme = fresh_search_state();
    let mut app = creator_app("abc");

    press(&mut app, "i<Esc>").await;
    let screen = draw(&mut app);
    let after = after_the_prompt_name(&screen);
    check(
        after.starts_with(' ') && !after.starts_with(" [+]"),
        "after i and Esc the title is the name alone: the text did not change",
        &screen,
    );

    press(&mut app, "ix<Esc>").await;
    assert_eq!(creator_text(&app), "xabc");
    let screen = draw(&mut app);
    check(
        after_the_prompt_name(&screen).starts_with(" [+] "),
        "after one typed character the title marks the prompt unsaved",
        &screen,
    );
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

#[tokio::test]
async fn a_question_mark_opens_the_backward_search_line_in_the_create_entity_forms_body() {
    let _theme = fresh_search_state();
    let mut app = entity_form_app().await;
    press(&mut app, &format!("i{TEXT}<Esc>")).await;
    assert_eq!(entity_body(&app).textarea.cursor_pos(), (0, 22));
    assert!(entity_body(&app).vim_state.cmdline.is_none());

    press(&mut app, "?").await;
    let line = entity_body(&app).vim_state.cmdline.as_ref();
    assert_eq!(
        line.map(|line| (line.prefix(), line.text.as_str())),
        Some(('?', "")),
        "`?` at rest in normal mode opens the backward search line"
    );
    assert_eq!(entity_body(&app).content(), TEXT, "and types nothing");

    press(&mut app, "alpha").await;
    let screen = draw(&mut app);
    check(drawn(&screen, "?alpha"), "the ? line is drawn", &screen);
    check(
        highlighted(&screen, "alpha"),
        "'incsearch' highlights the typed pattern",
        &screen,
    );

    press(&mut app, "<CR>").await;
    assert!(entity_body(&app).vim_state.cmdline.is_none());
    assert_eq!(
        entity_body(&app).textarea.cursor_pos(),
        (0, 18),
        "Enter goes to the match before the cursor"
    );
    let screen = draw(&mut app);
    check(
        highlighted(&screen, "alpha"),
        "'hlsearch' keeps the matches highlighted",
        &screen,
    );
    press(&mut app, "?alpha<CR>").await;
    assert_eq!(
        entity_body(&app).textarea.cursor_pos(),
        (0, 6),
        "and again, to the one before that"
    );

    press(&mut app, "?zq<Esc>").await;
    assert!(
        entity_body(&app).vim_state.cmdline.is_none(),
        "Esc cancels the open line; at rest in normal mode it would close the form"
    );
    assert_eq!(entity_body(&app).textarea.cursor_pos(), (0, 6));
    assert_eq!(entity_body(&app).content(), TEXT);
}

#[tokio::test]
async fn on_a_narrow_screen_a_backward_search_typed_past_the_create_entity_forms_body_row_ends_on_its_cursor()
 {
    let _theme = fresh_search_state();
    let mut app = entity_form_app().await;
    press(&mut app, "ialpha beta<Esc>").await;

    let case = fifty_digits_after("?zq", "  Body: -- NORMAL --  ", 24);
    assert_eq!(case.row, "?…901234567890123456789 ");
    typed_past_its_cells_the_line_ends_on_its_cursor(&mut app, &case).await;

    press(&mut app, "<Esc>").await;
    assert!(entity_body(&app).vim_state.cmdline.is_none());
    assert_eq!(entity_body(&app).content(), "alpha beta");
}

const A_WORD_TWICE: &str = "alpha beta alpha beta";

#[tokio::test]
async fn a_question_mark_opens_the_backward_search_line_on_the_provider_forms_hint_row() {
    let _theme = fresh_search_state();
    let mut app = Box::new(crate::app::app_test_helpers::with_session_list(1));
    crate::overlay::provider_form::open_provider_form(&mut app, None);
    press(&mut app, &format!("{A_WORD_TWICE}<Esc>")).await;
    assert!(
        provider_name(&app).mode == crate::types::PopupMode::Normal,
        "the Name field opens in insert mode and Esc leaves it at rest in normal mode"
    );
    assert_eq!(provider_name(&app).textarea.cursor_pos(), (0, 20));
    assert!(provider_name(&app).vim_state.cmdline.is_none());

    press(&mut app, "?").await;
    let line = provider_name(&app).vim_state.cmdline.as_ref();
    assert_eq!(
        line.map(|line| (line.prefix(), line.text.as_str())),
        Some(('?', "")),
        "`?` at rest in normal mode opens the backward search line"
    );
    assert_eq!(
        provider_name(&app).content(),
        A_WORD_TWICE,
        "and types nothing"
    );

    press(&mut app, "alpha").await;
    let screen = draw_narrow(&mut app);
    let (x, y) = drawn_at(&screen, "?alpha");
    check(
        cells(&screen, y, x - 2, x) == "│ " && screen[(x - 2, y + 1)].symbol() == "└",
        "the ? line is on the form's hint row: the border and a blank are left of it and the \
         bottom border is under it",
        &screen,
    );
    assert_eq!(
        reversed(&screen, y, x, x + 46),
        [x + 6],
        "the cursor is the cell after the word typed\n{}",
        dump(&screen)
    );

    press(&mut app, "<CR>").await;
    assert!(
        provider_name(&app).vim_state.cmdline.is_none(),
        "Enter closes the line"
    );
    assert_eq!(
        provider_name(&app).textarea.cursor_pos(),
        (0, 11),
        "Enter goes to the match before the cursor"
    );

    press(&mut app, "?zq<Esc>").await;
    let name = provider_name(&app);
    assert!(
        name.vim_state.cmdline.is_none(),
        "Esc cancels the open line; the form stays open"
    );
    assert_eq!(name.textarea.cursor_pos(), (0, 11));
    assert_eq!(name.content(), A_WORD_TWICE);
}

fn project_field(app: &App) -> &InputSurface {
    crate::overlay::project_form::focused_surface(&app.overlay)
        .expect("expected the project form to stay open on a text field")
}

#[tokio::test]
async fn a_question_mark_opens_the_backward_search_line_in_the_project_forms_border() {
    const BEFORE: &str = "┌ New Project  NORMAL  ";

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
    press(&mut app, &format!("{A_WORD_TWICE}<Esc>")).await;
    assert_eq!(project_name(&app), A_WORD_TWICE);
    assert!(
        project_field(&app).mode == crate::types::PopupMode::Normal,
        "the Name field is loaded in insert mode and Esc leaves it at rest in normal mode"
    );
    assert_eq!(project_field(&app).textarea.cursor_pos(), (0, 20));
    assert!(project_field(&app).vim_state.cmdline.is_none());

    press(&mut app, "?").await;
    let line = project_field(&app).vim_state.cmdline.as_ref();
    assert_eq!(
        line.map(|line| (line.prefix(), line.text.as_str())),
        Some(('?', "")),
        "`?` at rest in normal mode opens the backward search line"
    );
    assert_eq!(project_name(&app), A_WORD_TWICE, "and types nothing");

    press(&mut app, "alpha").await;
    let screen = draw_narrow(&mut app);
    let (x, y) = drawn_at(&screen, "?alpha");
    let before = u16::try_from(BEFORE.chars().count()).unwrap();
    check(
        cells(&screen, y, x - before, x) == BEFORE,
        "the ? line is in the title of the form's border, after the form's name and the mode",
        &screen,
    );
    assert_eq!(
        reversed(&screen, y, x, x + 24),
        [x + 6],
        "the cursor is the cell after the word typed\n{}",
        dump(&screen)
    );

    press(&mut app, "<CR>").await;
    assert!(
        project_field(&app).vim_state.cmdline.is_none(),
        "Enter closes the line; the form does not save and stays open"
    );
    assert_eq!(
        project_field(&app).textarea.cursor_pos(),
        (0, 11),
        "Enter goes to the match before the cursor"
    );

    press(&mut app, "?zq<Esc>").await;
    assert!(
        project_field(&app).vim_state.cmdline.is_none(),
        "Esc cancels the open line; the form stays open"
    );
    assert_eq!(project_field(&app).textarea.cursor_pos(), (0, 11));
    assert_eq!(project_name(&app), A_WORD_TWICE);
}

// ---- a line longer than the cells a form's border has for it ----

fn draw_on(app: &mut App, (width, height): (u16, u16)) -> Buffer {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal
        .draw(|frame| crate::ui::render(frame, app))
        .unwrap();
    terminal.backend().buffer().clone()
}

/// A line typed past the end of the cells the title of a form's border has
/// for it.
struct TitleLine {
    /// The columns and rows of the screen.
    screen: (u16, u16),
    /// The title from the border's left corner up to the line.
    before: &'static str,
    /// The opener and the characters typed first: a line that fits.
    short: &'static str,
    /// What is typed after them.
    rest: String,
    /// The cells the line has.
    cells: u16,
    /// Those cells once all of the line is typed.
    row: String,
    /// The title from the line up to the border's right corner.
    after: &'static str,
}

/// Types `case` into the focused text box of `app`, which is in normal mode,
/// and draws the whole TUI after its short line and after all of it. Returns
/// the last screen, the column of the line's first cell and the title's row.
async fn typed_past_the_titles_cells_the_line_ends_on_its_cursor(
    app: &mut App,
    case: &TitleLine,
) -> (Buffer, u16, u16) {
    let count = |text: &str| u16::try_from(text.chars().count()).unwrap();
    press(app, case.short).await;
    let at_rest = draw_on(app, case.screen);
    let (x, y) = drawn_at(&at_rest, case.short);
    let (left, end) = (x - count(case.before), x + case.cells);
    let right = end + count(case.after);
    check(
        cells(&at_rest, y, left, x) == case.before,
        &format!("the title up to the line is {:?}", case.before),
        &at_rest,
    );
    let after_short = count(case.short);
    let border = "─".repeat(usize::from(case.cells - after_short - 1));
    check(
        cells(&at_rest, y, x + after_short + 1, right + 1) == format!("{}{border}┐", case.after),
        &format!(
            "the line has {} cells: after its cursor come {:?}, the border and its right corner",
            case.cells, case.after
        ),
        &at_rest,
    );
    assert_eq!(
        reversed(&at_rest, y, x, end),
        [x + after_short],
        "a line that fits is drawn from its start, its cursor after it\n{}",
        dump(&at_rest)
    );
    let bottom = (y + 1..case.screen.1)
        .find(|row| at_rest[(left, *row)].symbol() != "│")
        .unwrap();
    check(
        bottom > y + 3 && at_rest[(left, bottom)].symbol() == "└",
        "the form has rows under its title, down to its bottom border",
        &at_rest,
    );

    press(app, &case.rest).await;
    let long = draw_on(app, case.screen);
    for row in y + 1..=bottom {
        check(
            cells(&long, row, left, right + 1) == cells(&at_rest, row, left, right + 1),
            &format!("row {row} of the form does not move"),
            &long,
        );
    }
    check(
        cells(&long, y, left, x) == case.before,
        "the title up to the line does not move",
        &long,
    );
    check(
        cells(&long, y, x, end) == case.row,
        &format!("the line's cells are {:?}", case.row),
        &long,
    );
    check(
        cells(&long, y, end, right + 1) == format!("{}┐", case.after),
        &format!(
            "{:?} follows the line whole, then the border's right corner",
            case.after
        ),
        &long,
    );
    assert_eq!(
        reversed(&long, y, x, end),
        [end - 1],
        "the cursor is the last cell the line has\n{}",
        dump(&long)
    );
    (long, x, y)
}

#[tokio::test]
async fn on_a_narrow_screen_a_search_typed_past_the_project_forms_border_ends_on_its_cursor() {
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
    press(&mut app, "alpha beta<Esc>").await;

    let typed = fifty_digits_after("/zq", "", 24);
    assert_eq!(typed.row, "/…901234567890123456789 ");
    let case = TitleLine {
        screen: NARROW,
        before: "┌ New Project  NORMAL  ",
        short: typed.short,
        rest: typed.rest,
        cells: typed.cells,
        row: typed.row,
        after: "  ",
    };
    let (_, x, y) = typed_past_the_titles_cells_the_line_ends_on_its_cursor(&mut app, &case).await;

    crate::event::step_once(&mut app, KeyEvent::from(KeyCode::Home)).await;
    let home = draw_on(&mut app, NARROW);
    check(
        cells(&home, y, x, x + 27) == "/zq012345678901234567890  ┐",
        "with the cursor at its start the line is cut after its 24 cells, and the two blanks \
         and the corner follow it",
        &home,
    );
    assert_eq!(
        reversed(&home, y, x, x + 24),
        [x + 1],
        "the cursor is on the first character typed\n{}",
        dump(&home)
    );

    press(&mut app, "<Esc>").await;
    assert!(
        crate::overlay::project_form::focused_surface(&app.overlay)
            .is_some_and(|name| name.vim_state.cmdline.is_none())
    );
    assert_eq!(project_name(&app), "alpha beta");
}

/// The Issues workspace with its Create form open on the Title field, `title`
/// typed into it and Esc pressed.
async fn issue_create_form_app(title: &str) -> Box<App> {
    let mut app = Box::new(crate::app::app_test_helpers::with_session_list(0));
    app.tabs[app.active_tab].project_id = Some(Uuid::new_v4());
    app.open_or_focus_issues();
    app.handle_issue_workspace_action(crate::action_registry::ActionId::IssueNew)
        .await;
    assert!(app.issue_editor_open(), "the Create form is open");
    press(&mut app, &format!("{title}<Esc>")).await;
    app
}

fn issue_form(app: &App) -> &crate::types::IssueEditorState {
    match app.focused_pane() {
        Some(Pane::Issues(state)) => state.transient.editor.as_ref(),
        _ => None,
    }
    .expect("expected the Issue form to stay open")
}

const ISSUE_SCREEN: (u16, u16) = (125, 30);

#[tokio::test]
async fn a_line_typed_past_the_issue_editors_border_ends_on_its_cursor_and_the_title_counter_stays_whole()
 {
    let _theme = fresh_search_state();
    let long_title = "0123456789".repeat(15);
    let cases = [
        ("alpha beta", 28, ":…5678901234567890123456789 ", "  "),
        (
            long_title.as_str(),
            14,
            ":…90123456789 ",
            "  Title 150/200 ",
        ),
    ];
    for (title, room, row, after) in cases {
        let mut app = issue_create_form_app(title).await;
        assert_eq!(issue_form(&app).title, title);

        let typed = fifty_digits_after(":zq", "", room);
        assert_eq!(typed.row, row);
        let case = TitleLine {
            screen: ISSUE_SCREEN,
            before: "┌ Create Issue  NORMAL  ",
            short: typed.short,
            rest: typed.rest,
            cells: typed.cells,
            row: typed.row,
            after,
        };
        typed_past_the_titles_cells_the_line_ends_on_its_cursor(&mut app, &case).await;

        press(&mut app, "<Esc>").await;
        assert!(!app.issue_editor_cmdline_open());
        assert_eq!(issue_form(&app).title, title);
    }
}

// ---- the create-entity form's line beside a recording macro ----

/// The create-entity form on its Body in normal mode, `alpha beta` typed
/// into it and a macro recording into register `a`.
async fn entity_form_app_recording() -> Box<App> {
    let mut app = entity_form_app().await;
    press(&mut app, "ialpha beta<Esc>qa").await;
    assert_eq!(
        entity_body(&app).vim_state.macros.recording(),
        Some('a'),
        "`qa` in the Body starts a recording"
    );
    app
}

const RECORDING_LEAD: &str = "  Body: -- NORMAL --  recording @a  ";

#[tokio::test]
async fn on_a_narrow_screen_a_line_typed_past_the_body_row_beside_a_recording_macro_ends_on_its_cursor()
 {
    let _theme = fresh_search_state();
    let mut app = entity_form_app_recording().await;

    let case = fifty_digits_after(":zq", RECORDING_LEAD, 10);
    assert_eq!(case.row, ":…3456789 ");
    typed_past_its_cells_the_line_ends_on_its_cursor(&mut app, &case).await;

    press(&mut app, "<Esc>").await;
    let body = entity_body(&app);
    assert!(body.vim_state.cmdline.is_none());
    assert_eq!(body.vim_state.macros.recording(), Some('a'));
    assert_eq!(body.content(), "alpha beta");
}

#[tokio::test]
async fn with_under_three_cells_for_it_the_create_entity_forms_line_is_drawn_from_its_start_and_cut_by_the_row()
 {
    let _theme = fresh_search_state();
    let cases: [(u16, &str, Option<u16>); 4] = [
        (40, "", None),
        (41, ":", None),
        (42, ":z", None),
        (43, ":… ", Some(40)),
    ];
    for (width, shown, cursor) in cases {
        let mut app = entity_form_app_recording().await;
        let body_row = format!("│ {RECORDING_LEAD}{shown} │");
        for typed in [":zq", "0123456789012345678901234567890123456789"] {
            press(&mut app, typed).await;
            let screen = draw_on(&mut app, (width, 30));
            let found: Vec<u16> = (0..30)
                .filter(|y| cells(&screen, *y, 0, width) == body_row)
                .collect();
            assert_eq!(
                found.len(),
                1,
                "at {width} columns, after {typed:?}, the Body row is {body_row:?}\n{}",
                dump(&screen)
            );
            assert_eq!(
                reversed(&screen, found[0], 0, width),
                cursor.into_iter().collect::<Vec<_>>(),
                "at {width} columns, after {typed:?}, the cursor's cell\n{}",
                dump(&screen)
            );
        }
        press(&mut app, "<Esc>").await;
        assert!(entity_body(&app).vim_state.cmdline.is_none());
        assert_eq!(entity_body(&app).content(), "alpha beta");
    }
}

// ---- the cursor on a cluster of more than one character ----

#[tokio::test]
async fn the_cursor_of_the_input_modals_line_is_seen_on_an_accented_letter_typed_as_two_characters()
{
    let _theme = fresh_search_state();
    let mut app = modal_app();
    press(&mut app, "alpha beta<Esc>:ab").await;
    let (x, y) = drawn_at(&draw_narrow(&mut app), ":ab");
    let row = |screen: &Buffer| (cells(screen, y, x, x + 5), reversed(screen, y, x, x + 36));

    press(&mut app, "e\u{0301}").await;
    let typed = draw_narrow(&mut app);
    assert_eq!(
        row(&typed),
        (":abe\u{0301} ".to_string(), vec![x + 4]),
        "the accented letter takes one cell and the cursor's blank follows it\n{}",
        dump(&typed)
    );

    crate::event::step_once(&mut app, KeyEvent::from(KeyCode::Left)).await;
    let screen = draw_narrow(&mut app);
    assert_eq!(
        row(&screen),
        (":abe\u{0301} ".to_string(), vec![x + 3]),
        "after one Left the cursor is the accented letter's cell\n{}",
        dump(&screen)
    );

    crate::event::step_once(&mut app, KeyEvent::from(KeyCode::Left)).await;
    let screen = draw_narrow(&mut app);
    assert_eq!(
        row(&screen),
        (":abe\u{0301} ".to_string(), vec![x + 2]),
        "a second Left moves the cursor onto `b`: the letter is crossed in one press\n{}",
        dump(&screen)
    );

    crate::event::step_once(&mut app, KeyEvent::from(KeyCode::Right)).await;
    let screen = draw_narrow(&mut app);
    assert_eq!(
        row(&screen),
        (":abe\u{0301} ".to_string(), vec![x + 3]),
        "Right moves the cursor back onto the accented letter\n{}",
        dump(&screen)
    );
    crate::event::step_once(&mut app, KeyEvent::from(KeyCode::Right)).await;
    let screen = draw_narrow(&mut app);
    assert_eq!(
        row(&screen),
        (":abe\u{0301} ".to_string(), vec![x + 4]),
        "a second Right moves it past the letter, onto the blank at the end\n{}",
        dump(&screen)
    );

    press(&mut app, "<BS>").await;
    let screen = draw_narrow(&mut app);
    assert_eq!(
        (cells(&screen, y, x, x + 4), reversed(&screen, y, x, x + 36)),
        (":ab ".to_string(), vec![x + 3]),
        "one Backspace removes the letter and its accent\n{}",
        dump(&screen)
    );
    let line = modal_surface(&app).vim_state.cmdline.as_ref();
    assert_eq!(
        line.map(|line| (line.text.as_str(), line.cursor)),
        Some(("ab", 2))
    );

    press(&mut app, "<Esc>").await;
    let surface = modal_surface(&app);
    assert!(surface.vim_state.cmdline.is_none());
    assert_eq!(surface.content(), "alpha beta");
}
