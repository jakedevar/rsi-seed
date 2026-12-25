//! New-session prompt: `?` help, the settings side, header chips, the clean
//! mode row.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use crate::action_registry::{HelpOrigin, OverlayHelpClass};
use crate::client::DaemonClient;
use crate::overlay::handle_overlay_key;
use crate::state::{DevState, PersistedState};
use crate::types::{OverlayState, Pane, PopupMode, PromptLaunchSettings};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use rsi_common::types::SessionProvider;
use rsi_tui_base::textarea_cursor::CursorPos;
use std::path::PathBuf;

fn test_app_at(socket_path: PathBuf) -> App {
    DevState::clear();
    PersistedState::default().save();
    let mut app = App::new(DaemonClient::new(socket_path));
    if let Some(Pane::SessionList {
        selected_index,
        selected_session,
        ..
    }) = app.focused_pane_mut()
    {
        *selected_index = 0;
        *selected_session = None;
    }
    app
}

fn test_app() -> App {
    test_app_at(PathBuf::from("/tmp/test.sock"))
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn ctrl(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::CONTROL)
}

async fn press(app: &mut App, event: KeyEvent) {
    handle_overlay_key(app, event).await;
}

async fn type_text(app: &mut App, text: &str) {
    for c in text.chars() {
        press(app, key(KeyCode::Char(c))).await;
    }
}

fn focused_prompt(app: &App) -> &OverlayState {
    app.focused_input_overlay().expect("prompt is open")
}

fn launch(app: &App) -> &PromptLaunchSettings {
    match focused_prompt(app) {
        OverlayState::Prompt { launch, .. } => launch,
        _ => panic!("focused overlay is a prompt"),
    }
}

fn prompt_text(app: &App) -> String {
    match focused_prompt(app) {
        OverlayState::Prompt { surface, .. } => surface.textarea.lines().join("\n"),
        _ => panic!("focused overlay is a prompt"),
    }
}

fn prompt_mode(app: &App) -> PopupMode {
    match focused_prompt(app) {
        OverlayState::Prompt { surface, .. } => surface.mode,
        _ => panic!("focused overlay is a prompt"),
    }
}

fn sandbox_enabled(app: &App) -> bool {
    match focused_prompt(app) {
        OverlayState::Prompt {
            sandbox_enabled, ..
        } => *sandbox_enabled,
        _ => panic!("focused overlay is a prompt"),
    }
}

fn selected(app: &App) -> Option<LaunchSettingRow> {
    match focused_prompt(app) {
        OverlayState::Prompt {
            purpose, launch, ..
        } => setting_rows(purpose).get(launch.selected).copied(),
        _ => None,
    }
}

/// Render the overlay layer and return one string per screen row. The
/// prompt's working directory is pinned so header widths are stable.
fn render_rows(app: &mut App) -> Vec<String> {
    for overlay in &mut app.input_overlays {
        if let OverlayState::Prompt { working_dir, .. } = overlay {
            *working_dir = PathBuf::from("/tmp");
        }
    }
    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(140, 40)).expect("terminal");
    terminal
        .draw(|frame| crate::ui::overlay::render_overlay(frame, frame.area(), app))
        .expect("draw");
    let buffer = terminal.backend().buffer().clone();
    (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
        })
        .collect()
}

fn row_containing<'a>(rows: &'a [String], needle: &str) -> &'a str {
    rows.iter()
        .find(|row| row.contains(needle))
        .unwrap_or_else(|| panic!("a row contains {needle:?}:\n{}", rows.join("\n")))
}

fn claude_app() -> App {
    let mut app = test_app();
    app.selected_provider = SessionProvider::Claude;
    app.selected_model = Some("claude-opus-5".to_string());
    app.selected_effort = None;
    app
}

// === `?` help =================================================================

