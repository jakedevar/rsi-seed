//! A key an open model picker ignores goes no further (#1380).
//!
//! Four callers hold a model picker over something else: Settings (its Model
//! Roles rows), the global picker over any pane, a prompt in `app.overlay`
//! and a prompt in the input-overlay stack. Each test drives
//! `event::step_once` with a picker open and asserts that what lies behind
//! the picker stays as it was, and that the operator can still leave the
//! picker.

use crate::app::App;
use crate::event::step_once;
use crate::settings_registry::SettingsSection;
use crate::types::{ModelDropdownState, OverlayState, Pane, PopupMode, SettingsFocus};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use rsi_common::types::SessionProvider;
use rsi_tui_base::textarea_cursor::CursorPos;
use uuid::Uuid;

const NONE: KeyModifiers = KeyModifiers::NONE;
const CTRL: KeyModifiers = KeyModifiers::CONTROL;
const ALT: KeyModifiers = KeyModifiers::ALT;
const CTRL_SHIFT: KeyModifiers = KeyModifiers::CONTROL.union(KeyModifiers::SHIFT);

type Chord = (KeyCode, KeyModifiers);

async fn press(app: &mut App, chord: Chord) {
    step_once(app, KeyEvent::new(chord.0, chord.1)).await;
}

fn named(chord: Chord) -> String {
    format!("{:?} with {:?}", chord.0, chord.1)
}

fn set_editing(app: &mut App, standard: bool) {
    if standard {
        crate::settings::DaemonFeatureEntry::update_from_json(
            &mut app.daemon_features,
            &serde_json::json!({ "editing_mode": "standard" }),
        );
        assert!(app.standard_editing(), "Standard editing is on");
    }
    app.sync_standard_surfaces();
}

fn two_models() -> Vec<(String, String)> {
    vec![
        ("first".to_string(), "First".to_string()),
        ("second".to_string(), "Second".to_string()),
    ]
}

fn notices(app: &App) -> Vec<String> {
    app.notifications
        .iter()
        .map(|notice| notice.message.clone())
        .collect()
}

#[test]
fn the_predicate_lets_only_the_help_key_ctrl_m_and_a_space_that_closes_the_picker_go_on() {
    use crate::overlay::passes_open_model_picker;
    let key = |code, modifiers| KeyEvent::new(code, modifiers);
    for space_closes in [false, true] {
        assert!(passes_open_model_picker(
            key(KeyCode::Char('?'), NONE),
            space_closes
        ));
        assert!(passes_open_model_picker(
            key(KeyCode::Char('?'), KeyModifiers::SHIFT),
            space_closes
        ));
        assert!(passes_open_model_picker(
            key(KeyCode::Char('m'), CTRL),
            space_closes
        ));
        for stopped in [
            (KeyCode::Char('q'), ALT),
            (KeyCode::Char('/'), CTRL),
            (KeyCode::Char('/'), ALT),
            (KeyCode::Char('j'), CTRL),
            (KeyCode::Char('k'), CTRL),
            (KeyCode::Char('g'), CTRL),
            (KeyCode::Char('G'), CTRL_SHIFT),
            (KeyCode::Char('1'), ALT),
            (KeyCode::Char('m'), CTRL_SHIFT),
            (KeyCode::Char('m'), NONE),
            (KeyCode::Char('?'), CTRL),
            (KeyCode::Char(' '), CTRL),
            (KeyCode::Char(' '), ALT),
            (KeyCode::Char('x'), NONE),
            (KeyCode::Char('h'), NONE),
            (KeyCode::Left, NONE),
        ] {
            assert!(
                !passes_open_model_picker(key(stopped.0, stopped.1), space_closes),
                "{} stops at the picker",
                named(stopped)
            );
        }
        assert_eq!(
            passes_open_model_picker(key(KeyCode::Char(' '), NONE), space_closes),
            space_closes,
            "plain Space goes on only where it closes the picker"
        );
    }
}

fn settings_pane() -> Box<App> {
    let mut app = Box::new(crate::app::app_test_helpers::with_session_list(0));
    let focused = app.active_tab().focused_pane;
    *app.active_tab_mut()
        .layout
        .find_pane_mut(focused)
        .expect("focused pane") = Pane::Settings;
    app
}

fn open_the_settings_picker(app: &mut App) {
    assert!(crate::settings_keys::handle_settings_key(
        app,
        KeyEvent::new(KeyCode::Enter, NONE)
    ));
    assert!(
        app.settings_state.model_dropdown.open,
        "Enter on a Model Roles row opens its picker"
    );
}

