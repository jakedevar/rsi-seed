//! In a Settings pane and on a prompt's settings side a character with
//! Control or Alt held is not that character's command (#1380).
//!
//! The Settings tests drive `event::step_once` over a focused Settings pane,
//! or call `settings_keys::handle_settings_key` where the name says "by a
//! direct call". The prompt tests drive `event::step_once` over a Blank
//! prompt whose settings side was opened by Ctrl-O.

use crate::app::App;
use crate::event::step_once;
use crate::modalkit_types::LcAction;
use crate::settings::CustomProviderEntry;
use crate::settings_keys::handle_settings_key;
use crate::settings_registry::SettingsSection;
use crate::types::{OverlayState, Pane, PopupMode, SettingsFocus};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use rsi_common::types::SessionProvider;
use rsi_tui_base::textarea_cursor::CursorPos;
use uuid::Uuid;

const NONE: KeyModifiers = KeyModifiers::NONE;
const CTRL: KeyModifiers = KeyModifiers::CONTROL;
const ALT: KeyModifiers = KeyModifiers::ALT;
const CTRL_SHIFT: KeyModifiers = KeyModifiers::CONTROL.union(KeyModifiers::SHIFT);
const ALT_SHIFT: KeyModifiers = KeyModifiers::ALT.union(KeyModifiers::SHIFT);
const CTRL_ALT: KeyModifiers = KeyModifiers::CONTROL.union(KeyModifiers::ALT);

type Chord = (KeyCode, KeyModifiers);

async fn press(app: &mut App, chord: Chord) {
    step_once(app, KeyEvent::new(chord.0, chord.1)).await;
}

fn named(chord: Chord) -> String {
    format!("{:?} with {:?}", chord.0, chord.1)
}

fn notices(app: &App) -> Vec<String> {
    app.notifications
        .iter()
        .map(|notice| notice.message.clone())
        .collect()
}

fn show_settings_in_the_focused_pane(app: &mut App) {
    let focused = app.active_tab().focused_pane;
    *app.active_tab_mut()
        .layout
        .find_pane_mut(focused)
        .expect("focused pane") = Pane::Settings;
}

fn settings_pane() -> Box<App> {
    let mut app = Box::new(crate::app::app_test_helpers::with_session_list(0));
    show_settings_in_the_focused_pane(&mut app);
    app
}

fn on_rows_of(app: &mut App, section: SettingsSection, row: usize) {
    app.settings_state.focus = SettingsFocus::Items;
    app.settings_state.section = section;
    app.settings_state.selected_index = row;
}

fn stage_one_edit_on_the_first_screen_row(app: &mut App) {
    on_rows_of(app, SettingsSection::Screen, 0);
    assert!(handle_settings_key(
        app,
        KeyEvent::new(KeyCode::Char(' '), NONE)
    ));
    assert_eq!(
        crate::settings_staging::pending_count(app),
        1,
        "one edit is staged by a direct call, so a close would discard it and an apply would write it"
    );
}

#[derive(Debug, PartialEq)]
struct SettingsPaneState {
    settings_focused: bool,
    settings_state: String,
    user_settings: String,
    staged_edits: usize,
    queued_actions: String,
    notices: Vec<String>,
    no_overlay: bool,
    global_picker_open: bool,
    panes: usize,
}

fn settings_pane_state(app: &App) -> SettingsPaneState {
    SettingsPaneState {
        settings_focused: matches!(app.focused_pane(), Some(Pane::Settings)),
        settings_state: format!("{:?}", app.settings_state),
        user_settings: serde_json::to_string(&app.settings).expect("the settings serialize"),
        staged_edits: crate::settings_staging::pending_count(app),
        queued_actions: format!("{:?}", app.pending_lc_actions),
        notices: notices(app),
        no_overlay: matches!(app.overlay, OverlayState::None) && app.input_overlays.is_empty(),
        global_picker_open: app.model_dropdown.open,
        panes: app.active_tab().layout.leaf_ids().len(),
    }
}