#[tokio::test]
async fn question_mark_in_normal_mode_opens_prompt_help_and_restores_the_draft() {
    let mut app = test_app();
    crate::overlay::open_blank_popup(&mut app);
    type_text(&mut app, "draft").await;
    press(&mut app, key(KeyCode::Esc)).await;

    press(&mut app, key(KeyCode::Char('?'))).await;
    assert!(matches!(
        app.overlay,
        OverlayState::KeybindingsHelp {
            origin: HelpOrigin::OverlayClass(OverlayHelpClass::LaunchPrompt),
            ..
        }
    ));
    let help = crate::ui::overlay::keybindings_help::contextual_lines(&app, "")
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    for entry in [
        "New Session Prompt",
        "Launch the session",
        "Flip to launch settings",
        "Cycle effort level",
        "Toggle sandbox",
        "Close and keep the draft",
    ] {
        assert!(help.contains(entry), "help lists {entry:?}:\n{help}");
    }

    // `?` closes help again and the prompt is exactly where it was.
    press(&mut app, key(KeyCode::Char('?'))).await;
    assert!(matches!(app.overlay, OverlayState::None));
    assert_eq!(prompt_text(&app), "draft");
    assert_eq!(prompt_mode(&app), PopupMode::Normal);
}

#[tokio::test]
async fn shifted_question_mark_also_opens_help() {
    let mut app = test_app();
    crate::overlay::open_blank_popup(&mut app);
    press(&mut app, key(KeyCode::Esc)).await;
    press(
        &mut app,
        KeyEvent::new(KeyCode::Char('?'), KeyModifiers::SHIFT),
    )
    .await;
    assert!(matches!(app.overlay, OverlayState::KeybindingsHelp { .. }));
}

#[tokio::test]
async fn question_mark_is_text_in_insert_mode_and_a_target_after_f() {
    let mut app = test_app();
    crate::overlay::open_blank_popup(&mut app);
    type_text(&mut app, "a?b").await;
    assert_eq!(prompt_text(&app), "a?b");
    assert!(matches!(app.overlay, OverlayState::None));

    // `f?` completes a char search instead of opening help.
    press(&mut app, key(KeyCode::Esc)).await;
    press(&mut app, key(KeyCode::Char('0'))).await;
    press(&mut app, key(KeyCode::Char('f'))).await;
    press(&mut app, key(KeyCode::Char('?'))).await;
    assert!(matches!(app.overlay, OverlayState::None));
    match focused_prompt(&app) {
        OverlayState::Prompt { surface, .. } => assert_eq!(surface.textarea.cursor_pos(), (0, 1)),
        _ => unreachable!(),
    }
}

#[tokio::test]
async fn continue_prompt_question_mark_opens_continue_help() {
    let mut app = crate::app::app_test_helpers::with_session_list(1);
    let session_id = app.selected_session_id().expect("fixture session");
    crate::overlay::open_continue_popup(&mut app, session_id);
    press(&mut app, key(KeyCode::Esc)).await;
    press(&mut app, key(KeyCode::Char('?'))).await;
    assert!(matches!(
        app.overlay,
        OverlayState::KeybindingsHelp {
            origin: HelpOrigin::OverlayClass(OverlayHelpClass::ContinuePrompt),
            ..
        }
    ));
    press(&mut app, key(KeyCode::Char('?'))).await;
    assert!(matches!(
        &app.overlay,
        OverlayState::Prompt {
            purpose: PromptPurpose::ContinueSession(id),
            launch,
            ..
        } if *id == session_id && !launch.open
    ));
}

// === Flipping =================================================================

#[tokio::test]
async fn ctrl_o_flips_from_insert_mode_and_keeps_typing_where_it_left_off() {
    let mut app = test_app();
    crate::overlay::open_blank_popup(&mut app);
    type_text(&mut app, "abc").await;

    press(&mut app, ctrl(KeyCode::Char('o'))).await;
    assert!(launch(&app).open);
    // Plain keys on the settings side never reach the hidden text.
    type_text(&mut app, "xd").await;
    assert_eq!(prompt_text(&app), "abc");

    press(&mut app, ctrl(KeyCode::Char('o'))).await;
    assert!(!launch(&app).open);
    assert_eq!(prompt_mode(&app), PopupMode::Insert);
    type_text(&mut app, "d").await;
    assert_eq!(prompt_text(&app), "abcd");
}

