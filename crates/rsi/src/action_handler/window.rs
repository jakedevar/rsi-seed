//! Window / layout action handlers.
//!
//! Covers: pane splits, tab navigation, input bar focus, settings,
//! session-in-new-tab, navigate-right, and quit.

use crate::app::App;
use crate::modalkit_types::LcAction;
use crate::types::Pane;

pub(super) fn dispatch(app: &mut App, action: LcAction) {
    match action {
        LcAction::OpenSessionInNewTab => {
            if let Some(session_id) = app.selected_session_id() {
                app.open_session_in_new_tab(session_id);
            }
        }

        LcAction::NavigateRight => {
            if let Some(Pane::SessionList {
                selected_session: Some(_),
                ..
            }) = app.focused_pane().cloned()
            {
                app.enter_session();
            }
        }

        LcAction::NextTab => {
            app.next_tab();
        }

        LcAction::PrevTab => {
            app.prev_tab();
        }

        LcAction::EnterInputBarInsert(style) => match app.focused_pane().cloned() {
            Some(Pane::SessionDetail { session_id }) => {
                crate::input_bar::enter_insert_mode(app, session_id, style);
            }
            Some(Pane::SessionList {
                selected_session, ..
            }) => {
                // Prefer the selected session in the list; fall back to last viewed.
                let target = selected_session.or(app.last_viewed_session);
                if let Some(session_id) = target {
                    app.open_session_in_current_pane(session_id);
                    crate::input_bar::enter_insert_mode(app, session_id, style);
                } else {
                    app.notify("No session selected (use j/k to select)");
                }
            }
            Some(Pane::Settings) | Some(Pane::PromptCreator) | Some(Pane::Issues(_)) | None => {}
        },

        LcAction::EnterSessionNormalMode => match app.focused_pane().cloned() {
            Some(Pane::SessionDetail { .. }) => {
                // Already in session detail, stay in normal mode
            }
            Some(Pane::SessionList {
                selected_session: Some(_),
                ..
            }) => {
                app.enter_session();
            }
            Some(Pane::SessionList {
                selected_session: None,
                ..
            }) => {
                app.notify("No session selected (use j/k to select)");
            }
            Some(Pane::Settings) | Some(Pane::PromptCreator) | Some(Pane::Issues(_)) | None => {}
        },

        LcAction::OpenSettings => {
            let tab = &mut app.tabs[app.active_tab];
            let focused = tab.focused_pane;
            if let Some(pane) = tab.layout.find_pane_mut(focused) {
                if matches!(pane, Pane::Settings) {
                    crate::settings_keys::close_settings(app);
                } else {
                    app.pre_settings_pane = Some(pane.clone());
                    *pane = Pane::Settings;
                    crate::settings_keys::reopen_settings(app);
                }
            }
        }

        LcAction::OpenSettingsAt(section) => {
            let tab = &mut app.tabs[app.active_tab];
            let focused = tab.focused_pane;
            if let Some(pane) = tab.layout.find_pane_mut(focused) {
                if !matches!(pane, Pane::Settings) {
                    app.pre_settings_pane = Some(pane.clone());
                    *pane = Pane::Settings;
                }
            }
            // Land in Items focus on the requested section so the user can
            // immediately use `a / Enter / d / e` chords.
            app.settings_state.clear_transient();
            crate::settings_keys::enter_remembered_settings_section(app, section);
        }

        LcAction::OpenPromptCreator => {
            if app.second_prompt_creator_would_drop_unsaved_prompt() {
                app.notify(
                    "Unsaved prompt in the prompt creator: save it (Ctrl-S) or close it without saving (Ctrl-Q) first",
                );
                return;
            }
            let unsaved_prompt_is_shown_again =
                app.opening_the_prompt_creator_shows_an_unsaved_prompt_again();
            let tab = &mut app.tabs[app.active_tab];
            let focused = tab.focused_pane;
            if tab.layout.find_pane(focused).is_none() {
                return;
            }
            if let Some(pane) = tab.layout.find_pane_mut(focused) {
                if matches!(pane, Pane::PromptCreator) {
                    crate::prompt_creator_keys::close_prompt_creator(app);
                } else {
                    app.pre_prompt_creator_pane = Some(pane.clone());
                    *pane = Pane::PromptCreator;
                    // The prompt list loads asynchronously right after this
                    // dispatch (`dispatch_lc_action`).
                    app.prompt_creator_state.editing = unsaved_prompt_is_shown_again;
                    app.prompt_creator_viewer = app
                        .prompt_creator_viewer
                        .take()
                        .filter(|_| unsaved_prompt_is_shown_again);
                    // Initialize model dropdown
                    let models = crate::app::models_for_provider(app.selected_provider.clone());
                    app.prompt_creator_state.model_dropdown =
                        Some(crate::types::ModelDropdownState::closed(
                            app.selected_provider.clone(),
                            models,
                            app.selected_model.as_deref(),
                        ));
                }
            }
            if unsaved_prompt_is_shown_again {
                app.notify(
                    "Unsaved prompt shown again: save it (Ctrl-S) or close it without saving (Ctrl-Q)",
                );
            }
        }

        LcAction::CloseFocusedPane => {
            app.close_focused_pane();
        }

        LcAction::Quit => {
            app.quit = true;
        }

        LcAction::GrowSidebar => {
            let term_width = crate::ui::terminal_width_for_layout(app);
            let tab = &mut app.tabs[app.active_tab];
            if tab.session_list_width_pct == 0 {
                tab.session_list_width_pct = legacy_sidebar_pct(tab, term_width);
            }
            // Cap at the render clamp's ceiling (not a higher off-screen value)
            // so a reversed drag moves the divider on the very next keypress.
            tab.session_list_width_pct =
                (tab.session_list_width_pct + 3).min(crate::ui::SIDEBAR_MAX_PCT);
            app.pane_switch_clear = true;
        }

        LcAction::ShrinkSidebar => {
            let term_width = crate::ui::terminal_width_for_layout(app);
            let tab = &mut app.tabs[app.active_tab];

            if tab.session_list_width_pct == 0 {
                tab.session_list_width_pct = legacy_sidebar_pct(tab, term_width);
            }

            // Reduce by 3 percentage points, floored at the render clamp's lower
            // bound — mirrors the grow ceiling above so the stored width always
            // equals what's on screen and the divider tracks every keypress.
            tab.session_list_width_pct = tab
                .session_list_width_pct
                .saturating_sub(3)
                .max(crate::ui::SIDEBAR_MIN_PCT);
            app.pane_switch_clear = true;
        }

        _ => unreachable!("window::dispatch called with non-window action"),
    }
}

fn legacy_sidebar_pct(tab: &crate::types::Tab, term_width: u16) -> u16 {
    let term_width = term_width.max(1);
    let effective_x_off = crate::ui::effective_layout_x_offset(tab);
    let centering = if term_width > 80 {
        (term_width - 80) / 2
    } else {
        0
    };
    let current_sidebar_cols = centering + effective_x_off;
    let raw_pct = ((current_sidebar_cols as u32 * 100) / term_width as u32) as u16;
    // Clamp the seeded width into the same range the renderer honors, so the
    // very first grow/shrink can never start from an off-screen (>ceiling)
    // value that would swallow a reversing keypress.
    raw_pct.clamp(crate::ui::SIDEBAR_MIN_PCT, crate::ui::SIDEBAR_MAX_PCT)
}