fn settings_with_one_edit_staged_and_its_picker_open() -> Box<App> {
    let mut app = settings_pane();
    app.selected_provider = SessionProvider::Claude;
    app.custom_provider_index = None;
    app.selected_model = Some("claude-opus-5-5".to_string());
    app.available_models = crate::app::models_for_provider(SessionProvider::Claude);
    app.settings_state.focus = SettingsFocus::Items;
    app.settings_state.section = SettingsSection::Screen;
    app.settings_state.selected_index = 0;
    assert!(crate::settings_keys::handle_settings_key(
        &mut app,
        KeyEvent::new(KeyCode::Char(' '), NONE)
    ));
    assert_eq!(
        crate::settings_staging::pending_count(&app),
        1,
        "one edit is staged, so a close would discard it"
    );
    app.settings_state.section = SettingsSection::ModelRoles;
    app.settings_state.selected_index = 0;
    open_the_settings_picker(&mut app);
    app
}

#[derive(Debug, PartialEq)]
struct BehindTheSettingsPicker {
    settings_focused: bool,
    section: SettingsSection,
    row: usize,
    focus: SettingsFocus,
    search_typed: bool,
    search: String,
    staged_edits: usize,
    notices: Vec<String>,
    global_picker_open: bool,
}

fn behind_the_settings_picker(app: &App) -> BehindTheSettingsPicker {
    BehindTheSettingsPicker {
        settings_focused: matches!(app.focused_pane(), Some(Pane::Settings)),
        section: app.settings_state.section,
        row: app.settings_state.selected_index,
        focus: app.settings_state.focus,
        search_typed: app.settings_state.query_active,
        search: app.settings_state.query.clone(),
        staged_edits: crate::settings_staging::pending_count(app),
        notices: notices(app),
        global_picker_open: app.model_dropdown.open,
    }
}

#[tokio::test]
async fn with_the_settings_picker_open_a_key_it_ignores_changes_nothing_behind_it_and_space_then_closes_the_picker_only()
 {
    let mut app = settings_with_one_edit_staged_and_its_picker_open();
    let before = behind_the_settings_picker(&app);
    assert!(before.settings_focused && before.staged_edits == 1 && !before.search_typed);
    let picker_row = app.settings_state.model_dropdown.selected_index;

    for chord in [
        (KeyCode::Char('q'), ALT),
        (KeyCode::Char('/'), CTRL),
        (KeyCode::Char('/'), ALT),
        (KeyCode::Char('j'), CTRL),
        (KeyCode::Char('1'), ALT),
        (KeyCode::Char('x'), NONE),
    ] {
        press(&mut app, chord).await;
        assert_eq!(
            behind_the_settings_picker(&app),
            before,
            "{}: Settings stays focused with its edit staged, no notice, no search line, the same row",
            named(chord)
        );
        assert!(
            app.settings_state.model_dropdown.open,
            "{}: the picker stays open",
            named(chord)
        );
        assert!(
            !app.settings_state.model_dropdown.filter_editing
                && app.settings_state.model_dropdown.selected_index == picker_row,
            "{}: the picker's own row and filter stay",
            named(chord)
        );
    }
    assert!(
        !notices(&app)
            .iter()
            .any(|notice| notice.contains("Discarded")),
        "no staged edit was discarded"
    );

    press(&mut app, (KeyCode::Char(' '), NONE)).await;
    assert!(
        !app.settings_state.model_dropdown.open,
        "plain Space on the Model Roles row closes the picker"
    );
    assert_eq!(app.settings_state.active_dropdown_item, None);
    assert_eq!(
        behind_the_settings_picker(&app),
        before,
        "Space closes the picker only: Settings, its row and its staged edit stay"
    );
}

#[tokio::test]
async fn plain_q_ctrl_q_and_esc_each_dismiss_the_settings_picker_and_leave_settings_open_with_its_edit_staged()
 {
    let mut app = settings_with_one_edit_staged_and_its_picker_open();
    let before = behind_the_settings_picker(&app);
    for chord in [
        (KeyCode::Char('q'), NONE),
        (KeyCode::Char('q'), CTRL),
        (KeyCode::Esc, NONE),
    ] {
        press(&mut app, chord).await;
        assert!(
            !app.settings_state.model_dropdown.open,
            "{} dismisses the picker",
            named(chord)
        );
        assert_eq!(
            behind_the_settings_picker(&app),
            before,
            "{} dismisses the picker and nothing else",
            named(chord)
        );
        open_the_settings_picker(&mut app);
    }
}