#[tokio::test]
async fn in_a_settings_pane_alt_q_alt_w_ctrl_w_and_alt_h_change_nothing_and_plain_q_then_closes_settings_and_names_the_discarded_change()
 {
    let mut app = settings_pane();
    stage_one_edit_on_the_first_screen_row(&mut app);
    let before = settings_pane_state(&app);
    assert!(before.settings_focused && before.staged_edits == 1);

    for chord in [
        (KeyCode::Char('q'), ALT),
        (KeyCode::Char('w'), ALT),
        (KeyCode::Char('w'), CTRL),
        (KeyCode::Char('h'), ALT),
    ] {
        press(&mut app, chord).await;
        assert_eq!(
            settings_pane_state(&app),
            before,
            "{}: Settings stays focused on its row with its edit staged, nothing applied, no notice",
            named(chord)
        );
    }

    press(&mut app, (KeyCode::Char('q'), NONE)).await;
    assert!(
        !matches!(app.focused_pane(), Some(Pane::Settings)),
        "plain q closes Settings"
    );
    assert!(
        notices(&app)
            .iter()
            .any(|notice| notice == "Discarded 1 pending settings change"),
        "the close names the one discarded change: {:?}",
        notices(&app)
    );
}

#[tokio::test]
async fn in_a_settings_pane_exactly_ctrl_q_closes_settings_as_plain_q_does_and_alt_q_ctrl_alt_q_and_ctrl_shift_q_do_not()
 {
    let mut app = settings_pane();
    stage_one_edit_on_the_first_screen_row(&mut app);
    let before = settings_pane_state(&app);
    assert!(before.settings_focused && before.staged_edits == 1);

    for chord in [
        (KeyCode::Char('q'), ALT),
        (KeyCode::Char('q'), CTRL_ALT),
        (KeyCode::Char('q'), CTRL_SHIFT),
        (KeyCode::Char('Q'), CTRL_SHIFT),
    ] {
        press(&mut app, chord).await;
        assert_eq!(
            settings_pane_state(&app),
            before,
            "{} is not the close chord: Settings stays focused with its edit staged",
            named(chord)
        );
    }

    press(&mut app, (KeyCode::Char('q'), CTRL)).await;
    assert!(
        !matches!(app.focused_pane(), Some(Pane::Settings)),
        "exactly Ctrl-Q closes Settings"
    );
    assert_eq!(
        crate::settings_staging::pending_count(&app),
        0,
        "the staged change is discarded, as plain q discards it"
    );
    assert!(
        notices(&app)
            .iter()
            .any(|notice| notice == "Discarded 1 pending settings change"),
        "the close names the one discarded change: {:?}",
        notices(&app)
    );
}

fn one_custom_provider() -> CustomProviderEntry {
    CustomProviderEntry {
        id: Uuid::new_v4(),
        name: "Custom".to_string(),
        base_url: "https://custom.example/v1".to_string(),
        api_key_set: true,
        api_key_fingerprint: None,
        disable_deferred_tool_loading: false,
        default_model: "custom-model".to_string(),
    }
}