/// Check whether the session list sidebar should auto-expand after navigation.
///
/// When the sidebar is in percentage-based mode at ≤20 % of the viewport and the
/// right edge of the sidebar area exceeds the viewport right edge, expand by 10 %
/// of the viewport width (up to a maximum of 50 %).
pub(crate) fn maybe_auto_expand_session_list(app: &mut App) {
    let tab = &app.tabs[app.active_tab];

    // Only active in percentage mode, and only at the minimum threshold.
    if tab.session_list_width_pct == 0 || tab.session_list_width_pct > 20 {
        return;
    }

    let term_width = crate::ui::terminal_width_for_layout(app);
    let sidebar_cols = (term_width as u32 * tab.session_list_width_pct as u32 / 100) as u16;

    // Check if the sidebar's right edge extends beyond the viewport's right edge.
    if sidebar_cols > term_width {
        let tab = &mut app.tabs[app.active_tab];
        tab.session_list_width_pct = (tab.session_list_width_pct + 10).min(50);
        app.pane_switch_clear = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings_keys::handle_settings_key;
    use crate::types::{SettingsFocus, SettingsSection};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    #[test]
    fn settings_reopen_remembers_location_for_q_escape_and_toggle() {
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        app.settings_state.select_section(SettingsSection::Screen);
        app.settings_state.selected_index = 1;
        app.settings_state.focus = SettingsFocus::Items;
        dispatch(&mut app, LcAction::OpenSettings);
        for close_key in [Some(KeyCode::Char('q')), Some(KeyCode::Esc), None] {
            if let Some(code) = close_key {
                assert!(handle_settings_key(
                    &mut app,
                    KeyEvent::new(code, KeyModifiers::NONE)
                ));
            } else {
                dispatch(&mut app, LcAction::OpenSettings);
            }
            assert!(matches!(app.focused_pane(), Some(Pane::SessionList { .. })));
            dispatch(&mut app, LcAction::OpenSettings);
            assert!(matches!(app.focused_pane(), Some(Pane::Settings)));
            assert_eq!(app.settings_state.section, SettingsSection::Screen);
            assert_eq!(app.settings_state.selected_index, 1);
            assert_eq!(app.settings_state.focus, SettingsFocus::Items);
        }
    }

    #[test]
    fn settings_direct_link_restores_target_row_and_refreshes_target_data() {
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        app.settings_state
            .section_rows
            .insert(SettingsSection::Budgets, 4);
        app.settings_state
            .section_rows
            .insert(SettingsSection::Screen, 1);
        dispatch(&mut app, LcAction::OpenSettingsAt(SettingsSection::Budgets));
        assert_eq!(app.settings_state.section, SettingsSection::Budgets);
        assert_eq!(app.settings_state.selected_index, 4);
        assert_eq!(app.settings_state.focus, SettingsFocus::Items);
        assert!(
            app.pending_lc_actions
                .contains(&LcAction::RefreshUsageStats)
        );
        dispatch(&mut app, LcAction::OpenSettingsAt(SettingsSection::Screen));
        assert_eq!(app.settings_state.selected_index, 1);
    }

    #[test]
    fn settings_reopen_clears_transient_input_and_preserves_category_focus() {
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        app.settings_state.section = SettingsSection::ProviderKeys;
        app.settings_state.selected_index = 2;
        app.settings_state.focus = SettingsFocus::Categories;
        app.settings_state.query = "unfinished search".into();
        app.settings_state.query_active = true;
        app.settings_state.model_dropdown.open = true;
        app.settings_state.active_dropdown_item = Some(2);
        app.settings_state.provider_key_clear_confirmation =
            Some(crate::types::ProviderKeyClearConfirmation {
                slot: rsi_common::provider_credentials::ProviderCredentialSlot::ALL[2],
                armed_at_ms: chrono::Utc::now().timestamp_millis(),
            });
        dispatch(&mut app, LcAction::OpenSettings);
        assert_eq!(app.settings_state.section, SettingsSection::ProviderKeys);
        assert_eq!(app.settings_state.selected_index, 2);
        assert_eq!(app.settings_state.focus, SettingsFocus::Categories);
        assert!(app.settings_state.query.is_empty());
        assert!(!app.settings_state.query_active);
        assert!(!app.settings_state.model_dropdown.open);
        assert_eq!(app.settings_state.active_dropdown_item, None);
        assert!(app.settings_state.provider_key_clear_confirmation.is_none());
        assert!(
            app.pending_lc_actions
                .contains(&LcAction::RefreshProviderCredentials)
        );
    }

    #[test]
    fn settings_location_survives_app_restart() {
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        dispatch(&mut app, LcAction::OpenSettingsAt(SettingsSection::Screen));
        app.settings_state.selected_index = 1;
        dispatch(&mut app, LcAction::OpenSettings);
        let mut restarted = App::new(crate::client::DaemonClient::new(std::path::PathBuf::from(
            "/tmp/settings-restart.sock",
        )));
        dispatch(&mut restarted, LcAction::OpenSettings);
        assert_eq!(restarted.settings_state.section, SettingsSection::Screen);
        assert_eq!(restarted.settings_state.selected_index, 1);
        assert_eq!(restarted.settings_state.focus, SettingsFocus::Items);
    }

    const UNSAVED_PROMPT: &str = "Unsaved prompt: save it (Ctrl-S) or close it without saving (Ctrl-Q) before opening a session here";

    const JUMPLIST_CHORDS: [(&str, char, usize); 2] = [("Ctrl-O", 'o', 0), ("Ctrl-I", 'i', 2)];

    fn prompt_list_over_a_session_jumplist() -> App {
        let mut app = crate::app::app_test_helpers::with_session_list(3);
        let order = app.filtered_session_order.clone();
        for id in &order {
            app.push_jumplist(*id);
        }
        app.jumplist_cursor = 1;
        dispatch(&mut app, LcAction::OpenPromptCreator);
        assert!(
            matches!(app.focused_pane(), Some(Pane::PromptCreator)),
            "the prompt creator is written over the focused session list"
        );
        assert_eq!(
            (app.session_jumplist.len(), app.jumplist_cursor),
            (3, 1),
            "the session jumplist can move back and forward"
        );
        app
    }

    fn open_the_prompt_editor(app: &mut App, text: &str) {
        app.prompt_creator_viewer = Some(crate::types::FileViewerState::new(
            std::path::PathBuf::from("/tmp/unsaved-work-prompt.md"),
            text.to_string(),
        ));
        app.prompt_creator_state.editing = true;
    }

    fn prompt_editor_over_a_session_jumplist(text: &str) -> App {
        let mut app = prompt_list_over_a_session_jumplist();
        open_the_prompt_editor(&mut app, text);
        app
    }

    fn prompt_text(app: &App) -> String {
        app.prompt_creator_viewer
            .as_ref()
            .map(|viewer| viewer.surface.content())
            .expect("the prompt editor holds a viewer")
    }

    fn prompt_mode(app: &App) -> crate::types::PopupMode {
        app.prompt_creator_viewer
            .as_ref()
            .map(|viewer| viewer.surface.mode)
            .expect("the prompt editor holds a viewer")
    }

    async fn ctrl(app: &mut App, character: char) {
        crate::event::step_once(
            app,
            KeyEvent::new(KeyCode::Char(character), KeyModifiers::CONTROL),
        )
        .await;
    }

    type JumpState = (Vec<uuid::Uuid>, usize, bool, Option<uuid::Uuid>, usize);

    fn jump_state(app: &App) -> JumpState {
        (
            app.session_jumplist.clone(),
            app.jumplist_cursor,
            app.navigating_jumplist,
            app.last_viewed_session,
            app.notifications.len(),
        )
    }

    fn assert_the_jump_was_refused_over_the_prompt(
        app: &App,
        before: &JumpState,
        text: &str,
        name: &str,
    ) {
        let (jumplist, cursor, navigating, last_viewed, notices) = before;
        assert_eq!(
            (
                &app.session_jumplist,
                app.jumplist_cursor,
                app.navigating_jumplist,
                app.last_viewed_session
            ),
            (jumplist, *cursor, *navigating, *last_viewed),
            "{name}: the session jumplist, its cursor and the last viewed session are as they were"
        );
        assert!(
            matches!(app.focused_pane(), Some(Pane::PromptCreator)),
            "{name}: the pane is still the prompt creator"
        );
        assert!(
            app.prompt_creator_state.editing,
            "{name}: the prompt editor is still open"
        );
        assert_eq!(prompt_text(app), text, "{name}: the viewer holds the text");
        assert!(
            app.prompt_editor_holds_unsaved_work(),
            "{name}: the prompt is still unsaved"
        );
        assert_eq!(
            app.notifications.len(),
            notices + 1,
            "{name}: exactly one notice was added"
        );
        assert_eq!(
            app.notifications
                .back()
                .map(|notice| notice.message.as_str()),
            Some(UNSAVED_PROMPT),
            "{name}: the notice names the prompt editor's own ways out"
        );
    }

    fn insert_ctrl_o_waits(app: &App) -> bool {
        app.prompt_creator_viewer
            .as_ref()
            .is_some_and(|viewer| viewer.surface.vim_state.ctrl_o.is_some())
    }

    fn prompt_cursor(app: &App) -> (usize, usize) {
        use rsi_tui_base::textarea_cursor::CursorPos;

        app.prompt_creator_viewer
            .as_ref()
            .map(|viewer| viewer.surface.textarea.cursor_pos())
            .expect("the prompt editor holds a viewer")
    }

    fn prompt_selection(app: &App) -> Option<String> {
        app.prompt_creator_viewer
            .as_ref()
            .and_then(|viewer| crate::input_surface::selected_text(&viewer.surface))
    }

    async fn chord(app: &mut App, code: KeyCode, modifiers: KeyModifiers) {
        crate::event::step_once(app, KeyEvent::new(code, modifiers)).await;
    }

    fn standard_editing_on(app: &mut App) {
        crate::settings::DaemonFeatureEntry::update_from_json(
            &mut app.daemon_features,
            &serde_json::json!({ "editing_mode": "standard" }),
        );
        assert!(app.standard_editing(), "Standard editing is on");
    }

    async fn connect_a_stub_daemon(app: &mut App) -> crate::stub_daemon::StubDaemon {
        let stub = crate::stub_daemon::StubDaemon::start().await;
        app.client = stub.client();
        app.client
            .connect()
            .await
            .expect("the app connects to the stub daemon");
        stub
    }

    fn saves_sent(stub: &crate::stub_daemon::StubDaemon) -> usize {
        stub.call_count(rsi_common::prompt_files::METHOD_PUT)
    }

    fn assert_the_chord_went_to_the_prompt_and_the_jumplist_stays(
        app: &App,
        before: &JumpState,
        name: &str,
    ) {
        assert_eq!(
            &jump_state(app),
            before,
            "{name}: the session jumplist, its cursor, the last viewed session and the notices are as they were"
        );
        assert!(
            matches!(app.focused_pane(), Some(Pane::PromptCreator)),
            "{name}: the pane is still the prompt creator"
        );
        assert!(
            app.prompt_creator_state.editing && app.prompt_editor_holds_unsaved_work(),
            "{name}: the prompt editor is still open and unsaved"
        );
    }

    #[tokio::test]
    async fn a_jumplist_chord_goes_to_the_prompt_in_vim_insert_mode_and_is_refused_over_a_dirty_prompt_at_rest()
     {
        use crate::types::PopupMode;
        use crate::vim_conflict_tests::press;

        for (name, character, _) in JUMPLIST_CHORDS {
            let mut app = prompt_editor_over_a_session_jumplist("abc");
            press(&mut app, "Ax").await;
            assert_eq!(
                (prompt_text(&app).as_str(), prompt_mode(&app)),
                ("abcx", PopupMode::Insert),
                "A and x typed through the key path reach the prompt editor"
            );
            let before = jump_state(&app);
            ctrl(&mut app, character).await;
            let state = format!("{name} in insert mode");
            assert_the_chord_went_to_the_prompt_and_the_jumplist_stays(&app, &before, &state);
            assert_eq!(prompt_text(&app), "abcx", "{state}: no character is typed");
            let waits = character == 'o';
            let mode = if waits {
                PopupMode::Normal
            } else {
                PopupMode::Insert
            };
            assert_eq!(
                (prompt_mode(&app), insert_ctrl_o_waits(&app)),
                (mode, waits),
                "{state}: Ctrl-O waits for its one normal-mode command, Ctrl-I leaves insert mode on"
            );

            let mut app = prompt_editor_over_a_session_jumplist("abc");
            press(&mut app, "Ax<Esc>").await;
            assert_eq!(
                (prompt_text(&app).as_str(), prompt_mode(&app)),
                ("abcx", PopupMode::Normal)
            );
            let before = jump_state(&app);
            ctrl(&mut app, character).await;
            let state = format!("{name} at rest in normal mode");
            assert_the_jump_was_refused_over_the_prompt(&app, &before, "abcx", &state);
            assert_eq!(prompt_mode(&app), PopupMode::Normal, "{state}");
        }
    }

    #[tokio::test]
    async fn in_standard_editing_a_jumplist_chord_is_refused_over_a_dirty_prompt_and_the_next_character_lands_in_it()
     {
        use crate::vim_conflict_tests::press;

        for (name, character, _) in JUMPLIST_CHORDS {
            let mut app = prompt_editor_over_a_session_jumplist("abc");
            crate::settings::DaemonFeatureEntry::update_from_json(
                &mut app.daemon_features,
                &serde_json::json!({ "editing_mode": "standard" }),
            );
            assert!(app.standard_editing(), "Standard editing is on");
            press(&mut app, "x").await;
            let typed = prompt_text(&app);
            assert!(
                typed.len() == 4 && typed.contains('x'),
                "x typed through the key path lands in the prompt: {typed:?}"
            );
            let before = jump_state(&app);
            ctrl(&mut app, character).await;
            assert_the_jump_was_refused_over_the_prompt(&app, &before, &typed, name);
            press(&mut app, "y").await;
            let after = prompt_text(&app);
            assert!(
                after.len() == 5 && after.contains("xy"),
                "{name}: the character typed after the refused chord lands beside the first: {after:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_jumplist_chord_opens_its_session_over_a_clean_prompt_editor_and_over_the_prompt_list()
     {
        for (name, character, cursor) in JUMPLIST_CHORDS {
            for editing in [true, false] {
                let mut app = prompt_list_over_a_session_jumplist();
                if editing {
                    open_the_prompt_editor(&mut app, "abc");
                }
                assert!(
                    !app.prompt_editor_holds_unsaved_work(),
                    "a prompt editor no key has reached, or the prompt list, holds no unsaved work"
                );
                let pane_id = app.active_tab().focused_pane;
                let session_id = app.session_jumplist[cursor];
                let notices = app.notifications.len();
                ctrl(&mut app, character).await;
                assert_eq!(
                    app.jumplist_cursor, cursor,
                    "{name}, editing {editing}: the jumplist cursor moved"
                );
                assert!(
                    matches!(
                        app.active_tab().layout.find_pane(pane_id),
                        Some(Pane::SessionDetail { session_id: shown }) if *shown == session_id
                    ),
                    "{name}, editing {editing}: the pane shows the session the jumplist names"
                );
                assert_eq!(
                    app.notifications.len(),
                    notices,
                    "{name}, editing {editing}: no notice"
                );
            }
        }
    }

    #[tokio::test]
    async fn in_vim_insert_mode_ctrl_o_in_the_prompt_editor_runs_one_normal_command_and_insert_goes_on()
     {
        use crate::types::PopupMode;
        use crate::vim_conflict_tests::press;

        let mut app = prompt_editor_over_a_session_jumplist("abc");
        press(&mut app, "ix").await;
        assert_eq!(
            (prompt_text(&app).as_str(), prompt_mode(&app)),
            ("xabc", PopupMode::Insert)
        );
        let before = jump_state(&app);
        ctrl(&mut app, 'o').await;
        assert_eq!(
            (
                prompt_text(&app).as_str(),
                prompt_mode(&app),
                insert_ctrl_o_waits(&app)
            ),
            ("xabc", PopupMode::Normal, true),
            "Ctrl-O typed in insert mode is the engine's: it waits for one normal-mode command"
        );
        assert_the_chord_went_to_the_prompt_and_the_jumplist_stays(&app, &before, "Ctrl-O");
        press(&mut app, "x").await;
        assert_eq!(
            (
                prompt_text(&app).as_str(),
                prompt_mode(&app),
                insert_ctrl_o_waits(&app)
            ),
            ("xbc", PopupMode::Insert, false),
            "x deleted the character under the cursor, as in neovim, and insert mode is back"
        );
        press(&mut app, "y").await;
        assert_eq!(
            prompt_text(&app),
            "xybc",
            "the next character is typed where the command left the cursor"
        );
        assert_the_chord_went_to_the_prompt_and_the_jumplist_stays(
            &app,
            &before,
            "after the one command",
        );
    }

    #[tokio::test]
    async fn after_ctrl_o_in_the_prompt_editor_q_is_that_one_command_and_closes_nothing_and_at_rest_q_closes_as_before()
     {
        use crate::types::PopupMode;
        use crate::vim_conflict_tests::press;

        let mut app = prompt_editor_over_a_session_jumplist("abc");
        press(&mut app, "ix").await;
        ctrl(&mut app, 'o').await;
        assert!(insert_ctrl_o_waits(&app), "Ctrl-O waits for its command");
        press(&mut app, "q").await;
        assert!(
            app.prompt_creator_state.editing && app.prompt_creator_viewer.is_some(),
            "q typed after Ctrl-O does not close the prompt editor"
        );
        assert_eq!(prompt_text(&app), "xabc", "the text is whole");
        assert!(
            app.prompt_editor_holds_unsaved_work(),
            "the prompt is still unsaved"
        );
        assert_eq!(
            (prompt_mode(&app), insert_ctrl_o_waits(&app)),
            (PopupMode::Insert, false),
            "q was the one command, and insert mode is back"
        );
        press(&mut app, "y").await;
        assert_eq!(prompt_text(&app), "xyabc", "the next character is typed");

        press(&mut app, "<Esc>").await;
        assert_eq!(prompt_mode(&app), PopupMode::Normal);
        press(&mut app, "q").await;
        assert!(
            !app.prompt_creator_state.editing && app.prompt_creator_viewer.is_none(),
            "at rest in normal mode q closes the prompt editor, as before"
        );
        assert!(
            matches!(app.focused_pane(), Some(Pane::PromptCreator)),
            "and the pane shows the prompt list"
        );
    }

    #[tokio::test]
    async fn in_vim_insert_mode_ctrl_l_ctrl_i_and_ctrl_h_go_to_the_prompt_and_at_rest_ctrl_h_and_ctrl_l_move_the_pane_focus()
     {
        use crate::types::PopupMode;
        use crate::vim_conflict_tests::press;

        for at_rest in ['h', 'l'] {
            let mut app = prompt_editor_over_a_session_jumplist("abc");
            let creator = app.active_tab().focused_pane;
            app.split_focused(crate::types::SplitDirection::Vertical);
            press(&mut app, "Ax").await;
            let before = jump_state(&app);
            for (character, text) in [('l', "abcx"), ('i', "abcx"), ('h', "abc")] {
                ctrl(&mut app, character).await;
                assert_eq!(
                    (
                        app.active_tab().focused_pane,
                        prompt_text(&app).as_str(),
                        prompt_mode(&app)
                    ),
                    (creator, text, PopupMode::Insert),
                    "Ctrl-{character} typed in insert mode: the pane focus stays, Ctrl-L and Ctrl-I type nothing, Ctrl-H deletes the character before the cursor"
                );
                assert_eq!(
                    jump_state(&app),
                    before,
                    "Ctrl-{character} typed in insert mode: the session jumplist and the notices are as they were"
                );
            }
            press(&mut app, "y<Esc>").await;
            assert_eq!(
                (prompt_text(&app).as_str(), prompt_mode(&app)),
                ("abcy", PopupMode::Normal)
            );
            ctrl(&mut app, at_rest).await;
            assert_ne!(
                app.active_tab().focused_pane,
                creator,
                "at rest in normal mode Ctrl-{at_rest} moves the pane focus to the other pane, as before"
            );
            assert_eq!(
                prompt_text(&app),
                "abcy",
                "and the prompt is kept as it was"
            );
        }
    }

    #[tokio::test]
    async fn in_vim_insert_mode_and_after_ctrl_o_ctrl_s_reaches_the_save_and_ctrl_q_closes_the_prompt_editor_from_insert_mode()
     {
        use crate::types::PopupMode;
        use crate::vim_conflict_tests::press;

        let mut app = prompt_editor_over_a_session_jumplist("abc");
        let stub = connect_a_stub_daemon(&mut app).await;
        press(&mut app, "Ax").await;
        ctrl(&mut app, 's').await;
        assert_eq!(
            saves_sent(&stub),
            1,
            "Ctrl-S typed in insert mode sends the save to the daemon"
        );
        assert_eq!(
            (prompt_text(&app).as_str(), prompt_mode(&app)),
            ("abcx", PopupMode::Insert),
            "and types nothing"
        );
        ctrl(&mut app, 'o').await;
        assert!(insert_ctrl_o_waits(&app));
        ctrl(&mut app, 's').await;
        assert_eq!(
            saves_sent(&stub),
            2,
            "Ctrl-S typed after Ctrl-O sends the save too"
        );
        ctrl(&mut app, 'q').await;
        assert!(
            app.prompt_creator_state.editing && app.prompt_creator_viewer.is_some(),
            "Ctrl-Q typed after Ctrl-O is that one command: the editor stays open"
        );
        assert_eq!(
            (
                prompt_text(&app).as_str(),
                prompt_mode(&app),
                insert_ctrl_o_waits(&app)
            ),
            ("abcx", PopupMode::Insert, false),
            "the text is whole and insert mode is back"
        );
        ctrl(&mut app, 'q').await;
        assert!(
            !app.prompt_creator_state.editing && app.prompt_creator_viewer.is_none(),
            "Ctrl-Q typed in insert mode closes the prompt editor, as before"
        );
    }

    fn standard_prompt_editor_beside_a_second_pane(text: &str) -> (App, crate::types::PaneId) {
        let mut app = prompt_editor_over_a_session_jumplist(text);
        standard_editing_on(&mut app);
        let creator = app.active_tab().focused_pane;
        app.split_focused(crate::types::SplitDirection::Vertical);
        (app, creator)
    }

    fn event_selections(app: &App) -> Vec<Option<usize>> {
        let mut ids: Vec<uuid::Uuid> = app.sessions.keys().copied().collect();
        ids.sort();
        ids.iter()
            .map(|id| app.sessions[id].current_event_index)
            .collect()
    }

    #[tokio::test]
    async fn in_standard_editing_ctrl_left_and_ctrl_right_move_by_word_in_the_prompt_and_the_pane_focus_stays()
     {
        let (mut app, creator) = standard_prompt_editor_beside_a_second_pane("alpha beta gamma");
        chord(&mut app, KeyCode::End, KeyModifiers::NONE).await;
        assert_eq!(prompt_cursor(&app), (0, 16), "End moves to the line end");
        chord(&mut app, KeyCode::Left, KeyModifiers::CONTROL).await;
        assert_eq!(
            (app.active_tab().focused_pane, prompt_cursor(&app)),
            (creator, (0, 11)),
            "Ctrl-Left moves the cursor back one word and the pane focus stays"
        );
        chord(&mut app, KeyCode::Left, KeyModifiers::CONTROL).await;
        assert_eq!(prompt_cursor(&app), (0, 6));
        chord(&mut app, KeyCode::Right, KeyModifiers::CONTROL).await;
        let (row, column) = prompt_cursor(&app);
        assert!(
            row == 0 && column > 6,
            "Ctrl-Right moves the cursor forward a word: column {column}"
        );
        assert_eq!(
            app.active_tab().focused_pane,
            creator,
            "and the pane focus stays"
        );
        assert_eq!(prompt_text(&app), "alpha beta gamma", "no text changed");
    }

    #[tokio::test]
    async fn in_standard_editing_shift_arrows_select_in_the_prompt_ctrl_shift_arrows_select_by_word_and_ctrl_c_copies_the_selection()
     {
        let (mut app, creator) = standard_prompt_editor_beside_a_second_pane("one\nalpha beta");
        let ctrl_shift = KeyModifiers::CONTROL | KeyModifiers::SHIFT;
        chord(&mut app, KeyCode::End, KeyModifiers::CONTROL).await;
        chord(&mut app, KeyCode::End, KeyModifiers::NONE).await;
        assert_eq!(
            prompt_cursor(&app),
            (1, 10),
            "the cursor is at the text's end"
        );
        let sidebar = app.active_tab().session_list_width_pct;
        let events = event_selections(&app);
        let notices = app.notifications.len();

        chord(&mut app, KeyCode::Left, KeyModifiers::SHIFT).await;
        chord(&mut app, KeyCode::Left, KeyModifiers::SHIFT).await;
        assert_eq!(
            prompt_selection(&app).as_deref(),
            Some("ta"),
            "Shift-Left selects one character each time"
        );
        chord(&mut app, KeyCode::Left, ctrl_shift).await;
        assert_eq!(
            prompt_selection(&app).as_deref(),
            Some("beta"),
            "Ctrl-Shift-Left extends the selection by a word"
        );
        chord(&mut app, KeyCode::Right, ctrl_shift).await;
        assert!(
            prompt_cursor(&app) > (1, 6),
            "Ctrl-Shift-Right moves the selection's end forward by a word: {:?}",
            prompt_cursor(&app)
        );
        assert_eq!(
            app.active_tab().session_list_width_pct,
            sidebar,
            "Ctrl-Shift-Left and Ctrl-Shift-Right did not change the sidebar width"
        );

        chord(&mut app, KeyCode::End, KeyModifiers::NONE).await;
        assert_eq!(prompt_selection(&app), None, "End drops the selection");
        chord(&mut app, KeyCode::Up, KeyModifiers::SHIFT).await;
        assert_eq!(
            (prompt_cursor(&app).0, prompt_selection(&app).is_some()),
            (0, true),
            "Shift-Up moves the cursor up a line and selects to it"
        );
        chord(&mut app, KeyCode::Down, KeyModifiers::SHIFT).await;
        assert_eq!(
            prompt_cursor(&app).0,
            1,
            "Shift-Down moves the cursor down a line"
        );
        assert_eq!(
            event_selections(&app),
            events,
            "Shift-Up and Shift-Down selected no transcript event"
        );

        chord(&mut app, KeyCode::Home, KeyModifiers::NONE).await;
        chord(&mut app, KeyCode::Right, ctrl_shift).await;
        let selected = prompt_selection(&app).expect("Ctrl-Shift-Right selected a word");
        assert!(
            selected.starts_with("alpha"),
            "Ctrl-Shift-Right selects forward by a word: {selected:?}"
        );
        chord(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL).await;
        assert_eq!(
            app.prompt_creator_viewer
                .as_ref()
                .map(|viewer| viewer.surface.textarea.yank_text()),
            Some(selected.clone()),
            "Ctrl-C over a selection copies it"
        );
        assert_eq!(
            prompt_selection(&app),
            Some(selected),
            "and the selection stays"
        );
        assert_eq!(
            app.notifications.len(),
            notices,
            "no notice was shown: Ctrl-C over a selection is not the exit hint"
        );
        assert_eq!(prompt_text(&app), "one\nalpha beta", "no text changed");
        assert_eq!(
            app.active_tab().focused_pane,
            creator,
            "the pane focus stayed on the prompt creator through every chord"
        );
    }

    #[tokio::test]
    async fn in_standard_editing_ctrl_c_with_no_selection_shows_the_exit_hint_and_ctrl_h_and_ctrl_l_move_the_pane_focus()
     {
        for character in ['h', 'l'] {
            let (mut app, creator) = standard_prompt_editor_beside_a_second_pane("abc");
            chord(&mut app, KeyCode::Char('x'), KeyModifiers::NONE).await;
            assert_eq!(prompt_text(&app), "xabc", "x is typed into the prompt");
            let notices = app.notifications.len();
            ctrl(&mut app, 'c').await;
            assert_eq!(app.notifications.len(), notices + 1, "one notice");
            assert_eq!(
                app.notifications
                    .back()
                    .map(|notice| notice.message.as_str()),
                Some(crate::event::ctrl_c_hint(&app)),
                "Ctrl-C with no selection shows the exit hint, as before"
            );
            assert!(
                app.prompt_creator_state.editing && prompt_text(&app) == "xabc",
                "and the prompt editor is as it was"
            );
            ctrl(&mut app, character).await;
            assert_ne!(
                app.active_tab().focused_pane,
                creator,
                "in Standard editing Ctrl-{character} moves the pane focus, as before"
            );
            assert_eq!(prompt_text(&app), "xabc", "and types nothing");
        }
    }

    #[tokio::test]
    async fn in_standard_editing_with_the_prompt_list_shown_ctrl_left_still_moves_the_pane_focus() {
        let mut app = prompt_list_over_a_session_jumplist();
        standard_editing_on(&mut app);
        let creator = app.active_tab().focused_pane;
        app.split_focused(crate::types::SplitDirection::Vertical);
        chord(&mut app, KeyCode::Left, KeyModifiers::CONTROL).await;
        assert_ne!(
            app.active_tab().focused_pane,
            creator,
            "with the prompt list shown nothing is claimed: Ctrl-Left is the pane focus"
        );
    }

    #[tokio::test]
    async fn in_standard_editing_ctrl_s_reaches_the_save_and_ctrl_q_closes_the_prompt_editor() {
        let mut app = prompt_editor_over_a_session_jumplist("abc");
        standard_editing_on(&mut app);
        let stub = connect_a_stub_daemon(&mut app).await;
        chord(&mut app, KeyCode::Char('x'), KeyModifiers::NONE).await;
        ctrl(&mut app, 's').await;
        assert_eq!(
            saves_sent(&stub),
            1,
            "Ctrl-S sends the save to the daemon in Standard editing"
        );
        assert_eq!(prompt_text(&app), "xabc", "and types nothing");
        ctrl(&mut app, 'q').await;
        assert!(
            !app.prompt_creator_state.editing && app.prompt_creator_viewer.is_none(),
            "Ctrl-Q closes the prompt editor in Standard editing, as before"
        );
    }

    const ESC_KEEPS_THE_UNSAVED_PROMPT: &str = "Unsaved prompt: save it (Ctrl-S) or close it without saving (Ctrl-Q); Esc does not close it";

    fn assert_esc_kept_the_unsaved_prompt(app: &App, text: &str, notices: usize, state: &str) {
        assert!(
            app.prompt_creator_state.editing && app.prompt_creator_viewer.is_some(),
            "{state}: the prompt editor is still open"
        );
        assert_eq!(prompt_text(app), text, "{state}: the text is whole");
        assert!(
            app.prompt_editor_holds_unsaved_work(),
            "{state}: the prompt is still unsaved"
        );
        assert_eq!(
            app.notifications.len(),
            notices + 1,
            "{state}: exactly one notice was added"
        );
        let notice = app.notifications.back().expect("a notice");
        assert_eq!(notice.message, ESC_KEEPS_THE_UNSAVED_PROMPT, "{state}");
        assert_eq!(
            notice.kind,
            crate::types::NotificationKind::Info,
            "{state}: the notice is a plain one, not an error"
        );
    }

    #[tokio::test]
    async fn in_standard_editing_esc_over_an_unsaved_prompt_closes_nothing_and_names_ctrl_s_and_ctrl_q()
     {
        let mut app = prompt_editor_over_a_session_jumplist("abc");
        standard_editing_on(&mut app);
        chord(&mut app, KeyCode::Char('x'), KeyModifiers::NONE).await;
        assert!(
            app.prompt_editor_holds_unsaved_work() && prompt_text(&app) == "xabc",
            "x typed in Standard editing makes the prompt unsaved"
        );
        let cursor = prompt_cursor(&app);
        let notices = app.notifications.len();
        chord(&mut app, KeyCode::Esc, KeyModifiers::NONE).await;
        assert_esc_kept_the_unsaved_prompt(&app, "xabc", notices, "Esc over an unsaved prompt");
        assert_eq!(prompt_cursor(&app), cursor, "the cursor did not move");
        assert!(
            matches!(app.focused_pane(), Some(Pane::PromptCreator)),
            "the pane is still the prompt creator"
        );
        chord(&mut app, KeyCode::Char('y'), KeyModifiers::NONE).await;
        assert_eq!(
            prompt_text(&app),
            "xyabc",
            "the next character is typed into the prompt"
        );
    }

    #[tokio::test]
    async fn in_standard_editing_the_first_esc_dismisses_a_selection_with_no_notice_and_the_second_is_refused_over_the_unsaved_prompt()
     {
        let mut app = prompt_editor_over_a_session_jumplist("abc");
        standard_editing_on(&mut app);
        chord(&mut app, KeyCode::Char('x'), KeyModifiers::NONE).await;
        chord(&mut app, KeyCode::Left, KeyModifiers::SHIFT).await;
        assert_eq!(
            prompt_selection(&app).as_deref(),
            Some("x"),
            "Shift-Left selected the typed character"
        );
        let notices = app.notifications.len();
        chord(&mut app, KeyCode::Esc, KeyModifiers::NONE).await;
        assert_eq!(
            prompt_selection(&app),
            None,
            "the first Esc dismisses the selection"
        );
        assert_eq!(app.notifications.len(), notices, "with no notice");
        assert!(
            app.prompt_creator_state.editing && prompt_text(&app) == "xabc",
            "and the prompt editor stays open with its text"
        );
        chord(&mut app, KeyCode::Esc, KeyModifiers::NONE).await;
        assert_esc_kept_the_unsaved_prompt(&app, "xabc", notices, "the second Esc");
    }

    #[tokio::test]
    async fn in_standard_editing_esc_over_a_clean_prompt_closes_the_prompt_editor_as_before() {
        let mut app = prompt_editor_over_a_session_jumplist("abc");
        standard_editing_on(&mut app);
        assert!(
            !app.prompt_editor_holds_unsaved_work(),
            "a prompt no key has reached is clean"
        );
        chord(&mut app, KeyCode::Esc, KeyModifiers::NONE).await;
        assert!(
            !app.prompt_creator_state.editing && app.prompt_creator_viewer.is_none(),
            "Esc over a clean prompt closes the prompt editor"
        );
        assert!(
            matches!(app.focused_pane(), Some(Pane::PromptCreator)),
            "and the pane shows the prompt list"
        );
        assert!(
            app.notifications
                .iter()
                .all(|notice| notice.message != ESC_KEEPS_THE_UNSAVED_PROMPT),
            "the refusal is not shown for a clean prompt"
        );
    }

    #[tokio::test]
    async fn in_standard_editing_ctrl_q_over_an_unsaved_prompt_closes_it_with_no_question() {
        let mut app = prompt_editor_over_a_session_jumplist("abc");
        standard_editing_on(&mut app);
        chord(&mut app, KeyCode::Char('x'), KeyModifiers::NONE).await;
        assert!(app.prompt_editor_holds_unsaved_work());
        ctrl(&mut app, 'q').await;
        assert!(
            !app.prompt_creator_state.editing && app.prompt_creator_viewer.is_none(),
            "Ctrl-Q over an unsaved prompt closes the prompt editor, as before"
        );
        assert!(
            app.notifications
                .iter()
                .all(|notice| notice.message != ESC_KEEPS_THE_UNSAVED_PROMPT),
            "and Esc's refusal is not shown"
        );
    }

    const UNSAVED_PROMPT_BLOCKS_A_SECOND_CREATOR: &str = "Unsaved prompt in the prompt creator: save it (Ctrl-S) or close it without saving (Ctrl-Q) first";

    async fn split_and_focus_the_second_pane(app: &mut App) -> (crate::types::PaneId, Pane) {
        let creator = app.active_tab().focused_pane;
        app.split_focused(crate::types::SplitDirection::Vertical);
        ctrl(app, 'l').await;
        let second = app.active_tab().focused_pane;
        assert_ne!(
            second, creator,
            "Ctrl-L moved the focus from the prompt creator to the second pane"
        );
        let pane = app
            .active_tab()
            .layout
            .find_pane(second)
            .cloned()
            .expect("the second pane");
        assert!(matches!(pane, Pane::SessionList { .. }));
        (second, pane)
    }

    #[tokio::test]
    async fn opening_the_prompt_creator_in_a_second_pane_is_refused_while_the_first_holds_a_dirty_prompt()
     {
        use crate::vim_conflict_tests::press;

        let mut app = prompt_editor_over_a_session_jumplist("abc");
        press(&mut app, "Ax<Esc>").await;
        assert!(app.prompt_editor_holds_unsaved_work());
        let (second, pane) = split_and_focus_the_second_pane(&mut app).await;
        let kept = app.pre_prompt_creator_pane.clone();
        let notices = app.notifications.len();
        dispatch(&mut app, LcAction::OpenPromptCreator);
        assert_eq!(
            app.active_tab().layout.find_pane(second),
            Some(&pane),
            "the second pane is as it was: no second prompt creator opened"
        );
        assert_eq!(
            app.pre_prompt_creator_pane, kept,
            "the pane the first creator brings back is still the one it replaced"
        );
        assert!(
            app.prompt_creator_state.editing && app.prompt_editor_holds_unsaved_work(),
            "the one prompt editor is still open and unsaved"
        );
        assert_eq!(prompt_text(&app), "abcx", "the viewer holds the text");
        assert_eq!(app.notifications.len(), notices + 1, "one notice");
        assert_eq!(
            app.notifications
                .back()
                .map(|notice| notice.message.as_str()),
            Some(UNSAVED_PROMPT_BLOCKS_A_SECOND_CREATOR)
        );
    }

    #[tokio::test]
    async fn opening_the_prompt_creator_in_a_second_pane_resets_a_clean_prompt_and_shows_an_unsaved_prompt_no_pane_holds_again()
     {
        use crate::vim_conflict_tests::press;

        let mut app = prompt_editor_over_a_session_jumplist("abc");
        assert!(!app.prompt_editor_holds_unsaved_work());
        let (second, _) = split_and_focus_the_second_pane(&mut app).await;
        dispatch(&mut app, LcAction::OpenPromptCreator);
        assert!(
            matches!(
                app.active_tab().layout.find_pane(second),
                Some(Pane::PromptCreator)
            ),
            "with a clean prompt the creator opens in the second pane, as before"
        );
        assert!(
            !app.prompt_creator_state.editing && app.prompt_creator_viewer.is_none(),
            "and the one prompt editor is reset, as before"
        );

        let mut app = prompt_editor_over_a_session_jumplist("abc");
        press(&mut app, "Ax<Esc>").await;
        app.split_focused(crate::types::SplitDirection::Vertical);
        app.close_focused_pane();
        let focused = app.active_tab().focused_pane;
        let replaced = app
            .active_tab()
            .layout
            .find_pane(focused)
            .cloned()
            .expect("the pane that is left");
        assert!(
            !app.active_tab().layout.leaf_ids().into_iter().any(|id| {
                matches!(
                    app.active_tab().layout.find_pane(id),
                    Some(Pane::PromptCreator)
                )
            }),
            "the prompt creator's pane is closed"
        );
        assert!(
            app.prompt_editor_holds_unsaved_work(),
            "the unsaved prompt is still on the App, with no pane to save it from"
        );
        let cursor = prompt_cursor(&app);
        let mode = prompt_mode(&app);
        let notices = app.notifications.len();
        dispatch(&mut app, LcAction::OpenPromptCreator);
        assert_the_prompt_creator_opened_with_the_orphaned_prompt_shown(
            &mut app,
            focused,
            notices,
            "the creator's own pane closed by close_focused_pane",
        )
        .await;
        assert_eq!(
            (prompt_cursor(&app), prompt_mode(&app)),
            (cursor, mode),
            "the cursor and the mode are as they were"
        );
        assert_eq!(
            app.pre_prompt_creator_pane.as_ref(),
            Some(&replaced),
            "the creator keeps the pane it replaced"
        );
        press(&mut app, "q").await;
        assert!(
            !app.prompt_creator_state.editing
                && matches!(app.focused_pane(), Some(Pane::PromptCreator)),
            "q at rest closes the prompt editor and the pane shows the prompt list"
        );
        press(&mut app, "q").await;
        assert_eq!(
            app.active_tab().layout.find_pane(focused),
            Some(&replaced),
            "q in the prompt list closes the creator and gives the replaced pane back"
        );
    }

    const E37_UNSAVED_PROMPT: &str = "E37: No write since last change (add ! to override)";

    fn assert_the_prompt_is_saved(app: &App, text: &str, state: &str) {
        assert!(
            app.prompt_creator_state.editing && app.prompt_creator_viewer.is_some(),
            "{state}: the prompt editor is open"
        );
        assert_eq!(prompt_text(app), text, "{state}: the text is as it was");
        assert!(
            !app.prompt_editor_holds_unsaved_work(),
            "{state}: a key that changed no text leaves the prompt saved"
        );
    }

    fn notice_texts(app: &App) -> Vec<String> {
        app.notifications
            .iter()
            .map(|notice| notice.message.clone())
            .collect()
    }

    const PROMPT_LIST_REFRESH_WITH_NO_DAEMON: &str =
        "Failed to list prompts: Not connected to daemon";

    fn assert_the_prompt_editor_closed_and_only_the_list_refresh_spoke(
        app: &App,
        notices: &[String],
        state: &str,
    ) {
        assert!(
            !app.prompt_creator_state.editing && app.prompt_creator_viewer.is_none(),
            "{state}: the prompt editor closed"
        );
        assert!(
            matches!(app.focused_pane(), Some(Pane::PromptCreator)),
            "{state}: the pane shows the prompt list"
        );
        let after = notice_texts(app);
        let added = after.strip_prefix(notices).unwrap_or_else(|| {
            panic!("{state}: the notices raised before are as they were: {after:?}")
        });
        assert_eq!(
            added.to_vec(),
            [PROMPT_LIST_REFRESH_WITH_NO_DAEMON],
            "{state}: neither a refusal nor E37 was raised: the one notice is the prompt list's refresh after the close, which no daemon answers in this test"
        );
    }

    #[tokio::test]
    async fn in_standard_editing_a_key_that_moves_selects_or_copies_leaves_the_prompt_saved_and_esc_closes_it_with_no_refusal()
     {
        const TEXT: &str = "alpha beta";
        const END: (KeyCode, KeyModifiers) = (KeyCode::End, KeyModifiers::NONE);
        const SHIFT_LEFT: (KeyCode, KeyModifiers) = (KeyCode::Left, KeyModifiers::SHIFT);
        const CASES: [(&str, &[(KeyCode, KeyModifiers)], bool); 5] = [
            ("Right", &[(KeyCode::Right, KeyModifiers::NONE)], false),
            ("End", &[END], false),
            (
                "End, Ctrl-Left",
                &[END, (KeyCode::Left, KeyModifiers::CONTROL)],
                false,
            ),
            ("End, Shift-Left", &[END, SHIFT_LEFT], true),
            (
                "End, Shift-Left, Ctrl-C",
                &[END, SHIFT_LEFT, (KeyCode::Char('c'), KeyModifiers::CONTROL)],
                true,
            ),
        ];
        for (name, keys, a_selection_is_open) in CASES {
            let mut app = prompt_editor_over_a_session_jumplist(TEXT);
            standard_editing_on(&mut app);
            let start = prompt_cursor(&app);
            let notices = notice_texts(&app);
            for (code, modifiers) in keys {
                chord(&mut app, *code, *modifiers).await;
                assert_the_prompt_is_saved(&app, TEXT, name);
            }
            assert_ne!(
                prompt_cursor(&app),
                start,
                "{name}: the keys reached the prompt's text: its cursor moved"
            );
            assert_eq!(
                prompt_selection(&app).is_some(),
                a_selection_is_open,
                "{name}: Shift-Left opens a selection and Ctrl-C keeps it"
            );
            assert_eq!(notice_texts(&app), notices, "{name}: no notice so far");
            if a_selection_is_open {
                chord(&mut app, KeyCode::Esc, KeyModifiers::NONE).await;
                assert_eq!(
                    prompt_selection(&app),
                    None,
                    "{name}: the first Esc dismisses the selection"
                );
                assert_the_prompt_is_saved(&app, TEXT, name);
            }
            chord(&mut app, KeyCode::Esc, KeyModifiers::NONE).await;
            assert_the_prompt_editor_closed_and_only_the_list_refresh_spoke(&app, &notices, name);
        }
    }

    #[tokio::test]
    async fn in_standard_editing_a_character_typed_and_deleted_again_leaves_the_prompt_unsaved_and_esc_is_refused()
     {
        let mut app = prompt_editor_over_a_session_jumplist("abc");
        standard_editing_on(&mut app);
        chord(&mut app, KeyCode::Right, KeyModifiers::NONE).await;
        assert_the_prompt_is_saved(&app, "abc", "Right");
        chord(&mut app, KeyCode::Char('x'), KeyModifiers::NONE).await;
        assert!(
            app.prompt_editor_holds_unsaved_work() && prompt_text(&app) == "axbc",
            "one typed character changed the text: the prompt is unsaved"
        );
        chord(&mut app, KeyCode::Backspace, KeyModifiers::NONE).await;
        assert_eq!(
            prompt_text(&app),
            "abc",
            "Backspace deleted the typed character"
        );
        assert!(
            app.prompt_editor_holds_unsaved_work(),
            "a text changed and typed back by hand stays unsaved"
        );
        let notices = app.notifications.len();
        chord(&mut app, KeyCode::Esc, KeyModifiers::NONE).await;
        assert_esc_kept_the_unsaved_prompt(&app, "abc", notices, "Esc after x and Backspace");
    }

    #[tokio::test]
    async fn in_vim_entering_and_leaving_insert_mode_leaves_the_prompt_saved_and_colon_q_closes_it_with_no_e37()
     {
        use crate::types::PopupMode;
        use crate::vim_conflict_tests::press;

        for enter in ["i", "A"] {
            let mut app = prompt_editor_over_a_session_jumplist("abc");
            let notices = notice_texts(&app);
            press(&mut app, enter).await;
            assert_eq!(
                prompt_mode(&app),
                PopupMode::Insert,
                "{enter} enters insert mode"
            );
            assert_the_prompt_is_saved(&app, "abc", enter);
            press(&mut app, "<Esc>").await;
            assert_eq!(
                prompt_mode(&app),
                PopupMode::Normal,
                "{enter}: Esc leaves insert mode"
            );
            assert_the_prompt_is_saved(&app, "abc", enter);
            press(&mut app, ":q<CR>").await;
            assert_the_prompt_editor_closed_and_only_the_list_refresh_spoke(&app, &notices, enter);
        }
    }

    #[tokio::test]
    async fn in_vim_one_typed_character_or_one_typed_and_deleted_again_leaves_the_prompt_unsaved_and_colon_q_is_refused_with_e37()
     {
        use crate::vim_conflict_tests::press;

        for (keys, text) in [("ix<Esc>", "xabc"), ("ix<BS><Esc>", "abc")] {
            let mut app = prompt_editor_over_a_session_jumplist("abc");
            press(&mut app, keys).await;
            assert_eq!(prompt_text(&app), text, "{keys}");
            assert!(
                app.prompt_editor_holds_unsaved_work(),
                "{keys}: a key changed the text, so the prompt is unsaved"
            );
            let notices = app.notifications.len();
            press(&mut app, ":q<CR>").await;
            assert!(
                app.prompt_creator_state.editing && app.prompt_editor_holds_unsaved_work(),
                "{keys}: :q does not close the unsaved prompt"
            );
            assert_eq!(prompt_text(&app), text, "{keys}: the text is whole");
            assert_eq!(app.notifications.len(), notices + 1, "{keys}: one notice");
            let notice = app.notifications.back().expect("a notice");
            assert_eq!(notice.message, E37_UNSAVED_PROMPT, "{keys}");
            assert_eq!(
                notice.kind,
                crate::types::NotificationKind::OperationFailed,
                "{keys}: E37 is an error, as before"
            );
        }
    }

    #[tokio::test]
    async fn in_vim_ctrl_o_after_i_and_esc_opens_its_session_over_the_prompt_creator_with_no_refusal()
     {
        use crate::vim_conflict_tests::press;

        let mut app = prompt_editor_over_a_session_jumplist("abc");
        press(&mut app, "i<Esc>").await;
        assert_the_prompt_is_saved(&app, "abc", "i and Esc");
        let pane_id = app.active_tab().focused_pane;
        let session_id = app.session_jumplist[0];
        let notices = notice_texts(&app);
        ctrl(&mut app, 'o').await;
        assert_eq!(app.jumplist_cursor, 0, "the jumplist cursor moved back");
        assert!(
            matches!(
                app.active_tab().layout.find_pane(pane_id),
                Some(Pane::SessionDetail { session_id: shown }) if *shown == session_id
            ),
            "the pane shows the session the jumplist names, over the prompt creator"
        );
        assert_eq!(notice_texts(&app), notices, "no refusal, no notice");
    }

    #[tokio::test]
    async fn in_vim_ctrl_o_after_one_typed_character_and_esc_is_refused_over_the_unsaved_prompt() {
        use crate::vim_conflict_tests::press;

        let mut app = prompt_editor_over_a_session_jumplist("abc");
        press(&mut app, "ix<Esc>").await;
        let before = jump_state(&app);
        ctrl(&mut app, 'o').await;
        assert_the_jump_was_refused_over_the_prompt(
            &app,
            &before,
            "xabc",
            "Ctrl-O after ix and Esc",
        );
    }

    #[tokio::test]
    async fn opening_the_prompt_creator_in_a_second_pane_after_i_and_esc_in_the_first_is_not_refused_and_resets_the_saved_prompt()
     {
        use crate::vim_conflict_tests::press;

        let mut app = prompt_editor_over_a_session_jumplist("abc");
        press(&mut app, "i<Esc>").await;
        assert_the_prompt_is_saved(&app, "abc", "i and Esc");
        let (second, _) = split_and_focus_the_second_pane(&mut app).await;
        let notices = notice_texts(&app);
        dispatch(&mut app, LcAction::OpenPromptCreator);
        assert!(
            matches!(
                app.active_tab().layout.find_pane(second),
                Some(Pane::PromptCreator)
            ),
            "the creator opens in the second pane: a prompt whose text did not change shuts nothing out"
        );
        assert!(
            !app.prompt_creator_state.editing && app.prompt_creator_viewer.is_none(),
            "and the one prompt editor is reset, as for a prompt no key reached"
        );
        assert_eq!(
            notice_texts(&app),
            notices,
            "neither the refusal nor the shown-again notice was raised"
        );
    }

    const UNSAVED_PROMPT_SHOWN_AGAIN: &str =
        "Unsaved prompt shown again: save it (Ctrl-S) or close it without saving (Ctrl-Q)";

    #[derive(Clone, Copy, Debug)]
    enum Over {
        Issues,
        Settings,
    }

    async fn dirty_prompt_in_the_creator_pane() -> (App, crate::types::PaneId) {
        use crate::vim_conflict_tests::press;

        let mut app = prompt_editor_over_a_session_jumplist("abc");
        press(&mut app, "Ax<Esc>").await;
        assert!(
            app.prompt_editor_holds_unsaved_work() && prompt_text(&app) == "abcx",
            "the prompt typed into through the key path is unsaved"
        );
        let creator = app.active_tab().focused_pane;
        (app, creator)
    }

    fn open_over_the_focused_pane(app: &mut App, over: Over) {
        let focused = app.active_tab().focused_pane;
        match over {
            Over::Issues => {
                let opened = app.open_or_focus_issues();
                assert_eq!(
                    opened, focused,
                    "the Issues workspace replaced the focused leaf: it did not focus another Issues pane"
                );
            }
            Over::Settings => dispatch(app, LcAction::OpenSettings),
        }
        let shown = app.active_tab().layout.find_pane(focused);
        let as_asked = match over {
            Over::Issues => matches!(shown, Some(Pane::Issues(_))),
            Over::Settings => matches!(shown, Some(Pane::Settings)),
        };
        assert!(as_asked, "{over:?} is written over the focused leaf");
    }

    fn close_what_is_over_the_focused_pane(app: &mut App, over: Over) {
        match over {
            Over::Issues => assert!(
                app.restore_pre_issues_pane(),
                "the focused Issues workspace is closed and the pane it replaced is back"
            ),
            Over::Settings => crate::settings_keys::close_settings(app),
        }
    }

    async fn assert_the_prompt_creator_opened_with_the_orphaned_prompt_shown(
        app: &mut App,
        pane_id: crate::types::PaneId,
        notices: usize,
        state: &str,
    ) {
        assert!(
            matches!(
                app.active_tab().layout.find_pane(pane_id),
                Some(Pane::PromptCreator)
            ),
            "{state}: the prompt creator opens in the focused pane"
        );
        assert!(
            app.prompt_creator_state.editing && app.prompt_creator_viewer.is_some(),
            "{state}: the prompt editor is open on the unsaved prompt no live pane could bring back"
        );
        assert_eq!(
            prompt_text(app),
            "abcx",
            "{state}: the prompt's text is whole"
        );
        assert!(
            app.prompt_editor_holds_unsaved_work(),
            "{state}: the prompt is still unsaved"
        );
        assert_eq!(
            app.notifications.len(),
            notices + 1,
            "{state}: exactly one notice was added"
        );
        let notice = app.notifications.back().expect("a notice");
        assert_eq!(notice.message, UNSAVED_PROMPT_SHOWN_AGAIN, "{state}");
        assert_eq!(
            notice.kind,
            crate::types::NotificationKind::Info,
            "{state}: the notice is a plain one, not an error"
        );
        let stub = connect_a_stub_daemon(app).await;
        ctrl(app, 's').await;
        assert_eq!(
            saves_sent(&stub),
            1,
            "{state}: Ctrl-S typed in the pane reaches the save"
        );
        assert_eq!(
            prompt_text(app),
            "abcx",
            "{state}: and the text is as it was"
        );
    }

    #[tokio::test]
    async fn the_prompt_creator_opens_again_after_the_issues_leaf_that_kept_a_dirty_prompt_is_closed()
     {
        let (mut app, creator) = dirty_prompt_in_the_creator_pane().await;
        open_over_the_focused_pane(&mut app, Over::Issues);
        assert!(
            matches!(
                app.pre_issues_panes.get(&creator),
                Some(Pane::PromptCreator)
            ),
            "the Issues workspace keeps the prompt creator under its leaf"
        );
        app.split_focused(crate::types::SplitDirection::Vertical);
        app.close_focused_pane();
        let left = app.active_tab().focused_pane;
        assert!(
            left != creator && app.active_tab().layout.find_pane(creator).is_none(),
            "close_focused_pane closed the Issues leaf and the focus is on the pane that is left"
        );
        assert!(
            app.prompt_editor_holds_unsaved_work(),
            "the unsaved prompt is still on the App, with no live pane to bring it back"
        );
        let notices = app.notifications.len();
        dispatch(&mut app, LcAction::OpenPromptCreator);
        assert_the_prompt_creator_opened_with_the_orphaned_prompt_shown(
            &mut app,
            left,
            notices,
            "the Issues leaf closed by close_focused_pane",
        )
        .await;

        let (mut app, creator) = dirty_prompt_in_the_creator_pane().await;
        open_over_the_focused_pane(&mut app, Over::Issues);
        let (second, _) = split_and_focus_the_second_pane(&mut app).await;
        app.close_other_panes();
        assert_eq!(
            app.active_tab().layout.leaf_ids(),
            vec![second],
            "close_other_panes left only the second pane: the Issues leaf {creator:?} is closed"
        );
        assert!(app.prompt_editor_holds_unsaved_work());
        let notices = app.notifications.len();
        dispatch(&mut app, LcAction::OpenPromptCreator);
        assert_the_prompt_creator_opened_with_the_orphaned_prompt_shown(
            &mut app,
            second,
            notices,
            "the Issues leaf closed by close_other_panes",
        )
        .await;
    }

    #[tokio::test]
    async fn the_prompt_creator_opens_again_after_ctrl_o_wrote_a_session_over_the_issues_or_settings_leaf_that_kept_a_dirty_prompt()
     {
        for over in [Over::Issues, Over::Settings] {
            let state = format!("Ctrl-O out of {over:?}");
            let (mut app, creator) = dirty_prompt_in_the_creator_pane().await;
            open_over_the_focused_pane(&mut app, over);
            let session_id = app.session_jumplist[0];
            ctrl(&mut app, 'o').await;
            assert!(
                matches!(
                    app.active_tab().layout.find_pane(creator),
                    Some(Pane::SessionDetail { session_id: shown }) if *shown == session_id
                ),
                "{state}: the leaf shows the session the jumplist names"
            );
            assert!(
                app.prompt_editor_holds_unsaved_work(),
                "{state}: the unsaved prompt is still on the App, with no live pane to bring it back"
            );
            let notices = app.notifications.len();
            dispatch(&mut app, LcAction::OpenPromptCreator);
            assert_the_prompt_creator_opened_with_the_orphaned_prompt_shown(
                &mut app, creator, notices, &state,
            )
            .await;
        }
    }

    #[tokio::test]
    async fn opening_the_prompt_creator_in_a_second_pane_is_refused_while_a_live_issues_leaf_keeps_the_dirty_prompt_and_closing_it_gives_the_prompt_back()
     {
        assert_a_second_creator_is_refused_and_closing_gives_the_prompt_back(
            "under a live Issues leaf",
            &[Over::Issues],
        )
        .await;
    }

    #[tokio::test]
    async fn opening_the_prompt_creator_in_a_second_pane_is_refused_while_a_live_settings_leaf_keeps_the_dirty_prompt_and_closing_it_gives_the_prompt_back()
     {
        assert_a_second_creator_is_refused_and_closing_gives_the_prompt_back(
            "under a live Settings leaf",
            &[Over::Settings],
        )
        .await;
    }

    #[tokio::test]
    async fn opening_the_prompt_creator_in_a_second_pane_is_refused_while_settings_opened_over_an_issues_leaf_keeps_the_dirty_prompt_and_closing_both_gives_the_prompt_back()
     {
        assert_a_second_creator_is_refused_and_closing_gives_the_prompt_back(
            "under Settings opened over the Issues leaf",
            &[Over::Issues, Over::Settings],
        )
        .await;
    }

    async fn assert_a_second_creator_is_refused_and_closing_gives_the_prompt_back(
        state: &str,
        opened: &[Over],
    ) {
        let (mut app, creator) = dirty_prompt_in_the_creator_pane().await;
        for over in opened {
            open_over_the_focused_pane(&mut app, *over);
        }
        let (second, pane) = split_and_focus_the_second_pane(&mut app).await;
        let notices = app.notifications.len();
        dispatch(&mut app, LcAction::OpenPromptCreator);
        assert_eq!(
            app.active_tab().layout.find_pane(second),
            Some(&pane),
            "{state}: the second pane is as it was: no second prompt creator opened"
        );
        assert!(
            app.prompt_creator_state.editing && app.prompt_editor_holds_unsaved_work(),
            "{state}: the one prompt editor is still open and unsaved"
        );
        assert_eq!(
            prompt_text(&app),
            "abcx",
            "{state}: the viewer holds the text"
        );
        assert_eq!(app.notifications.len(), notices + 1, "{state}: one notice");
        assert_eq!(
            app.notifications
                .back()
                .map(|notice| notice.message.as_str()),
            Some(UNSAVED_PROMPT_BLOCKS_A_SECOND_CREATOR),
            "{state}"
        );

        app.focus_neighbor(crate::app::NavDirection::Left);
        assert_eq!(
            app.active_tab().focused_pane,
            creator,
            "{state}: the focus is back on the leaf that keeps the prompt creator"
        );
        for over in opened.iter().rev() {
            close_what_is_over_the_focused_pane(&mut app, *over);
        }
        assert!(
            matches!(
                app.active_tab().layout.find_pane(creator),
                Some(Pane::PromptCreator)
            ),
            "{state}: closing what was opened over it shows the prompt creator again"
        );
        assert!(
            app.prompt_creator_state.editing && app.prompt_editor_holds_unsaved_work(),
            "{state}: with the prompt editor open and unsaved"
        );
        assert_eq!(prompt_text(&app), "abcx", "{state}: and the text as typed");
    }

    #[tokio::test]
    async fn a_stale_issues_slot_that_names_the_prompt_creator_beside_a_live_issues_leaf_that_keeps_a_session_list_does_not_shut_the_prompt_creator_out()
     {
        let (mut app, creator) = dirty_prompt_in_the_creator_pane().await;
        open_over_the_focused_pane(&mut app, Over::Issues);
        ctrl(&mut app, 'o').await;
        assert!(
            matches!(
                app.active_tab().layout.find_pane(creator),
                Some(Pane::SessionDetail { .. })
            ),
            "Ctrl-O wrote a session detail over the Issues leaf"
        );
        assert!(
            matches!(
                app.pre_issues_panes.get(&creator),
                Some(Pane::PromptCreator)
            ),
            "the slot of that leaf still names the prompt creator: it is stale"
        );
        app.split_focused(crate::types::SplitDirection::Vertical);
        app.focus_neighbor(crate::app::NavDirection::Right);
        let second = app.active_tab().focused_pane;
        assert_ne!(second, creator, "the focus is on the second pane");
        open_over_the_focused_pane(&mut app, Over::Issues);
        assert!(
            matches!(
                app.pre_issues_panes.get(&second),
                Some(Pane::SessionList { .. })
            ),
            "the live Issues leaf keeps a session list, not the prompt creator"
        );
        assert!(app.prompt_editor_holds_unsaved_work());
        let notices = app.notifications.len();
        dispatch(&mut app, LcAction::OpenPromptCreator);
        assert_the_prompt_creator_opened_with_the_orphaned_prompt_shown(
            &mut app,
            second,
            notices,
            "a stale slot beside a live Issues leaf that keeps a session list",
        )
        .await;
    }

    #[test]
    fn opening_the_prompt_creator_when_the_focused_pane_id_names_no_leaf_writes_no_pane_and_raises_no_shown_again_notice()
     {
        let mut app = crate::app::app_test_helpers::with_session_list(1);
        open_the_prompt_editor(&mut app, "abc");
        app.prompt_creator_viewer
            .as_mut()
            .expect("the prompt editor holds a viewer")
            .dirty = true;
        let missing = app.alloc_pane_id();
        app.active_tab_mut().focused_pane = missing;
        assert!(
            app.active_tab().layout.find_pane(missing).is_none(),
            "the tab's focused pane id names no leaf"
        );
        assert!(
            app.opening_the_prompt_creator_shows_an_unsaved_prompt_again(),
            "an unsaved prompt no live leaf brings back: the state the notice is for"
        );
        let leaves = app.active_tab().layout.leaf_ids();
        let notices: Vec<String> = app
            .notifications
            .iter()
            .map(|notice| notice.message.clone())
            .collect();
        dispatch(&mut app, LcAction::OpenPromptCreator);
        assert_eq!(
            app.active_tab().layout.leaf_ids(),
            leaves,
            "the layout has the leaves it had"
        );
        assert!(
            !leaves.into_iter().any(|id| matches!(
                app.active_tab().layout.find_pane(id),
                Some(Pane::PromptCreator)
            )),
            "no pane was written: no leaf shows the prompt creator"
        );
        assert_eq!(
            app.notifications
                .iter()
                .map(|notice| notice.message.clone())
                .collect::<Vec<_>>(),
            notices,
            "no notice: the prompt was not shown again"
        );
        assert!(
            app.prompt_creator_state.editing && app.prompt_editor_holds_unsaved_work(),
            "the unsaved prompt is still on the App"
        );
        assert_eq!(prompt_text(&app), "abc", "with its text");
    }
}