#[tokio::test]
async fn tab_flips_in_normal_mode_and_esc_flips_back() {
    let mut app = test_app();
    crate::overlay::open_blank_popup(&mut app);
    press(&mut app, key(KeyCode::Esc)).await;

    press(&mut app, key(KeyCode::Tab)).await;
    assert!(launch(&app).open);
    press(&mut app, key(KeyCode::Esc)).await;
    assert!(!launch(&app).open);
    assert_eq!(
        app.input_overlays.len(),
        1,
        "flipping back keeps the prompt"
    );
    assert_eq!(prompt_mode(&app), PopupMode::Normal);

    press(&mut app, key(KeyCode::Tab)).await;
    assert!(launch(&app).open);
    press(&mut app, key(KeyCode::Tab)).await;
    assert!(!launch(&app).open);
}

#[tokio::test]
async fn regular_slot_prompt_flips_and_routes_settings_keys() {
    let mut app = claude_app();
    app.poll.sandbox_supported = true;
    crate::overlay::open_blank_popup(&mut app);
    app.overlay = app.input_overlays.pop().expect("prompt");

    press(&mut app, ctrl(KeyCode::Char('o'))).await;
    press(&mut app, key(KeyCode::Char('j'))).await;
    press(&mut app, key(KeyCode::Char('j'))).await;
    press(&mut app, key(KeyCode::Char(' '))).await;
    assert!(matches!(
        &app.overlay,
        OverlayState::Prompt {
            launch,
            sandbox_enabled: false,
            ..
        } if launch.open && launch.selected == 2
    ));
}

#[tokio::test]
async fn continue_prompt_has_no_settings_side() {
    let mut app = crate::app::app_test_helpers::with_session_list(1);
    let session_id = app.selected_session_id().expect("fixture session");
    crate::overlay::open_continue_popup(&mut app, session_id);
    press(&mut app, ctrl(KeyCode::Char('o'))).await;
    assert!(matches!(
        &app.overlay,
        OverlayState::Prompt { launch, .. } if !launch.open
    ));
}

// === Settings rows ============================================================

#[tokio::test]
async fn settings_rows_change_model_effort_and_sandbox() {
    let mut app = claude_app();
    app.poll.sandbox_supported = true;
    crate::overlay::open_blank_popup(&mut app);
    press(&mut app, ctrl(KeyCode::Char('o'))).await;
    assert_eq!(selected(&app), Some(LaunchSettingRow::Model));

    press(&mut app, key(KeyCode::Char('j'))).await;
    assert_eq!(selected(&app), Some(LaunchSettingRow::Effort));
    press(&mut app, key(KeyCode::Char('l'))).await;
    assert_eq!(app.selected_effort.as_deref(), Some("xhigh"));
    press(&mut app, key(KeyCode::Right)).await;
    assert_eq!(app.selected_effort.as_deref(), Some("max"));
    press(&mut app, key(KeyCode::Char('h'))).await;
    press(&mut app, key(KeyCode::Left)).await;
    assert_eq!(app.selected_effort.as_deref(), Some("high"));

    press(&mut app, key(KeyCode::Down)).await;
    assert_eq!(selected(&app), Some(LaunchSettingRow::Sandbox));
    assert!(sandbox_enabled(&app));
    press(&mut app, key(KeyCode::Char(' '))).await;
    assert!(!sandbox_enabled(&app));
    press(&mut app, key(KeyCode::Enter)).await;
    assert!(sandbox_enabled(&app));

    press(&mut app, key(KeyCode::Char('g'))).await;
    assert_eq!(selected(&app), Some(LaunchSettingRow::Model));
    press(&mut app, key(KeyCode::Enter)).await;
    assert!(matches!(
        focused_prompt(&app),
        OverlayState::Prompt { model_dropdown, .. } if model_dropdown.open
    ));
    assert!(app.needs_model_refresh);
}