#[tokio::test]
async fn on_the_api_providers_rows_ctrl_d_and_alt_d_leave_the_custom_provider_and_reach_no_delete_and_plain_d_reaches_it()
 {
    let mut app = settings_pane();
    let provider = one_custom_provider();
    app.settings.custom_providers = vec![provider.clone()];
    on_rows_of(&mut app, SettingsSection::ApiProviders, 0);
    let notices_before = notices(&app);

    for chord in [(KeyCode::Char('d'), CTRL), (KeyCode::Char('d'), ALT)] {
        press(&mut app, chord).await;
        assert_eq!(
            app.settings
                .custom_providers
                .iter()
                .map(|entry| entry.id)
                .collect::<Vec<_>>(),
            vec![provider.id],
            "{}: the custom provider is still in the list",
            named(chord)
        );
        assert!(
            app.pending_lc_actions.is_empty() && notices(&app) == notices_before,
            "{}: no delete was queued, and none was dispatched and refused: {:?}",
            named(chord),
            notices(&app)
        );
        assert!(
            matches!(app.focused_pane(), Some(Pane::Settings))
                && app.settings_state.section == SettingsSection::ApiProviders
                && app.settings_state.focus == SettingsFocus::Items,
            "{}: Settings stays on the API Providers rows",
            named(chord)
        );
    }

    app.settings_state.selected_index = 0;
    assert!(
        handle_settings_key(&mut app, KeyEvent::new(KeyCode::Char('d'), NONE)),
        "plain d by a direct call is the provider's delete key"
    );
    assert_eq!(
        app.pending_lc_actions,
        vec![LcAction::DeleteCustomProvider { id: provider.id }],
        "plain d queues the delete of the selected provider"
    );
    app.pending_lc_actions.clear();

    press(&mut app, (KeyCode::Char('d'), NONE)).await;
    assert!(
        notices(&app).len() > notices_before.len(),
        "plain d through the key step reaches the delete, which answers with a notice where no daemon is connected"
    );
}

fn skills_listing_of_one_skill(app: &mut App) {
    let listing: rsi_common::input_assets::ListSkillsResponseV1 =
        serde_json::from_value(serde_json::json!({
            "skills_dir": "/home/op/.claude/skills",
            "skills": [{
                "name": "alpha", "enabled": true, "description": null, "has_skill_md": true
            }],
            "truncated": false,
            "skipped_outside_root": 0
        }))
        .expect("a skills listing");
    app.set_user_skills(&listing);
}

struct ArmRow {
    character: char,
    section: SettingsSection,
    focus: SettingsFocus,
    row: usize,
    query: &'static str,
}

const fn arm(character: char, section: SettingsSection) -> ArmRow {
    ArmRow {
        character,
        section,
        focus: SettingsFocus::Items,
        row: 0,
        query: "",
    }
}

fn every_character_with_an_arm_in_the_main_match() -> Vec<ArmRow> {
    use SettingsSection::{
        ApiProviders, ClaudeSkills, McpServers, ProviderKeys, Screen, SessionList,
    };
    vec![
        arm('h', Screen),
        ArmRow {
            focus: SettingsFocus::Categories,
            ..arm('l', Screen)
        },
        arm('l', Screen),
        arm(' ', Screen),
        arm('-', Screen),
        arm('+', Screen),
        arm('w', Screen),
        arm('a', ApiProviders),
        arm('d', ApiProviders),
        arm('J', SessionList),
        arm('K', SessionList),
        arm('e', ClaudeSkills),
        arm('s', ProviderKeys),
        arm('r', ProviderKeys),
        arm('c', ProviderKeys),
        arm('i', ProviderKeys),
        arm('R', ProviderKeys),
        ArmRow {
            row: 1,
            ..arm('t', McpServers)
        },
        ArmRow {
            row: 2,
            ..arm('v', McpServers)
        },
        ArmRow {
            row: 1,
            ..arm('x', McpServers)
        },
        arm('X', McpServers),
        arm('Z', McpServers),
        arm('/', Screen),
        ArmRow {
            query: "theme",
            ..arm('n', Screen)
        },
        ArmRow {
            query: "theme",
            ..arm('N', Screen)
        },
        arm(']', Screen),
        arm('[', Screen),
        arm('>', Screen),
        arm('<', Screen),
        arm('=', Screen),
        arm('q', Screen),
    ]
}

fn stand_on(app: &mut App, row: &ArmRow) {
    show_settings_in_the_focused_pane(app);
    app.overlay = OverlayState::None;
    app.pending_lc_actions.clear();
    app.settings_state.model_dropdown.close();
    app.settings_state.active_dropdown_item = None;
    app.settings_state.query_active = false;
    app.settings_state.query = row.query.to_string();
    app.settings_state.focus = row.focus;
    app.settings_state.section = row.section;
    app.settings_state.selected_index = row.row;
}