#[tokio::test]
async fn with_the_settings_picker_open_ctrl_m_closes_that_picker_and_opens_no_global_picker_and_ctrl_m_again_opens_the_global_picker()
 {
    let mut app = settings_with_one_edit_staged_and_its_picker_open();
    let before = behind_the_settings_picker(&app);
    assert!(before.settings_focused && before.staged_edits == 1 && !before.global_picker_open);

    press(&mut app, (KeyCode::Char('m'), CTRL)).await;
    assert!(
        !app.settings_state.model_dropdown.open,
        "Ctrl-M closes Settings' own picker"
    );
    assert_eq!(app.settings_state.active_dropdown_item, None);
    assert_eq!(
        behind_the_settings_picker(&app),
        before,
        "Ctrl-M at Settings' open picker goes no further: no global picker opens, Settings stays focused on its row with its edit staged"
    );

    press(&mut app, (KeyCode::Char('m'), CTRL)).await;
    assert!(
        !app.settings_state.model_dropdown.open,
        "with no picker open Ctrl-M does not open Settings' picker"
    );
    assert_eq!(
        behind_the_settings_picker(&app),
        BehindTheSettingsPicker {
            global_picker_open: true,
            ..before
        },
        "with no picker open Ctrl-M goes on from Settings to the keymap's toggle, which opens the global picker and changes nothing else"
    );
}

fn open_the_global_picker(app: &mut App) {
    app.model_dropdown = ModelDropdownState::new(app.selected_provider, two_models(), None);
    assert!(app.model_dropdown.open, "the global picker is open");
}

#[tokio::test]
async fn with_the_global_picker_open_over_settings_alt_q_and_a_plain_unknown_key_leave_settings_focused_and_the_picker_open()
 {
    let mut app = settings_pane();
    app.settings_state.focus = SettingsFocus::Items;
    app.settings_state.section = SettingsSection::Screen;
    app.settings_state.selected_index = 0;
    assert!(crate::settings_keys::handle_settings_key(
        &mut app,
        KeyEvent::new(KeyCode::Char(' '), NONE)
    ));
    open_the_global_picker(&mut app);
    let before = behind_the_settings_picker(&app);
    assert!(before.settings_focused && before.staged_edits == 1);

    for chord in [(KeyCode::Char('q'), ALT), (KeyCode::Char('x'), NONE)] {
        press(&mut app, chord).await;
        assert_eq!(
            behind_the_settings_picker(&app),
            before,
            "{}: Settings stays focused with its edit staged and the global picker open",
            named(chord)
        );
    }

    press(&mut app, (KeyCode::Char('m'), CTRL)).await;
    assert!(!app.model_dropdown.open, "Ctrl-M closes the global picker");
    assert_eq!(
        behind_the_settings_picker(&app),
        BehindTheSettingsPicker {
            global_picker_open: false,
            ..before
        },
        "Ctrl-M closes the global picker only"
    );
}

fn detail_with_a_two_line_draft(standard: bool) -> (Box<App>, Uuid) {
    let (app, id) = crate::app::app_test_helpers::with_session_detail();
    let mut app = Box::new(app);
    *app.focused_pane_mut().expect("focused pane") = Pane::SessionDetail { session_id: id };
    app.prompt_processor = None;
    let surface = &mut app
        .sessions
        .get_mut(&id)
        .expect("the fixture session")
        .input_bar
        .surface;
    surface.textarea.insert_str("one\ntwo");
    surface.mode = PopupMode::Insert;
    surface
        .textarea
        .move_data_cursor(ratatui_textarea::CursorMove::Jump(0, 1));
    set_editing(&mut app, standard);
    open_the_global_picker(&mut app);
    (app, id)
}

#[derive(Debug, PartialEq)]
struct BehindTheGlobalPicker {
    draft: String,
    cursor: (usize, usize),
    mode: PopupMode,
    literal_insert_waits: bool,
    correction_in_flight: bool,
    correction_waits: bool,
    no_overlay: bool,
    detail_focused: bool,
    notices: Vec<String>,
}