#[tokio::test]
async fn backward_effort_from_the_implicit_default_steps_below_it() {
    let mut app = claude_app();
    crate::overlay::open_blank_popup(&mut app);
    press(&mut app, ctrl(KeyCode::Char('o'))).await;
    press(&mut app, key(KeyCode::Char('j'))).await;
    press(&mut app, key(KeyCode::Char('h'))).await;
    assert_eq!(app.selected_effort.as_deref(), Some("high"));
}

#[tokio::test]
async fn sandbox_row_reports_missing_daemon_support() {
    let mut app = test_app();
    crate::overlay::open_blank_popup(&mut app);
    press(&mut app, ctrl(KeyCode::Char('o'))).await;
    press(&mut app, key(KeyCode::Char('j'))).await;
    press(&mut app, key(KeyCode::Char('j'))).await;
    press(&mut app, key(KeyCode::Char(' '))).await;
    assert!(sandbox_enabled(&app), "unsupported sandbox is not toggled");
    assert!(
        app.notifications
            .iter()
            .any(|notification| notification.message.contains("Sandbox unavailable"))
    );
}

#[tokio::test]
async fn settings_side_keeps_launch_chords_and_swallows_text_tools() {
    let mut app = claude_app();
    app.poll.sandbox_supported = true;
    crate::overlay::open_blank_popup(&mut app);
    type_text(&mut app, "keep").await;
    press(&mut app, ctrl(KeyCode::Char('o'))).await;

    press(&mut app, ctrl(KeyCode::Char('e'))).await;
    assert_eq!(app.selected_effort.as_deref(), Some("xhigh"));
    press(&mut app, ctrl(KeyCode::Char('b'))).await;
    assert!(!sandbox_enabled(&app));
    // Text tools would act on hidden text; the settings side ignores them.
    press(&mut app, ctrl(KeyCode::Char('w'))).await;
    press(&mut app, key(KeyCode::Backspace)).await;
    assert_eq!(prompt_text(&app), "keep");
    assert!(launch(&app).open);

    // Ctrl+Q still closes the prompt and keeps the draft.
    press(&mut app, ctrl(KeyCode::Char('q'))).await;
    assert!(app.input_overlays.is_empty());
    assert_eq!(app.blank_draft, vec!["keep".to_string()]);
}

/// Words of a rendered row with the popup's border glyphs removed.
fn row_words(row: &str) -> Vec<&str> {
    row.split_whitespace()
        .filter(|word| !word.chars().all(|c| matches!(c, '│' | '┃' | '║')))
        .collect()
}

#[tokio::test]
async fn mode_row_holds_the_mode_the_launch_keys_and_a_help_pointer() {
    let mut app = claude_app();
    app.poll.sandbox_supported = true;
    crate::overlay::open_blank_popup(&mut app);

    // Insert mode: `?` types text, so the row is the mode badge and the launch
    // keys, with no pointer.
    let rows = render_rows(&mut app);
    let words = row_words(row_containing(&rows, " INSERT "));
    assert_eq!(words.first(), Some(&"INSERT"));
    assert!(words.contains(&"Ctrl-Enter"), "{words:?}");
    assert!(words.contains(&"Ctrl-T"), "{words:?}");
    assert!(!words.contains(&"help"), "{words:?}");

    // Normal mode: the badge, the launch keys and the pointer to `?` help.
    press(&mut app, key(KeyCode::Esc)).await;
    let rows = render_rows(&mut app);
    let words = row_words(row_containing(&rows, " NORMAL "));
    assert_eq!(words.first(), Some(&"NORMAL"));
    assert!(words.contains(&"Ctrl-Enter"), "{words:?}");
    assert_eq!(words[words.len() - 2..], ["?", "help"], "{words:?}");

    // A half-typed command keeps `?` as its argument, so no pointer shows.
    press(&mut app, key(KeyCode::Char('d'))).await;
    let rows = render_rows(&mut app);
    let words = row_words(row_containing(&rows, " d... "));
    assert_eq!(words.first(), Some(&"d..."));
    assert!(words.contains(&"Ctrl-Enter"), "{words:?}");
    assert!(!words.contains(&"help"), "{words:?}");
}