/// The chords of `character` the table presses. Exactly Control with `q` is
/// left out: it is Settings' own close chord and has its own test.
fn chords_of(character: char) -> Vec<KeyModifiers> {
    [CTRL, ALT, CTRL_SHIFT, ALT_SHIFT, CTRL_ALT]
        .into_iter()
        .filter(|modifiers| !(character == 'q' && *modifiers == CTRL))
        .collect()
}

#[test]
fn by_a_direct_call_every_character_of_the_settings_main_match_answers_false_and_changes_nothing_with_control_or_alt_held_and_true_when_plain()
 {
    let mut app =
        Box::new(crate::mcp_server_rows::fixtures::app_with_one_server_and_two_discovered());
    app.last_terminal_size = (100, 30);
    app.settings.custom_providers = vec![one_custom_provider()];
    skills_listing_of_one_skill(&mut app);
    let rows = every_character_with_an_arm_in_the_main_match();

    for row in &rows {
        stand_on(&mut app, row);
        let before = settings_pane_state(&app);
        for modifiers in chords_of(row.character) {
            let chord = (KeyCode::Char(row.character), modifiers);
            assert!(
                !handle_settings_key(&mut app, KeyEvent::new(chord.0, chord.1)),
                "{} in {:?} with the focus on {:?}: Settings does not take the chord",
                named(chord),
                row.section,
                row.focus
            );
            assert_eq!(
                settings_pane_state(&app),
                before,
                "{} in {:?} with the focus on {:?}: nothing the plain key's arm changes has changed",
                named(chord),
                row.section,
                row.focus
            );
        }
    }

    for row in &rows {
        stand_on(&mut app, row);
        assert!(
            handle_settings_key(&mut app, KeyEvent::new(KeyCode::Char(row.character), NONE)),
            "plain {:?} in {:?} with the focus on {:?} is still a Settings key",
            row.character,
            row.section,
            row.focus
        );
    }
    assert!(
        !matches!(app.focused_pane(), Some(Pane::Settings)),
        "the last plain key of the table, q, closed Settings"
    );
}

#[tokio::test]
async fn in_vim_editing_a_chord_of_a_character_types_nothing_into_the_settings_search_line_and_the_line_stays_open()
 {
    let mut app = settings_pane();
    on_rows_of(&mut app, SettingsSection::Screen, 0);
    press(&mut app, (KeyCode::Char('/'), NONE)).await;
    assert!(
        app.settings_state.query_active,
        "the search line is opened by its key, /"
    );
    press(&mut app, (KeyCode::Char('a'), NONE)).await;
    press(&mut app, (KeyCode::Char('b'), NONE)).await;
    assert_eq!(app.settings_state.query, "ab");
    let notices_before = notices(&app);

    for chord in [(KeyCode::Char('u'), CTRL), (KeyCode::Char('x'), ALT)] {
        press(&mut app, chord).await;
        assert_eq!(
            app.settings_state.query,
            "ab",
            "{} types nothing into the query",
            named(chord)
        );
        assert!(
            app.settings_state.query_active && matches!(app.focused_pane(), Some(Pane::Settings)),
            "{}: the search line is still open in the focused Settings pane",
            named(chord)
        );
        assert!(
            notices(&app) == notices_before && app.pending_lc_actions.is_empty(),
            "{}: the chord raises no notice and queues nothing",
            named(chord)
        );
    }

    press(&mut app, (KeyCode::Backspace, NONE)).await;
    assert_eq!(
        app.settings_state.query, "a",
        "Backspace still deletes the last character"
    );
    press(&mut app, (KeyCode::Char('c'), NONE)).await;
    assert_eq!(
        app.settings_state.query, "ac",
        "a plain character is still typed"
    );
}