fn behind_the_global_picker(app: &App, id: Uuid) -> BehindTheGlobalPicker {
    let surface = &app.sessions[&id].input_bar.surface;
    BehindTheGlobalPicker {
        draft: surface.content(),
        cursor: surface.textarea.cursor_pos(),
        mode: surface.mode,
        literal_insert_waits: crate::vim_textarea::insert_pending(&surface.vim_state),
        correction_in_flight: surface.correction_in_flight,
        correction_waits: app.input_bar_compile_rx.is_some(),
        no_overlay: matches!(app.overlay, OverlayState::None) && app.input_overlays.is_empty(),
        detail_focused: matches!(
            app.focused_pane(),
            Some(Pane::SessionDetail { session_id }) if *session_id == id
        ),
        notices: notices(app),
    }
}

async fn the_global_picker_over_a_session_detail_stops_what_it_ignores(standard: bool) {
    let (mut app, id) = detail_with_a_two_line_draft(standard);
    let before = behind_the_global_picker(&app, id);
    assert_eq!(
        (before.draft.as_str(), before.cursor),
        ("one\ntwo", (0, 1)),
        "the input bar holds a draft of two lines"
    );
    assert!(before.no_overlay && before.detail_focused && !before.correction_waits);

    for chord in [
        (KeyCode::Char('k'), CTRL),
        (KeyCode::Char('j'), CTRL),
        (KeyCode::Char('g'), CTRL),
        (KeyCode::Char('G'), CTRL_SHIFT),
        (KeyCode::Char('1'), ALT),
        (KeyCode::Char('x'), NONE),
    ] {
        press(&mut app, chord).await;
        assert_eq!(
            behind_the_global_picker(&app, id),
            before,
            "{}: the draft, the overlay state and the notices stay, and no correction starts",
            named(chord)
        );
        assert!(
            app.model_dropdown.open,
            "{}: the picker stays open",
            named(chord)
        );
    }

    press(&mut app, (KeyCode::Char('m'), CTRL)).await;
    assert!(!app.model_dropdown.open, "Ctrl-M closes the global picker");
    assert_eq!(
        behind_the_global_picker(&app, id),
        before,
        "Ctrl-M closes the picker and leaves the draft's lines"
    );
}

#[tokio::test]
async fn with_the_global_picker_open_over_a_draft_in_standard_editing_a_key_it_ignores_leaves_the_draft_and_ctrl_m_closes_the_picker()
 {
    the_global_picker_over_a_session_detail_stops_what_it_ignores(true).await;
}

#[tokio::test]
async fn with_the_global_picker_open_over_a_draft_in_vim_insert_mode_a_key_it_ignores_leaves_the_draft_and_ctrl_m_closes_the_picker()
 {
    the_global_picker_over_a_session_detail_stops_what_it_ignores(false).await;
}