#[tokio::test]
async fn header_shows_effort_level_and_sandbox_chips() {
    let mut app = claude_app();
    app.poll.sandbox_supported = true;
    crate::overlay::open_blank_popup(&mut app);

    let rows = render_rows(&mut app);
    let header = row_containing(&rows, "cwd: ");
    assert!(header.contains("claude-opus-5"), "{header}");
    assert!(
        header.contains("xhigh"),
        "implicit default effort: {header}"
    );
    assert!(header.contains("⊡ sandbox"), "{header}");

    press(&mut app, ctrl(KeyCode::Char('b'))).await;
    let rows = render_rows(&mut app);
    let header = row_containing(&rows, "cwd: ");
    assert!(header.contains("⊡ no sandbox"), "{header}");
}

#[tokio::test]
async fn settings_side_renders_rows_selection_and_description() {
    let mut app = claude_app();
    app.poll.sandbox_supported = true;
    crate::overlay::open_blank_popup(&mut app);
    press(&mut app, ctrl(KeyCode::Char('o'))).await;

    let rows = render_rows(&mut app);
    assert!(row_containing(&rows, " SETTINGS ").contains("? help"));
    assert!(row_containing(&rows, "▸ Model").contains("claude-opus-5"));
    assert!(row_containing(&rows, "Effort").contains("xhigh (default)"));
    assert!(row_containing(&rows, "Sandbox").contains("⊡ on"));
    row_containing(&rows, LaunchSettingRow::Model.description());

    press(&mut app, key(KeyCode::Char('G'))).await;
    let rows = render_rows(&mut app);
    assert!(row_containing(&rows, "▸ Sandbox").contains("⊡ on"));
    row_containing(&rows, LaunchSettingRow::Sandbox.description());
}

// === Harness effort (#1320 / hub #7112) =======================================

fn harness_app(provider: SessionProvider, model: &str) -> App {
    let mut app = test_app();
    app.selected_provider = provider;
    app.selected_model = Some(model.to_string());
    app.selected_effort = None;
    app
}

fn route_ladder(app: &mut App, provider: SessionProvider, model: &str, levels: &[&str]) {
    let entry = rsi_common::model_utils::ModelEffortCapabilities {
        model: model.to_string(),
        supported_efforts: levels.iter().map(|level| (*level).to_string()).collect(),
        default_effort: None,
    };
    app.model_effort_capabilities
        .entry(provider)
        .or_default()
        .push(entry);
}

async fn open_effort_row(app: &mut App) {
    crate::overlay::open_blank_popup(app);
    press(app, ctrl(KeyCode::Char('o'))).await;
    press(app, key(KeyCode::Char('j'))).await;
    assert_eq!(selected(app), Some(LaunchSettingRow::Effort));
}

#[tokio::test]
async fn a_harness_claude_model_steps_one_effort_level_per_press_and_keeps_it() {
    let mut app = harness_app(SessionProvider::Harness, "claude-opus-5-5");
    app.selected_effort = Some("low".to_string());
    open_effort_row(&mut app).await;

    for (code, expected) in [
        (KeyCode::Char('l'), "medium"),
        (KeyCode::Char('l'), "high"),
        (KeyCode::Char('h'), "medium"),
        (KeyCode::Char('h'), "low"),
    ] {
        press(&mut app, key(code)).await;
        assert_eq!(app.selected_effort.as_deref(), Some(expected));
    }

    // Moving between rows never rewrites the choice.
    press(&mut app, key(KeyCode::Char('l'))).await;
    press(&mut app, key(KeyCode::Char('j'))).await;
    press(&mut app, key(KeyCode::Char('k'))).await;
    assert_eq!(app.selected_effort.as_deref(), Some("medium"));
    let rows = render_rows(&mut app);
    assert!(row_containing(&rows, "Effort").contains("medium"));
}

