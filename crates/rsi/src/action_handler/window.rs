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
            let tab = &mut app.tabs[app.active_tab];
            let focused = tab.focused_pane;
            if let Some(pane) = tab.layout.find_pane_mut(focused) {
                if matches!(pane, Pane::PromptCreator) {
                    crate::prompt_creator_keys::close_prompt_creator(app);
                } else {
                    app.pre_prompt_creator_pane = Some(pane.clone());
                    *pane = Pane::PromptCreator;
                    // The prompt list loads asynchronously right after this
                    // dispatch (`dispatch_lc_action`).
                    app.prompt_creator_state.editing = false;
                    app.prompt_creator_viewer = None;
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

    #[tokio::test]
    async fn a_jumplist_chord_is_refused_over_a_dirty_prompt_in_vim_insert_mode_and_at_rest() {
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
            assert_the_jump_was_refused_over_the_prompt(&app, &before, "abcx", &state);
            assert_eq!(prompt_mode(&app), PopupMode::Insert, "{state}");
            press(&mut app, "y").await;
            assert_eq!(
                prompt_text(&app),
                "abcxy",
                "{state}: the next character lands in the prompt"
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
    async fn opening_the_prompt_creator_in_a_second_pane_resets_a_clean_prompt_and_one_no_pane_holds_as_before()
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
        let notices = app.notifications.len();
        dispatch(&mut app, LcAction::OpenPromptCreator);
        assert!(
            matches!(
                app.active_tab().layout.find_pane(focused),
                Some(Pane::PromptCreator)
            ),
            "an unsaved prompt no pane holds does not shut the prompt creator out"
        );
        assert!(!app.prompt_creator_state.editing && app.prompt_creator_viewer.is_none());
        assert_eq!(app.notifications.len(), notices, "no notice");
    }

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

    fn assert_the_prompt_creator_opened_and_the_orphaned_prompt_was_reset(
        app: &App,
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
            !app.prompt_creator_state.editing && app.prompt_creator_viewer.is_none(),
            "{state}: the unsaved prompt no live pane could bring back is reset"
        );
        assert_eq!(app.notifications.len(), notices, "{state}: no notice");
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
        assert_the_prompt_creator_opened_and_the_orphaned_prompt_was_reset(
            &app,
            left,
            notices,
            "the Issues leaf closed by close_focused_pane",
        );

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
        assert_the_prompt_creator_opened_and_the_orphaned_prompt_was_reset(
            &app,
            second,
            notices,
            "the Issues leaf closed by close_other_panes",
        );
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
            assert_the_prompt_creator_opened_and_the_orphaned_prompt_was_reset(
                &app, creator, notices, &state,
            );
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
        assert_the_prompt_creator_opened_and_the_orphaned_prompt_was_reset(
            &app,
            second,
            notices,
            "a stale slot beside a live Issues leaf that keeps a session list",
        );
    }
}