#[tokio::test]
async fn plain_q_ctrl_q_and_esc_each_dismiss_the_global_picker_over_a_draft_and_leave_the_draft() {
    for standard in [false, true] {
        let (mut app, id) = detail_with_a_two_line_draft(standard);
        let before = behind_the_global_picker(&app, id);
        for chord in [
            (KeyCode::Char('q'), NONE),
            (KeyCode::Char('q'), CTRL),
            (KeyCode::Esc, NONE),
        ] {
            press(&mut app, chord).await;
            assert!(
                !app.model_dropdown.open,
                "{} dismisses the global picker (Standard editing: {standard})",
                named(chord)
            );
            assert_eq!(
                behind_the_global_picker(&app, id),
                before,
                "{} dismisses the picker and nothing else (Standard editing: {standard})",
                named(chord)
            );
            open_the_global_picker(&mut app);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Slot {
    Overlay,
    Stacked,
}

fn prompt(app: &App, slot: Slot) -> &OverlayState {
    match slot {
        Slot::Overlay => &app.overlay,
        Slot::Stacked => app.focused_input_overlay().expect("a stacked prompt"),
    }
}

fn blank_prompt_with_two_lines(slot: Slot, standard: bool) -> Box<App> {
    let mut app = Box::new(crate::app::app_test_helpers::with_session_list(1));
    app.prompt_processor = None;
    app.selected_provider = SessionProvider::Claude;
    app.selected_model = Some("claude-opus-5".to_string());
    app.selected_effort = None;
    crate::overlay::open_blank_popup(&mut app);
    if slot == Slot::Overlay {
        app.overlay = app.input_overlays.pop().expect("the Blank prompt");
    }
    set_editing(&mut app, standard);
    let overlay = match slot {
        Slot::Overlay => &mut app.overlay,
        Slot::Stacked => app.focused_input_overlay_mut().expect("a stacked prompt"),
    };
    let OverlayState::Prompt { surface, .. } = overlay else {
        panic!("a Blank prompt is open");
    };
    surface.textarea.insert_str("one\ntwo");
    surface
        .textarea
        .move_data_cursor(ratatui_textarea::CursorMove::Jump(0, 1));
    app
}

fn prompt_picker_open(app: &App, slot: Slot) -> bool {
    matches!(
        prompt(app, slot),
        OverlayState::Prompt { model_dropdown, .. } if model_dropdown.open
    )
}

#[derive(Debug, PartialEq)]
struct BehindThePromptPicker {
    text: String,
    cursor: (usize, usize),
    mode: PopupMode,
    literal_insert_waits: bool,
    correction_in_flight: bool,
    correction_waits: bool,
    settings_side: bool,
    settings_row: usize,
    sandbox: bool,
    effort: Option<String>,
    stacked_prompts: usize,
    notices: Vec<String>,
}

fn behind_the_prompt_picker(app: &App, slot: Slot) -> BehindThePromptPicker {
    let OverlayState::Prompt {
        surface,
        launch,
        sandbox_enabled,
        ..
    } = prompt(app, slot)
    else {
        panic!("the prompt is open");
    };
    BehindThePromptPicker {
        text: surface.content(),
        cursor: surface.textarea.cursor_pos(),
        mode: surface.mode,
        literal_insert_waits: crate::vim_textarea::insert_pending(&surface.vim_state),
        correction_in_flight: surface.correction_in_flight,
        correction_waits: app.prompt_compile_rx.is_some(),
        settings_side: launch.open,
        settings_row: launch.selected,
        sandbox: *sandbox_enabled,
        effort: app.selected_effort.clone(),
        stacked_prompts: app.input_overlays.len(),
        notices: notices(app),
    }
}

async fn open_the_prompts_picker_by_its_key(app: &mut App, slot: Slot) {
    press(app, (KeyCode::Char('m'), CTRL)).await;
    assert!(
        prompt_picker_open(app, slot),
        "Ctrl-M opens the Blank prompt's picker"
    );
}

async fn a_blank_prompts_open_picker_stops_what_it_ignores(slot: Slot, standard: bool) {
    let mut app = blank_prompt_with_two_lines(slot, standard);
    open_the_prompts_picker_by_its_key(&mut app, slot).await;
    let before = behind_the_prompt_picker(&app, slot);
    assert_eq!(
        (before.text.as_str(), before.cursor, before.settings_side),
        ("one\ntwo", (0, 1), false),
        "the prompt shows its text side with two lines"
    );

    for chord in [
        (KeyCode::Char('k'), CTRL),
        (KeyCode::Char('j'), CTRL),
        (KeyCode::Char('g'), CTRL),
        (KeyCode::Char('G'), CTRL_SHIFT),
        (KeyCode::Char('1'), ALT),
        (KeyCode::Char('x'), NONE),
    ] {
        press(&mut app, chord).await;
        assert_eq!(
            behind_the_prompt_picker(&app, slot),
            before,
            "{}: the prompt's text, side and notices stay, and no correction starts",
            named(chord)
        );
        assert!(
            prompt_picker_open(&app, slot),
            "{}: the picker stays open",
            named(chord)
        );
    }

    press(&mut app, (KeyCode::Char('m'), CTRL)).await;
    assert!(
        !prompt_picker_open(&app, slot),
        "Ctrl-M closes the prompt's picker"
    );
    assert_eq!(
        behind_the_prompt_picker(&app, slot),
        before,
        "Ctrl-M closes the picker and leaves the prompt's text"
    );

    press(&mut app, (KeyCode::Char('o'), CTRL)).await;
    press(&mut app, (KeyCode::Char('j'), NONE)).await;
    let effort_row = behind_the_prompt_picker(&app, slot);
    assert_eq!(
        (effort_row.settings_side, effort_row.settings_row),
        (true, 1),
        "Ctrl-O shows the settings side and j selects its second row, Effort"
    );
    open_the_prompts_picker_by_its_key(&mut app, slot).await;
    for chord in [
        (KeyCode::Char('j'), CTRL),
        (KeyCode::Char('j'), ALT),
        (KeyCode::Char('g'), CTRL),
        (KeyCode::Char('x'), NONE),
        (KeyCode::Char(' '), NONE),
        (KeyCode::Char('h'), NONE),
        (KeyCode::Char('l'), NONE),
        (KeyCode::Left, NONE),
        (KeyCode::Right, NONE),
    ] {
        press(&mut app, chord).await;
        assert_eq!(
            behind_the_prompt_picker(&app, slot),
            effort_row,
            "{} on the settings side: the selected row, the effort and the sandbox stay",
            named(chord)
        );
        assert!(
            prompt_picker_open(&app, slot),
            "{} on the settings side: the picker stays open",
            named(chord)
        );
    }

    press(&mut app, (KeyCode::Esc, NONE)).await;
    assert!(
        !prompt_picker_open(&app, slot),
        "Esc dismisses the prompt's picker"
    );
    assert_eq!(
        behind_the_prompt_picker(&app, slot),
        effort_row,
        "Esc dismisses the picker and keeps the settings side"
    );

    press(&mut app, (KeyCode::Char('k'), NONE)).await;
    let model_row = behind_the_prompt_picker(&app, slot);
    assert_eq!(
        (model_row.settings_side, model_row.settings_row),
        (true, 0),
        "k selects the first row, Model"
    );
    open_the_prompts_picker_by_its_key(&mut app, slot).await;
    press(&mut app, (KeyCode::Char(' '), NONE)).await;
    assert!(
        !prompt_picker_open(&app, slot),
        "plain Space on the settings side's Model row closes the picker"
    );
    assert_eq!(
        behind_the_prompt_picker(&app, slot),
        model_row,
        "Space on the Model row closes the picker only"
    );

    open_the_prompts_picker_by_its_key(&mut app, slot).await;
    press(&mut app, (KeyCode::Char('?'), NONE)).await;
    assert!(
        matches!(app.overlay, OverlayState::KeybindingsHelp { .. }),
        "? on the settings side still opens help with the picker open"
    );
}

#[tokio::test]
async fn a_blank_prompt_in_the_overlay_slot_in_vim_insert_mode_keeps_its_text_and_settings_behind_its_open_picker()
 {
    a_blank_prompts_open_picker_stops_what_it_ignores(Slot::Overlay, false).await;
}

#[tokio::test]
async fn a_blank_prompt_in_the_overlay_slot_in_standard_editing_keeps_its_text_and_settings_behind_its_open_picker()
 {
    a_blank_prompts_open_picker_stops_what_it_ignores(Slot::Overlay, true).await;
}

#[tokio::test]
async fn a_stacked_blank_prompt_in_vim_insert_mode_keeps_its_text_and_settings_behind_its_open_picker()
 {
    a_blank_prompts_open_picker_stops_what_it_ignores(Slot::Stacked, false).await;
}

#[tokio::test]
async fn a_stacked_blank_prompt_in_standard_editing_keeps_its_text_and_settings_behind_its_open_picker()
 {
    a_blank_prompts_open_picker_stops_what_it_ignores(Slot::Stacked, true).await;
}

async fn plain_q_ctrl_q_and_esc_each_dismiss_a_prompts_picker(slot: Slot) {
    let mut app = blank_prompt_with_two_lines(slot, false);
    open_the_prompts_picker_by_its_key(&mut app, slot).await;
    let before = behind_the_prompt_picker(&app, slot);
    for chord in [
        (KeyCode::Char('q'), NONE),
        (KeyCode::Char('q'), CTRL),
        (KeyCode::Esc, NONE),
    ] {
        press(&mut app, chord).await;
        assert!(
            !prompt_picker_open(&app, slot),
            "{} dismisses the prompt's picker",
            named(chord)
        );
        assert_eq!(
            behind_the_prompt_picker(&app, slot),
            before,
            "{} dismisses the picker and leaves the prompt open with its text",
            named(chord)
        );
        open_the_prompts_picker_by_its_key(&mut app, slot).await;
    }
}

#[tokio::test]
async fn plain_q_ctrl_q_and_esc_each_dismiss_the_picker_of_a_blank_prompt_in_the_overlay_slot_and_leave_the_prompt()
 {
    plain_q_ctrl_q_and_esc_each_dismiss_a_prompts_picker(Slot::Overlay).await;
}

#[tokio::test]
async fn plain_q_ctrl_q_and_esc_each_dismiss_the_picker_of_a_stacked_blank_prompt_and_leave_the_prompt()
 {
    plain_q_ctrl_q_and_esc_each_dismiss_a_prompts_picker(Slot::Stacked).await;
}