#[tokio::test]
async fn in_standard_editing_ctrl_a_still_selects_the_settings_query_and_alt_x_types_nothing() {
    let mut app = settings_pane();
    crate::settings::DaemonFeatureEntry::update_from_json(
        &mut app.daemon_features,
        &serde_json::json!({ "editing_mode": "standard" }),
    );
    assert!(app.standard_editing(), "Standard editing is on");
    app.sync_standard_surfaces();
    on_rows_of(&mut app, SettingsSection::Screen, 0);
    app.settings_state.query_active = true;
    press(&mut app, (KeyCode::Char('a'), NONE)).await;
    press(&mut app, (KeyCode::Char('b'), NONE)).await;
    assert_eq!(
        app.settings_state.query, "ab",
        "the search line, set open by the test, takes plain characters"
    );

    press(&mut app, (KeyCode::Char('x'), ALT)).await;
    assert_eq!(
        app.settings_state.query, "ab",
        "Alt-x, which the field editor ignores, types nothing"
    );
    assert!(app.settings_state.query_active);

    press(&mut app, (KeyCode::Char('a'), CTRL)).await;
    assert_eq!(app.settings_state.query, "ab", "Ctrl-A changes no text");
    press(&mut app, (KeyCode::Char('c'), NONE)).await;
    assert_eq!(
        app.settings_state.query, "c",
        "Ctrl-A, which the field editor takes, selected the whole query: the next character replaced it"
    );
    assert!(app.settings_state.query_active);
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

fn blank_prompt_with_two_lines(slot: Slot) -> Box<App> {
    let mut app = Box::new(crate::app::app_test_helpers::with_session_list(1));
    app.prompt_processor = None;
    app.selected_provider = SessionProvider::Claude;
    app.selected_model = Some("claude-opus-5".to_string());
    app.selected_effort = None;
    crate::overlay::open_blank_popup(&mut app);
    if slot == Slot::Overlay {
        app.overlay = app.input_overlays.pop().expect("the Blank prompt");
    }
    app.sync_standard_surfaces();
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

#[derive(Debug, Clone, PartialEq)]
struct SettingsSide {
    text: String,
    cursor: (usize, usize),
    mode: PopupMode,
    settings_side: bool,
    settings_row: usize,
    sandbox: bool,
    effort: Option<String>,
    picker_open: bool,
    prompt_open: bool,
    stacked_prompts: usize,
    notices: Vec<String>,
}

fn settings_side(app: &App, slot: Slot) -> SettingsSide {
    let OverlayState::Prompt {
        surface,
        launch,
        sandbox_enabled,
        model_dropdown,
        ..
    } = prompt(app, slot)
    else {
        panic!("the prompt is open");
    };
    SettingsSide {
        text: surface.content(),
        cursor: surface.textarea.cursor_pos(),
        mode: surface.mode,
        settings_side: launch.open,
        settings_row: launch.selected,
        sandbox: *sandbox_enabled,
        effort: app.selected_effort.clone(),
        picker_open: model_dropdown.open,
        prompt_open: true,
        stacked_prompts: app.input_overlays.len(),
        notices: notices(app),
    }
}

const SETTINGS_SIDE_CHORDS: [Chord; 9] = [
    (KeyCode::Char('j'), CTRL),
    (KeyCode::Char('j'), ALT),
    (KeyCode::Char('k'), ALT),
    (KeyCode::Char('g'), ALT),
    (KeyCode::Char('G'), ALT),
    (KeyCode::Char('h'), ALT),
    (KeyCode::Char('l'), ALT),
    (KeyCode::Char(' '), CTRL),
    (KeyCode::Char(' '), ALT),
];

async fn assert_the_chords_change_nothing_on_the_settings_side(
    app: &mut App,
    slot: Slot,
    row_name: &str,
) {
    let before = settings_side(app, slot);
    for chord in SETTINGS_SIDE_CHORDS {
        press(app, chord).await;
        assert_eq!(
            settings_side(app, slot),
            before,
            "{} on the {row_name} row of the settings side: the selected row, the effort, the sandbox flag, the picker and the prompt's text stand",
            named(chord)
        );
    }
}

async fn on_a_blank_prompts_settings_side_a_chord_of_a_character_changes_nothing(slot: Slot) {
    let mut app = blank_prompt_with_two_lines(slot);
    press(&mut app, (KeyCode::Char('o'), CTRL)).await;
    let model_row = settings_side(&app, slot);
    assert_eq!(
        (
            model_row.text.as_str(),
            model_row.settings_side,
            model_row.settings_row,
            model_row.picker_open
        ),
        ("one\ntwo", true, 0, false),
        "Ctrl-O shows the settings side on its first row, Model, with the picker closed"
    );
    assert_the_chords_change_nothing_on_the_settings_side(&mut app, slot, "Model").await;

    press(&mut app, (KeyCode::Char('j'), NONE)).await;
    let effort_row = settings_side(&app, slot);
    assert_eq!(
        effort_row,
        SettingsSide {
            settings_row: 1,
            ..model_row
        },
        "plain j still moves the selection, to the second row, Effort"
    );
    assert_the_chords_change_nothing_on_the_settings_side(&mut app, slot, "Effort").await;

    press(&mut app, (KeyCode::Char('l'), NONE)).await;
    let stepped = settings_side(&app, slot);
    assert_ne!(
        stepped.effort, effort_row.effort,
        "plain l still steps the effort"
    );
    assert_eq!(
        stepped,
        SettingsSide {
            effort: stepped.effort.clone(),
            ..effort_row
        },
        "plain l steps the effort only"
    );

    press(&mut app, (KeyCode::Esc, NONE)).await;
    assert_eq!(
        settings_side(&app, slot),
        SettingsSide {
            settings_side: false,
            ..stepped.clone()
        },
        "Esc leaves the settings side and keeps the prompt and its text"
    );
    press(&mut app, (KeyCode::Char('o'), CTRL)).await;
    assert!(
        settings_side(&app, slot).settings_side,
        "Ctrl-O shows the settings side again"
    );
    press(&mut app, (KeyCode::Char('q'), CTRL)).await;
    assert!(
        matches!(app.overlay, OverlayState::None) && app.input_overlays.is_empty(),
        "Ctrl-Q on the settings side closes the prompt"
    );
}

#[tokio::test]
async fn on_the_settings_side_of_a_blank_prompt_in_the_overlay_slot_a_chord_of_a_character_changes_nothing_and_the_plain_keys_still_act()
 {
    on_a_blank_prompts_settings_side_a_chord_of_a_character_changes_nothing(Slot::Overlay).await;
}

#[tokio::test]
async fn on_the_settings_side_of_a_stacked_blank_prompt_a_chord_of_a_character_changes_nothing_and_the_plain_keys_still_act()
 {
    on_a_blank_prompts_settings_side_a_chord_of_a_character_changes_nothing(Slot::Stacked).await;
}

fn window_state(app: &App, pending: bool, prefix: Option<char>, leaves: usize) {
    assert_eq!(
        (app.vim_machine_pending, app.vim_machine_prefix),
        (pending, prefix)
    );
    assert_eq!(app.active_tab().layout.leaf_ids().len(), leaves);
    assert_eq!(
        app.active_tab().focused_pane,
        app.active_tab().layout.leaf_ids()[0]
    );
    assert!(!app.any_overlay_active() && !app.quit);
}

async fn one_list_leaf(open_settings: bool) -> Box<App> {
    let mut app = Box::new(crate::app::app_test_helpers::with_session_list(1));
    app.poll.connected = true;
    app.poll.authoritative_config_ready = true;
    assert!(!app.standard_editing());
    assert!(matches!(app.focused_pane(), Some(Pane::SessionList { .. })));
    window_state(&app, false, None, 1);
    if open_settings {
        press(&mut app, (KeyCode::Char(' '), NONE)).await;
        window_state(&app, true, Some(' '), 1);
        press(&mut app, (KeyCode::Char(','), NONE)).await;
        window_state(&app, false, None, 1);
        assert!(matches!(app.focused_pane(), Some(Pane::Settings)));
        assert_eq!(app.settings_state.focus, SettingsFocus::Categories);
        assert!(!app.settings_state.query_active && !app.settings_state.model_dropdown.open);
    }
    app
}

#[tokio::test]
async fn closing_settings_cancels_ctrl_w_before_v_on_the_restored_list() {
    for (prefix, close) in [
        (false, Some((KeyCode::Char('q'), NONE))),
        (true, Some((KeyCode::Char('q'), NONE))),
        (true, Some((KeyCode::Esc, NONE))),
        (true, Some((KeyCode::Char('q'), CTRL))),
        (true, None),
    ] {
        let mut app = one_list_leaf(true).await;
        let id = app.filtered_session_order[0];
        if prefix {
            press(&mut app, (KeyCode::Char('w'), CTRL)).await;
            window_state(&app, true, None, 1);
            assert!(matches!(app.focused_pane(), Some(Pane::Settings)));
        }
        if let Some(key) = close {
            press(&mut app, key).await;
        } else {
            crate::settings_keys::close_settings(&mut app);
        }
        let restored = |app: &App| {
            window_state(app, false, None, 1);
            assert!(app.pre_settings_pane.is_none());
            assert!(
                matches!(app.focused_pane(), Some(Pane::SessionList {
                selected_index: 0, selected_session: Some(selected), ..
            }) if *selected == id),
                "close {close:?} restores the selected row"
            );
        };
        restored(&app);
        press(&mut app, (KeyCode::Char('v'), NONE)).await;
        restored(&app);
    }
}

#[tokio::test]
async fn uninterrupted_ctrl_w_v_splits_the_list_or_settings_vertically() {
    use crate::types::{SplitDirection, SplitNode};
    for settings in [false, true] {
        let mut app = one_list_leaf(settings).await;
        press(&mut app, (KeyCode::Char('w'), CTRL)).await;
        window_state(&app, true, None, 1);
        press(&mut app, (KeyCode::Char('v'), NONE)).await;
        window_state(&app, false, None, 2);
        assert!(matches!(
            app.active_tab().layout,
            SplitNode::Split {
                direction: SplitDirection::Vertical,
                ..
            }
        ));
        assert_eq!(matches!(app.focused_pane(), Some(Pane::Settings)), settings);
    }
}

#[tokio::test]
async fn settings_search_owns_ctrl_w_and_esc_without_closing_the_pane() {
    let mut app = one_list_leaf(true).await;
    press(&mut app, (KeyCode::Char('/'), NONE)).await;
    window_state(&app, false, None, 1);
    assert!(!app.settings_state.query_active, "search needs Items focus");
    press(&mut app, (KeyCode::Enter, NONE)).await;
    window_state(&app, false, None, 1);
    assert_eq!(app.settings_state.focus, SettingsFocus::Items);
    for c in ['/', 'x'] {
        press(&mut app, (KeyCode::Char(c), NONE)).await;
        window_state(&app, false, None, 1);
        assert!(app.settings_state.query_active);
    }
    press(&mut app, (KeyCode::Char('w'), CTRL)).await;
    window_state(&app, false, None, 1);
    assert!(app.settings_state.query_active);
    assert_eq!(app.settings_state.query, "x");
    press(&mut app, (KeyCode::Esc, NONE)).await;
    window_state(&app, false, None, 1);
    assert!(!app.settings_state.query_active);
    assert!(matches!(app.focused_pane(), Some(Pane::Settings)));
    press(&mut app, (KeyCode::Esc, NONE)).await;
    window_state(&app, false, None, 1);
    assert!(matches!(app.focused_pane(), Some(Pane::SessionList { .. })));
}