#[tokio::test]
async fn a_harness_route_offers_exactly_the_levels_its_ladder_reports() {
    let mut app = harness_app(SessionProvider::Harness, "gpt-5.6-sol");
    route_ladder(
        &mut app,
        SessionProvider::Harness,
        "gpt-5.6-sol",
        &["low", "medium", "high"],
    );
    open_effort_row(&mut app).await;

    for expected in ["low", "medium", "high", "low"] {
        press(&mut app, key(KeyCode::Char('l'))).await;
        assert_eq!(app.selected_effort.as_deref(), Some(expected));
    }
    press(&mut app, key(KeyCode::Char('h'))).await;
    assert_eq!(app.selected_effort.as_deref(), Some("high"));
}

#[tokio::test]
async fn a_harness_model_with_no_effort_says_so_instead_of_a_dead_row() {
    let mut app = harness_app(SessionProvider::Harness, "mercury-2");
    route_ladder(&mut app, SessionProvider::Harness, "mercury-2", &[]);
    app.selected_effort = Some("high".to_string());
    open_effort_row(&mut app).await;

    press(&mut app, key(KeyCode::Char('l'))).await;
    assert_eq!(app.selected_effort, None);
    let rows = render_rows(&mut app);
    assert!(row_containing(&rows, "Effort").contains("not adjustable for this model"));
}

#[tokio::test]
async fn an_openrouter_harness_model_steps_through_low_medium_high() {
    let mut app = harness_app(SessionProvider::OpenRouter, "openai/gpt-5.6-sol");
    open_effort_row(&mut app).await;

    for expected in ["low", "medium", "high", "low"] {
        press(&mut app, key(KeyCode::Char('l'))).await;
        assert_eq!(app.selected_effort.as_deref(), Some(expected));
    }
}

#[test]
fn switching_a_harness_model_keeps_a_supported_effort_else_the_nearest_level() {
    let mut app = harness_app(SessionProvider::Harness, "claude-opus-5-5");
    route_ladder(
        &mut app,
        SessionProvider::Harness,
        "gpt-5.6-sol",
        &["low", "medium", "high"],
    );
    route_ladder(&mut app, SessionProvider::Harness, "mercury-2", &[]);

    // A level both models carry survives the switch.
    app.selected_effort = Some("medium".to_string());
    app.reconcile_model_effort(SessionProvider::Harness, "gpt-5.6-sol");
    assert_eq!(app.selected_effort.as_deref(), Some("medium"));

    // `xhigh` is not on the new ladder: the nearest level, never a reset to
    // the model's default or top.
    app.selected_effort = Some("xhigh".to_string());
    app.reconcile_model_effort(SessionProvider::Harness, "gpt-5.6-sol");
    assert_eq!(app.selected_effort.as_deref(), Some("high"));

    // A model with no ladder takes no effort at all.
    app.reconcile_model_effort(SessionProvider::Harness, "mercury-2");
    assert_eq!(app.selected_effort, None);

    // Back to a ladder that offers it, a lower level is kept as chosen.
    app.selected_effort = Some("low".to_string());
    app.reconcile_model_effort(SessionProvider::Harness, "claude-opus-5-5");
    assert_eq!(app.selected_effort.as_deref(), Some("low"));
}

#[test]
fn the_sandbox_row_names_the_seed_branch_prefix() {
    assert_eq!(
        LaunchSettingRow::Sandbox.description(),
        format!(
            "Run in its own git worktree on a {}/<session> branch.",
            rsi_common::identity::BRANCH_PREFIX
        )
    );
}

// === Seed daemon: the sandbox is always on ====================================

/// An app on a socket whose daemon listed its served methods, as a seed
/// daemon does. Each test uses its own socket path (the list is kept per
/// socket) and forgets it when done.
fn seed_daemon_app(socket: &str) -> (App, PathBuf) {
    let socket = PathBuf::from(socket);
    crate::served_methods::record_served_methods(
        &socket,
        Some(["ListSessions".to_string()].into_iter().collect()),
    );
    let mut app = test_app_at(socket.clone());
    app.selected_provider = SessionProvider::Claude;
    app.selected_model = Some("claude-opus-5".to_string());
    app.selected_effort = None;
    (app, socket)
}

const SANDBOX_FIXED_LINE: &str = "Sandbox is always on for this daemon";

fn notified(app: &App, text: &str) -> bool {
    app.notifications
        .iter()
        .any(|notification| notification.message.contains(text))
}

#[tokio::test]
async fn a_seed_daemon_shows_the_sandbox_chip_and_row_as_fixed_on() {
    let (mut app, socket) = seed_daemon_app("/nonexistent/sandbox-fixed/chip-and-row.sock");
    assert!(
        !app.poll.sandbox_supported,
        "the capability is not advertised"
    );
    crate::overlay::open_blank_popup(&mut app);

    let rows = render_rows(&mut app);
    let header = row_containing(&rows, "cwd: ");
    assert!(header.contains("⊡ sandbox (always)"), "{header}");

    press(&mut app, ctrl(KeyCode::Char('o'))).await;
    let rows = render_rows(&mut app);
    let row = row_containing(&rows, "Sandbox");
    assert!(row.contains("⊡ on"), "{row}");
    assert!(row.contains("always on for this daemon"), "{row}");
    crate::served_methods::forget_served_methods(&socket);
}

#[tokio::test]
async fn a_seed_daemon_toggle_from_the_settings_row_says_it_is_always_on() {
    let (mut app, socket) = seed_daemon_app("/nonexistent/sandbox-fixed/row-toggle.sock");
    crate::overlay::open_blank_popup(&mut app);
    press(&mut app, ctrl(KeyCode::Char('o'))).await;
    press(&mut app, key(KeyCode::Char('j'))).await;
    press(&mut app, key(KeyCode::Char('j'))).await;
    assert_eq!(selected(&app), Some(LaunchSettingRow::Sandbox));
    press(&mut app, key(KeyCode::Char(' '))).await;

    assert!(sandbox_enabled(&app), "the sandbox stays on");
    assert!(notified(&app, SANDBOX_FIXED_LINE));
    assert!(!notified(&app, "Sandbox unavailable"));
    crate::served_methods::forget_served_methods(&socket);
}

#[tokio::test]
async fn a_seed_daemon_ctrl_b_says_it_is_always_on_in_both_prompt_slots() {
    let (mut app, socket) = seed_daemon_app("/nonexistent/sandbox-fixed/ctrl-b.sock");
    crate::overlay::open_blank_popup(&mut app);
    press(&mut app, ctrl(KeyCode::Char('b'))).await;
    assert!(
        sandbox_enabled(&app),
        "stacked prompt: the sandbox stays on"
    );
    assert!(notified(&app, SANDBOX_FIXED_LINE));

    let mut app = {
        let mut other = test_app_at(socket.clone());
        other.selected_provider = SessionProvider::Claude;
        other.selected_model = Some("claude-opus-5".to_string());
        other
    };
    crate::overlay::open_blank_popup(&mut app);
    app.overlay = app.input_overlays.pop().expect("prompt");
    press(&mut app, ctrl(KeyCode::Char('b'))).await;
    assert!(matches!(
        &app.overlay,
        OverlayState::Prompt {
            sandbox_enabled: true,
            ..
        }
    ));
    assert!(notified(&app, SANDBOX_FIXED_LINE));
    crate::served_methods::forget_served_methods(&socket);
}

#[tokio::test]
async fn a_daemon_without_a_served_list_keeps_the_unchanged_sandbox_paths() {
    let mut app = test_app_at(PathBuf::from("/nonexistent/sandbox-fixed/no-list.sock"));
    assert!(!app.sandbox_fixed_on());
    crate::overlay::open_blank_popup(&mut app);
    press(&mut app, ctrl(KeyCode::Char('o'))).await;
    press(&mut app, key(KeyCode::Char('j'))).await;
    press(&mut app, key(KeyCode::Char('j'))).await;
    press(&mut app, key(KeyCode::Char(' '))).await;
    assert!(notified(&app, "Sandbox unavailable"));
    assert!(!notified(&app, SANDBOX_FIXED_LINE));

    app.poll.sandbox_supported = true;
    press(&mut app, key(KeyCode::Char(' '))).await;
    assert!(
        !sandbox_enabled(&app),
        "a daemon with support still toggles"
    );
}
