//! Tests for overlay input handling.

use super::*;
use crate::client::DaemonClient;
use crate::state::{DevState, PersistedState};
use crate::types::{OverlayState, Pane, PopupMode};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use rsi_common::types::{Recurrence, ScheduleSpec, ScheduledJob, WakeMode};
use std::path::PathBuf;
use uuid::Uuid;

fn test_app() -> App {
    test_app_at(PathBuf::from("/tmp/test.sock"))
}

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

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn ctrl_key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::CONTROL)
}

fn shift_key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::SHIFT)
}

#[tokio::test]
async fn notification_browser_uses_persisted_geometry_keys() {
    let mut app = test_app();
    app.overlay = OverlayState::NotificationBrowser {
        selected_index: 0,
        scroll_offset: 0,
    };
    crate::event::step_once(&mut app, ctrl_key(KeyCode::Right)).await;
    crate::event::step_once(
        &mut app,
        KeyEvent::new(KeyCode::Down, KeyModifiers::CONTROL | KeyModifiers::SHIFT),
    )
    .await;
    let geom = app.current_overlay_geometry();
    assert_eq!(geom.dx, 2);
    assert_eq!(geom.dh, 2);
    assert_eq!(
        app.current_overlay_geometry_key().as_deref(),
        Some("NotificationBrowser")
    );
    crate::event::step_once(&mut app, ctrl_key(KeyCode::Char('0'))).await;
    let reset = app.current_overlay_geometry();
    assert_eq!((reset.dx, reset.dy, reset.dw, reset.dh), (0, 0, 0, 0));
}

#[tokio::test]
async fn centered_overlays_have_independent_geometry_keys() {
    let mut app = test_app();
    prompt::open_blank_popup(&mut app);
    app.overlay = OverlayState::ThemePicker {
        selected_index: 0,
        original_index: 0,
    };
    crate::event::step_once(&mut app, ctrl_key(KeyCode::Right)).await;
    assert_eq!(
        app.current_overlay_geometry_key().as_deref(),
        Some("ThemePicker")
    );
    assert_eq!(app.current_overlay_geometry().dx, 2);

    app.overlay = OverlayState::Terminal;
    crate::event::step_once(
        &mut app,
        KeyEvent::new(KeyCode::Down, KeyModifiers::CONTROL | KeyModifiers::SHIFT),
    )
    .await;
    assert_eq!(
        app.current_overlay_geometry_key().as_deref(),
        Some("Terminal")
    );
    assert_eq!(app.current_overlay_geometry().dh, 2);

    app.overlay = OverlayState::ThemePicker {
        selected_index: 0,
        original_index: 0,
    };
    assert_eq!(app.current_overlay_geometry().dx, 2);
    crate::event::step_once(&mut app, ctrl_key(KeyCode::Char('0'))).await;
    assert_eq!(app.current_overlay_geometry().dx, 0);
    app.overlay = OverlayState::Terminal;
    assert_eq!(app.current_overlay_geometry().dh, 2);
}

fn scheduled_job(name: &str) -> ScheduledJob {
    let now = chrono::Utc::now();
    ScheduledJob {
        id: Uuid::new_v4(),
        name: name.to_string(),
        message: "test job".to_string(),
        schedule: ScheduleSpec {
            recurrence: Recurrence::Once,
            anchor: now,
        },
        last_fired_at: None,
        next_fire_at: now,
        enabled: true,
        working_dir: None,
        provider: None,
        model: None,
        project_id: None,
        created_at: now,
        updated_at: now,
        wake_mode: WakeMode::Fresh,
        wake_session_id: None,
    }
}

#[tokio::test]
async fn schedule_browser_requires_dd_before_deleting() {
    let mut app = test_app();
    // This exercises the local delete chord; connected availability is covered
    // by the action-registry matrix rather than suppressing the RPC attempt.
    app.poll.connected = true;
    app.overlay = OverlayState::ScheduleBrowser {
        jobs: vec![scheduled_job("do not delete yet")],
        selected_index: 0,
        loading: false,
        pending_delete: false,
        paging: Default::default(),
    };

    handle_overlay_key(&mut app, key(KeyCode::Char('d'))).await;

    match &app.overlay {
        OverlayState::ScheduleBrowser {
            jobs,
            pending_delete,
            ..
        } => {
            assert_eq!(jobs.len(), 1, "a single d must not delete a job");
            assert!(*pending_delete, "the first d should arm the dd chord");
        }
        _ => panic!("expected schedule browser to remain open"),
    }

    handle_overlay_key(&mut app, key(KeyCode::Char('d'))).await;

    match &app.overlay {
        OverlayState::ScheduleBrowser {
            jobs,
            pending_delete,
            ..
        } => {
            assert_eq!(jobs.len(), 1, "a failed delete must retain the job");
            assert!(!pending_delete, "the second d must consume the dd chord");
        }
        _ => panic!("expected schedule browser to remain open"),
    }
    assert!(
        app.notifications
            .back()
            .is_some_and(|notification| notification.message.starts_with("Delete failed:")),
        "the second d must attempt the delete RPC"
    );
}

#[tokio::test]
#[allow(clippy::expect_used)]
async fn schedule_browser_single_space_toggles_selected_job() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let temp_dir =
        crate::test_support::socket_tempdir().expect("temporary schedule socket directory");
    let socket_path = temp_dir.path().join("daemon.sock");
    let listener = tokio::net::UnixListener::bind(&socket_path).expect("schedule listener");
    let job = scheduled_job("toggle me");
    let job_id = job.id;
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("schedule client");
        let (reader, mut writer) = stream.into_split();
        let mut lines = BufReader::new(reader).lines();
        let line = lines
            .next_line()
            .await
            .expect("schedule request read")
            .expect("schedule request line");
        let request: serde_json::Value =
            serde_json::from_str(&line).expect("schedule request JSON");
        assert_eq!(request["method"], "ToggleScheduledJob");
        assert_eq!(request["params"]["id"], job_id.to_string());
        let response = serde_json::json!({
            "jsonrpc": "2.0",
            "id": request["id"].clone(),
            "result": {"enabled": false},
        });
        writer
            .write_all(format!("{response}\n").as_bytes())
            .await
            .expect("schedule response write");
    });

    let mut app = test_app_at(socket_path);
    app.client.connect().await.expect("connect schedule client");
    app.poll.connected = true;
    app.overlay = OverlayState::ScheduleBrowser {
        jobs: vec![job],
        selected_index: 0,
        loading: false,
        pending_delete: false,
        paging: Default::default(),
    };

    assert!(handle_overlay_key(&mut app, key(KeyCode::Char(' '))).await);
    assert!(
        matches!(
            &app.overlay,
            OverlayState::ScheduleBrowser { jobs, .. } if !jobs[0].enabled
        ),
        "notification: {:?}",
        app.notifications.back().map(|n| n.message.as_str())
    );
    assert!(!app.overlay_leader_pending);
    tokio::time::timeout(std::time::Duration::from_secs(2), server)
        .await
        .expect("toggle request reached daemon")
        .expect("toggle request observed");
}

fn file_explorer_app(finder_active: bool) -> App {
    let mut app = test_app();
    let mut state = crate::overlay::file_explorer::FileExplorerState::with_entries(
        PathBuf::from("/tmp"),
        Vec::new(),
        std::env::temp_dir(),
    );
    state.finder.active = finder_active;
    state.finder.cache = vec![PathBuf::from("query file")];
    app.overlay = OverlayState::FileExplorer(Box::new(state));
    app
}

#[tokio::test]
async fn file_explorer_tree_space_and_close_keys_close() {
    for code in [KeyCode::Char(' '), KeyCode::Esc, KeyCode::Char('q')] {
        let mut app = file_explorer_app(false);
        assert!(handle_overlay_key(&mut app, key(code)).await);
        assert!(matches!(app.overlay, OverlayState::None));
        assert!(!app.overlay_leader_pending);
    }
}

#[tokio::test]
async fn file_explorer_finder_keeps_printable_keys_and_escape_returns_to_tree() {
    let mut app = file_explorer_app(true);
    for code in [KeyCode::Char('q'), KeyCode::Char(' ')] {
        assert!(handle_overlay_key(&mut app, key(code)).await);
    }
    assert!(matches!(
        &app.overlay,
        OverlayState::FileExplorer(state) if state.finder.query == "q "
    ));

    assert!(handle_overlay_key(&mut app, key(KeyCode::Esc)).await);
    assert!(matches!(
        &app.overlay,
        OverlayState::FileExplorer(state) if !state.finder.active
    ));
    assert!(handle_overlay_key(&mut app, key(KeyCode::Esc)).await);
    assert!(matches!(app.overlay, OverlayState::None));
}

#[tokio::test]
async fn other_non_text_overlay_keeps_space_palette_leader() {
    let mut app = test_app();
    app.overlay = OverlayState::ThemePicker {
        selected_index: 0,
        original_index: 0,
    };

    assert!(handle_overlay_key(&mut app, key(KeyCode::Char(' '))).await);
    assert!(app.overlay_leader_pending);
    assert!(handle_overlay_key(&mut app, key(KeyCode::Char(';'))).await);
    assert!(matches!(app.overlay, OverlayState::CommandPalette { .. }));
}

#[tokio::test]
async fn test_model_dropdown_opens_and_closes() {
    let mut app = test_app();
    // Open the model dropdown via the widget
    app.model_dropdown = crate::types::ModelDropdownState::new(
        app.selected_provider,
        app.available_models.clone(),
        app.selected_model.as_deref(),
    );
    assert!(app.model_dropdown.open);

    // Esc closes via key handler
    handle_overlay_key(&mut app, key(KeyCode::Esc)).await;
    assert!(!app.model_dropdown.open);
}

#[tokio::test]
async fn test_model_dropdown_navigate_and_select() {
    let mut app = test_app();
    app.model_dropdown = crate::types::ModelDropdownState::new(
        app.selected_provider,
        app.available_models.clone(),
        app.selected_model.as_deref(),
    );

    // Navigate down one displayed row. `selected_index` is a source index and
    // rows are in display order (current models, then deprecated ones), so
    // derive the second row from the dropdown rather than catalog order.
    let second_row = app.model_dropdown.filtered_indices()[1];
    handle_overlay_key(&mut app, key(KeyCode::Char('j'))).await;
    assert_eq!(app.model_dropdown.selected_index, second_row);

    // Select with Enter
    let expected_model = app.model_dropdown.models[second_row].0.clone();
    handle_overlay_key(&mut app, key(KeyCode::Enter)).await;
    assert!(!app.model_dropdown.open);
    assert_eq!(app.selected_model.as_deref(), Some(expected_model.as_str()));
}

#[tokio::test]
async fn model_dropdown_global_search_selects_filtered_result() {
    let mut app = test_app();
    app.model_dropdown = crate::types::ModelDropdownState::new(
        app.selected_provider,
        vec![
            ("first".into(), "First".into()),
            ("needle-2".into(), "Needle Two".into()),
        ],
        None,
    );
    for c in "/needle-2".chars() {
        assert!(handle_overlay_key(&mut app, key(KeyCode::Char(c))).await);
    }
    assert_eq!(app.model_dropdown.filter_query, "needle-2");
    assert!(handle_overlay_key(&mut app, key(KeyCode::Enter)).await);
    assert_eq!(app.selected_model.as_deref(), Some("needle-2"));
    assert!(!app.model_dropdown.open);
}

#[tokio::test]
async fn model_dropdown_prompt_search_owns_text_in_both_slots() {
    for stacked in [false, true] {
        let mut app = test_app();
        prompt::open_typed_prompt(&mut app, rsi_common::types::SessionKind::Task, None);
        let dropdown = crate::types::ModelDropdownState::new(
            app.selected_provider,
            vec![
                ("first".into(), "First".into()),
                ("query-2".into(), "Query Two".into()),
            ],
            None,
        );
        if !stacked {
            app.overlay = app.input_overlays.pop().unwrap();
        }
        let overlay = if stacked {
            &mut app.input_overlays[app.focused_input_idx]
        } else {
            &mut app.overlay
        };
        if let OverlayState::Prompt {
            model_dropdown,
            surface,
            ..
        } = overlay
        {
            *model_dropdown = dropdown;
            // Normal mode is where Space would otherwise start a leader.
            surface.mode = crate::types::PopupMode::Normal;
        } else {
            panic!("typed prompt");
        }
        for c in "/query 2".chars() {
            assert!(handle_overlay_key(&mut app, key(KeyCode::Char(c))).await);
        }
        assert!(!app.overlay_leader_pending, "Space typed into the filter");
        assert!(handle_overlay_key(&mut app, key(KeyCode::Enter)).await);
        let overlay = if stacked {
            &app.input_overlays[app.focused_input_idx]
        } else {
            &app.overlay
        };
        if let OverlayState::Prompt {
            model_override,
            model_dropdown,
            surface,
            ..
        } = overlay
        {
            assert_eq!(model_override.as_deref(), Some("query-2"));
            assert!(!model_dropdown.open);
            assert_eq!(surface.content(), "");
        } else {
            panic!("prompt remains open");
        }
    }
}

#[test]
fn model_dropdown_settings_search_precedes_settings_query() {
    let mut app = test_app();
    app.settings_state.model_dropdown = crate::types::ModelDropdownState::new(
        app.selected_provider,
        vec![
            ("first".into(), "First".into()),
            ("query-2".into(), "Query Two".into()),
        ],
        None,
    );
    for c in "/query-2".chars() {
        assert!(crate::settings_keys::handle_settings_key(
            &mut app,
            key(KeyCode::Char(c))
        ));
    }
    assert_eq!(app.settings_state.model_dropdown.filter_query, "query-2");
    assert_eq!(app.settings_state.model_dropdown.selected_index, 1);
    assert!(!app.settings_state.query_active);
}

#[tokio::test]
async fn pioneer_model_selection_preserves_provider_for_overlapping_model_prefixes() {
    let mut app = test_app();
    app.selected_provider = rsi_common::types::SessionProvider::Pioneer;
    app.available_models = vec![("gpt-5.5".to_string(), "GPT-5.5".to_string())];
    app.model_dropdown = crate::types::ModelDropdownState::new(
        app.selected_provider,
        app.available_models.clone(),
        None,
    );

    handle_overlay_key(&mut app, key(KeyCode::Enter)).await;

    assert_eq!(
        app.selected_provider,
        rsi_common::types::SessionProvider::Pioneer
    );
    assert_eq!(app.selected_model.as_deref(), Some("gpt-5.5"));
}

#[tokio::test]
async fn test_model_dropdown_direct_number() {
    let mut app = test_app();
    app.model_dropdown = crate::types::ModelDropdownState::new(
        app.selected_provider,
        app.available_models.clone(),
        app.selected_model.as_deref(),
    );

    // Press '2' to select the second displayed row directly. Number keys
    // count rows in display order (current models, then deprecated ones),
    // not catalog order, so derive the expectation from the dropdown.
    let second_row = app.model_dropdown.filtered_indices()[1];
    let expected_model = app.model_dropdown.models[second_row].0.clone();
    handle_overlay_key(&mut app, key(KeyCode::Char('2'))).await;
    assert!(!app.model_dropdown.open);
    assert_eq!(app.selected_model.as_deref(), Some(expected_model.as_str()));
}

#[tokio::test]
async fn test_model_dropdown_preselects_current() {
    let mut app = test_app();
    app.selected_model = Some(app.available_models[2].0.clone());
    app.model_dropdown = crate::types::ModelDropdownState::new(
        app.selected_provider,
        app.available_models.clone(),
        app.selected_model.as_deref(),
    );
    assert_eq!(app.model_dropdown.selected_index, 2);
}

#[test]
fn claude_fallback_models_put_opus_5_5_before_historical_opus() {
    let opus_models: Vec<_> = crate::app::CLAUDE_MODELS
        .iter()
        .filter(|(id, _)| id.contains("opus"))
        .copied()
        .collect();
    assert_eq!(
        opus_models.first(),
        Some(&("claude-opus-5-5", "Opus 5.5 (1M)"))
    );
    assert_eq!(
        opus_models
            .iter()
            .filter(|(id, _)| *id == "claude-opus-5-5")
            .count(),
        1
    );
}

#[test]
fn codex_fallback_models_prioritize_gpt_6() {
    assert_eq!(
        crate::app::CODEX_MODELS,
        [
            ("gpt-6-sol", "GPT-6-Sol"),
            ("gpt-6-luna", "GPT-6-Luna"),
            ("gpt-6-astra", "GPT-6-Astra"),
            ("gpt-5.5", "GPT-5.5"),
            ("gpt-5.2", "GPT-5.2"),
        ]
    );
}

#[test]
fn prompt_modal_compiler_uses_its_selected_remote_target() {
    let mut app = test_app();
    app.settings.prompt_processor.provider = rsi_common::types::SessionProvider::Local;
    app.settings.prompt_processor.model = "gemma4:e4b".to_string();

    let config = selected_prompt_processor_config(
        &app.settings.prompt_processor,
        app.selected_model.clone(),
        app.selected_provider,
        None,
        Some("claude-sonnet-5".to_string()),
        Some(rsi_common::types::SessionProvider::Claude),
        None,
    );

    assert_eq!(config.model, "claude-sonnet-5");
    assert_eq!(config.provider, rsi_common::types::SessionProvider::Claude);
}

#[test]
fn main_overlay_effort_cycle_follows_model_ladder_and_default() {
    let mut app = test_app();
    app.selected_provider = rsi_common::types::SessionProvider::Claude;
    app.selected_model = Some("claude-opus-5".to_string());
    app.selected_effort = None;

    for expected in ["xhigh", "max", "low", "medium", "high", "xhigh"] {
        cycle_effort(&mut app, None, None);
        assert_eq!(app.selected_effort.as_deref(), Some(expected));
    }

    app.selected_model = Some("claude-sonnet-4-6".to_string());
    app.selected_effort = Some("high".to_string());
    cycle_effort(&mut app, None, None);
    assert_eq!(app.selected_effort.as_deref(), Some("max"));
    cycle_effort(&mut app, None, None);
    assert_eq!(app.selected_effort.as_deref(), Some("low"));

    app.selected_provider = rsi_common::types::SessionProvider::Codex;
    app.selected_model = Some("gpt-6-astra".to_string());
    app.selected_effort = Some("high".to_string());
    for expected in ["xhigh", "max", "ultra", "low"] {
        cycle_effort(&mut app, None, None);
        assert_eq!(app.selected_effort.as_deref(), Some(expected));
    }

    app.selected_model = Some("gpt-6-astra".to_string());
    app.selected_effort = Some("max".to_string());
    cycle_effort(&mut app, None, None);
    assert_eq!(app.selected_effort.as_deref(), Some("ultra"));

    app.selected_model = Some("gpt-6-astra".to_string());
    app.selected_effort = Some("xhigh".to_string());
    cycle_effort(&mut app, None, None);
    assert_eq!(app.selected_effort.as_deref(), Some("max"));
}

#[tokio::test]
async fn blank_picker_uses_discovered_effort_ladder_default_and_bars() {
    use rsi_common::model_utils::ModelEffortCapabilities;
    use rsi_common::types::SessionProvider;
    for provider in [SessionProvider::Codex, SessionProvider::CodexAppServer] {
        // Both a newly released model and a future ID must use metadata.
        for model in ["gpt-6.1-sol", "gpt-future-custom"] {
            let mut app = test_app();
            app.selected_provider = SessionProvider::Claude;
            app.selected_model = Some("claude-opus-5".into());
            app.selected_effort = Some("ultra".into());
            app.model_effort_capabilities.insert(
                provider,
                vec![ModelEffortCapabilities {
                    model: model.into(),
                    supported_efforts: ["low", "medium", "high", "xhigh", "max", "ultra"]
                        .map(str::to_string)
                        .to_vec(),
                    default_effort: Some("low".into()),
                }],
            );
            prompt::open_blank_popup(&mut app);
            if let Some(OverlayState::Prompt { model_dropdown, .. }) = app.input_overlays.last_mut()
            {
                *model_dropdown = crate::types::ModelDropdownState::new(
                    provider,
                    vec![(model.into(), model.into())],
                    None,
                );
            }
            handle_overlay_key(&mut app, key(KeyCode::Enter)).await;
            assert_eq!(app.selected_effort.as_deref(), Some("ultra"));
            assert_eq!(app.model_effort_bar_counts(Some(model), provider), (6, 6));

            app.selected_effort = None;
            assert_eq!(app.model_effort_bar_counts(Some(model), provider), (6, 1));
            for (index, expected) in ["low", "medium", "high", "xhigh", "max", "ultra", "low"]
                .into_iter()
                .enumerate()
            {
                handle_overlay_key(&mut app, ctrl_key(KeyCode::Char('e'))).await;
                assert_eq!(app.selected_effort.as_deref(), Some(expected));
                assert_eq!(
                    app.model_effort_bar_counts(Some(model), provider),
                    (6, index % 6 + 1)
                );
            }
            app.selected_effort = Some("ultra".into());
            if let Some(OverlayState::Prompt { working_dir, .. }) = app.input_overlays.last_mut() {
                *working_dir = PathBuf::from("/tmp");
            }
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 30)).unwrap();
            terminal
                .draw(|frame| crate::ui::overlay::render_overlay(frame, frame.area(), &mut app))
                .unwrap();
            let rendered = terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(|cell| cell.symbol())
                .collect::<String>();
            assert!(rendered.contains(model), "{rendered}");
            assert!(rendered.contains("▮▮▮▮▮▮"), "{rendered}");
        }
    }
}

#[test]
fn discovered_effort_ladders_override_known_models_and_stay_provider_scoped() {
    use rsi_common::model_utils::ModelEffortCapabilities;
    use rsi_common::types::SessionProvider;
    let mut app = test_app();
    app.model_effort_capabilities.insert(
        SessionProvider::Codex,
        vec![
            ModelEffortCapabilities {
                model: "gpt-6-astra".into(),
                supported_efforts: vec!["medium".into(), "max".into()],
                default_effort: Some("max".into()),
            },
            ModelEffortCapabilities {
                model: "gpt-no-effort".into(),
                supported_efforts: Vec::new(),
                default_effort: None,
            },
        ],
    );
    assert_eq!(
        app.model_effort_ladder(SessionProvider::Codex, "gpt-6-astra"),
        ["medium", "max"]
    );
    assert_eq!(
        app.model_effort_ladder(SessionProvider::CodexAppServer, "gpt-6-astra"),
        ["low", "medium", "high", "xhigh", "max", "ultra"]
    );
    app.selected_provider = SessionProvider::Codex;
    app.selected_model = Some("gpt-6-astra".into());
    app.selected_effort = None;
    cycle_effort(&mut app, None, None);
    assert_eq!(app.selected_effort.as_deref(), Some("max"));
    app.selected_effort = Some("ultra".into());
    app.reconcile_model_effort(SessionProvider::Codex, "gpt-6-astra");
    assert_eq!(app.selected_effort, None);
    cycle_effort(&mut app, Some("gpt-no-effort"), None);
    assert_eq!(app.selected_effort, None);
    assert_eq!(
        app.model_effort_bar_counts(Some("gpt-no-effort"), SessionProvider::Codex),
        (0, 0)
    );
}

#[tokio::test]
async fn main_model_selection_clears_unsupported_effort() {
    let mut app = test_app();
    app.selected_provider = rsi_common::types::SessionProvider::Codex;
    app.selected_model = Some("gpt-6-astra".to_string());
    app.selected_effort = Some("ultra".to_string());

    app.model_dropdown = crate::types::ModelDropdownState::new(
        rsi_common::types::SessionProvider::Codex,
        vec![("gpt-5.5".to_string(), "GPT-5.5".to_string())],
        None,
    );
    handle_overlay_key(&mut app, key(KeyCode::Enter)).await;

    assert_eq!(app.selected_model.as_deref(), Some("gpt-5.5"));
    assert_eq!(app.selected_effort, None);
}

#[tokio::test]
async fn main_provider_cycle_reaches_codex_app_server_before_empty_harness_catalog() {
    use rsi_common::types::SessionProvider;
    let mut app = test_app();
    app.selected_provider = SessionProvider::Antigravity;
    app.selected_model = Some("gpt-6-astra".to_string());
    app.selected_effort = Some("ultra".to_string());
    app.model_dropdown = crate::types::ModelDropdownState::new(
        SessionProvider::Antigravity,
        crate::app::models_for_provider(SessionProvider::Antigravity),
        None,
    );

    handle_overlay_key(&mut app, key(KeyCode::Tab)).await;

    // Tab previews the next provider's catalog and asks for its live list.
    assert_eq!(app.model_dropdown.provider, SessionProvider::CodexAppServer);
    assert_eq!(
        app.model_dropdown.models.first().map(|(id, _)| id.as_str()),
        Some("gpt-6-sol")
    );
    assert_eq!(
        app.model_refresh_provider,
        Some(SessionProvider::CodexAppServer)
    );
    assert!(app.needs_model_refresh);

    handle_overlay_key(&mut app, key(KeyCode::Tab)).await;

    assert_eq!(app.model_dropdown.provider, SessionProvider::Harness);
    // Harness's catalog is empty until discovery: Enter has nothing to pick.
    handle_overlay_key(&mut app, key(KeyCode::Enter)).await;
    assert!(app.model_dropdown.open);

    // Browsing alone never moved the launch default.
    assert_eq!(app.selected_provider, SessionProvider::Antigravity);
    assert_eq!(app.selected_model.as_deref(), Some("gpt-6-astra"));
    assert_eq!(app.selected_effort.as_deref(), Some("ultra"));
}

#[tokio::test]
async fn main_model_picker_esc_after_browsing_keeps_the_default() {
    use rsi_common::types::SessionProvider;
    let mut app = test_app();
    app.selected_provider = SessionProvider::Claude;
    app.selected_model = Some("claude-opus-5-5".to_string());
    app.selected_effort = Some("max".to_string());
    app.model_dropdown = crate::types::ModelDropdownState::new(
        SessionProvider::Claude,
        crate::app::models_for_provider(SessionProvider::Claude),
        app.selected_model.as_deref(),
    );

    handle_overlay_key(&mut app, key(KeyCode::Tab)).await;
    assert_eq!(app.model_dropdown.provider, SessionProvider::Codex);
    handle_overlay_key(&mut app, key(KeyCode::Esc)).await;

    assert!(!app.model_dropdown.open);
    assert_eq!(app.selected_provider, SessionProvider::Claude);
    assert_eq!(app.selected_model.as_deref(), Some("claude-opus-5-5"));
    assert_eq!(app.selected_effort.as_deref(), Some("max"));
}

/// Every way of leaving the global picker without Enter keeps the launch
/// default exactly as it was, however far the operator browsed first.
#[tokio::test]
async fn main_model_picker_cancel_keys_keep_the_default_after_any_browsing() {
    use rsi_common::types::SessionProvider;
    let browse: [&[KeyCode]; 4] = [
        &[KeyCode::Tab, KeyCode::Tab, KeyCode::Char('j')],
        &[KeyCode::BackTab, KeyCode::Char('G')],
        &[KeyCode::Tab, KeyCode::Char('/'), KeyCode::Char('x')],
        &[KeyCode::Char('/'), KeyCode::Char('c'), KeyCode::Tab],
    ];
    for cancel in [KeyCode::Esc, KeyCode::Char('q')] {
        for keys in browse {
            let mut app = test_app();
            app.selected_provider = SessionProvider::Claude;
            app.selected_model = Some("claude-opus-5-5".to_string());
            app.selected_effort = Some("max".to_string());
            let models_before = app.available_models.clone();
            app.model_dropdown = crate::types::ModelDropdownState::new(
                SessionProvider::Claude,
                crate::app::models_for_provider(SessionProvider::Claude),
                app.selected_model.as_deref(),
            );

            for code in keys {
                handle_overlay_key(&mut app, key(*code)).await;
            }
            let ctx = format!("browse {keys:?} then {cancel:?}");
            // `/` opens the filter, which owns `q`; Esc first stops typing
            // (the picker stays open) and changes nothing.
            if app.model_dropdown.filter_editing {
                handle_overlay_key(&mut app, key(KeyCode::Esc)).await;
                assert!(app.model_dropdown.open, "{ctx}");
                assert!(!app.model_dropdown.filter_editing, "{ctx}");
                assert_eq!(
                    app.selected_model.as_deref(),
                    Some("claude-opus-5-5"),
                    "{ctx}"
                );
            }
            handle_overlay_key(&mut app, key(cancel)).await;

            assert!(!app.model_dropdown.open, "{ctx}");
            assert_eq!(app.selected_provider, SessionProvider::Claude, "{ctx}");
            assert_eq!(app.custom_provider_index, None, "{ctx}");
            assert_eq!(
                app.selected_model.as_deref(),
                Some("claude-opus-5-5"),
                "{ctx}"
            );
            assert_eq!(app.selected_effort.as_deref(), Some("max"), "{ctx}");
            assert_eq!(app.available_models, models_before, "{ctx}");
        }
    }
}

/// The new-session modal's own picker is tentative too: browsing providers
/// then Esc sets no per-launch override and leaves the global default alone.
#[tokio::test]
async fn prompt_modal_picker_esc_after_browsing_sets_no_override_or_default() {
    use rsi_common::types::SessionProvider;
    let mut app = test_app();
    app.selected_provider = SessionProvider::Claude;
    app.selected_model = Some("claude-opus-5-5".to_string());
    app.selected_effort = Some("max".to_string());
    prompt::open_blank_popup(&mut app);
    if let Some(OverlayState::Prompt { model_dropdown, .. }) = app.input_overlays.last_mut() {
        *model_dropdown = crate::types::ModelDropdownState::new(
            SessionProvider::Claude,
            crate::app::models_for_provider(SessionProvider::Claude),
            app.selected_model.as_deref(),
        );
    }
    // Normal mode so the dropdown keys are not typed into the prompt.
    handle_overlay_key(&mut app, key(KeyCode::Tab)).await;
    handle_overlay_key(&mut app, key(KeyCode::Tab)).await;
    handle_overlay_key(&mut app, key(KeyCode::Esc)).await;

    let Some(OverlayState::Prompt {
        model_dropdown,
        model_override,
        provider_override,
        ..
    }) = app.input_overlays.last()
    else {
        panic!("prompt modal stays open after the picker closes");
    };
    assert!(!model_dropdown.open);
    assert_eq!(*model_override, None);
    assert_eq!(*provider_override, None);
    assert_eq!(app.selected_provider, SessionProvider::Claude);
    assert_eq!(app.selected_model.as_deref(), Some("claude-opus-5-5"));
    assert_eq!(app.selected_effort.as_deref(), Some("max"));
}

#[tokio::test]
async fn main_model_picker_pick_commits_the_browsed_provider_and_announces_it() {
    use rsi_common::types::SessionProvider;
    let mut app = test_app();
    app.selected_provider = SessionProvider::Claude;
    app.selected_model = Some("claude-opus-5-5".to_string());
    app.model_dropdown = crate::types::ModelDropdownState::new(
        SessionProvider::Claude,
        crate::app::models_for_provider(SessionProvider::Claude),
        app.selected_model.as_deref(),
    );

    handle_overlay_key(&mut app, key(KeyCode::Tab)).await;
    let codex_catalog = app.model_dropdown.models.clone();
    let first_codex = codex_catalog
        .first()
        .expect("codex fallback catalog")
        .0
        .clone();
    handle_overlay_key(&mut app, key(KeyCode::Enter)).await;

    assert!(!app.model_dropdown.open);
    assert_eq!(app.selected_provider, SessionProvider::Codex);
    assert_eq!(app.selected_model.as_deref(), Some(first_codex.as_str()));
    assert_eq!(app.available_models, codex_catalog);
    let toast = format!(
        "Default model {} {}",
        crate::ui::glyphs::provider_glyph(SessionProvider::Codex),
        crate::ui::glyphs::list_model_label(&first_codex)
    );
    assert!(
        app.notifications
            .iter()
            .any(|notification| notification.message.starts_with(&toast)),
        "a changed default is confirmed with {toast:?}: {:?}",
        app.notifications
            .iter()
            .map(|notification| notification.message.as_str())
            .collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn overlay_prompt_picker_reconciles_typed_prompt_submission_effort() {
    let mut app = test_app();
    app.selected_provider = rsi_common::types::SessionProvider::Codex;
    app.selected_model = Some("gpt-6-astra".to_string());
    app.selected_effort = Some("ultra".to_string());
    prompt::open_typed_prompt(&mut app, rsi_common::types::SessionKind::Task, None);
    app.overlay = app.input_overlays.pop().expect("typed prompt should open");

    if let OverlayState::Prompt { model_dropdown, .. } = &mut app.overlay {
        *model_dropdown = crate::types::ModelDropdownState::new(
            rsi_common::types::SessionProvider::Codex,
            vec![("gpt-5.5".to_string(), "GPT-5.5".to_string())],
            None,
        );
    }
    handle_overlay_key(&mut app, key(KeyCode::Enter)).await;

    match &app.overlay {
        OverlayState::Prompt {
            purpose: crate::types::PromptPurpose::CreateTyped { .. },
            model_override,
            provider_override,
            ..
        } => {
            assert_eq!(model_override.as_deref(), Some("gpt-5.5"));
            assert_eq!(
                *provider_override,
                Some(rsi_common::types::SessionProvider::Codex)
            );
        }
        _ => panic!("expected typed prompt overlay"),
    }
    assert_eq!(app.selected_effort, None);
}

#[tokio::test]
async fn overlay_prompt_provider_cycle_targets_discovery_without_changing_global_provider() {
    let mut app = test_app();
    app.selected_provider = rsi_common::types::SessionProvider::Codex;
    prompt::open_typed_prompt(&mut app, rsi_common::types::SessionKind::Task, None);
    app.overlay = app.input_overlays.pop().expect("typed prompt should open");

    if let OverlayState::Prompt { model_dropdown, .. } = &mut app.overlay {
        *model_dropdown = crate::types::ModelDropdownState::new(
            rsi_common::types::SessionProvider::Codex,
            crate::app::models_for_provider(rsi_common::types::SessionProvider::Codex),
            None,
        );
    }
    handle_overlay_key(&mut app, key(KeyCode::Tab)).await;

    assert_eq!(
        app.selected_provider,
        rsi_common::types::SessionProvider::Codex
    );
    assert_eq!(
        app.model_refresh_provider,
        Some(rsi_common::types::SessionProvider::Pioneer)
    );
    assert!(app.needs_model_refresh);
}

#[tokio::test]
async fn input_prompt_picker_reconciles_blank_submission_effort() {
    let mut app = test_app();
    app.selected_provider = rsi_common::types::SessionProvider::Codex;
    app.selected_model = Some("gpt-6-astra".to_string());
    app.selected_effort = Some("ultra".to_string());
    prompt::open_blank_popup(&mut app);

    if let Some(OverlayState::Prompt { model_dropdown, .. }) = app.input_overlays.last_mut() {
        *model_dropdown = crate::types::ModelDropdownState::new(
            rsi_common::types::SessionProvider::Codex,
            vec![("gpt-5.5".to_string(), "GPT-5.5".to_string())],
            None,
        );
    }
    handle_overlay_key(&mut app, key(KeyCode::Enter)).await;

    match app.focused_input_overlay() {
        Some(OverlayState::Prompt {
            purpose: crate::types::PromptPurpose::Blank,
            model_override,
            provider_override,
            ..
        }) => {
            assert_eq!(model_override.as_deref(), Some("gpt-5.5"));
            assert_eq!(
                *provider_override,
                Some(rsi_common::types::SessionProvider::Codex)
            );
        }
        _ => panic!("expected new-session prompt overlay"),
    }
    assert_eq!(app.selected_effort, None);
}

#[tokio::test]
async fn input_prompt_provider_cycle_targets_discovery_without_changing_global_provider() {
    let mut app = test_app();
    app.selected_provider = rsi_common::types::SessionProvider::Codex;
    prompt::open_blank_popup(&mut app);

    if let Some(OverlayState::Prompt { model_dropdown, .. }) = app.input_overlays.last_mut() {
        *model_dropdown = crate::types::ModelDropdownState::new(
            rsi_common::types::SessionProvider::Codex,
            crate::app::models_for_provider(rsi_common::types::SessionProvider::Codex),
            None,
        );
    }
    handle_overlay_key(&mut app, key(KeyCode::Tab)).await;

    assert_eq!(
        app.selected_provider,
        rsi_common::types::SessionProvider::Codex
    );
    assert_eq!(
        app.model_refresh_provider,
        Some(rsi_common::types::SessionProvider::Pioneer)
    );
    assert!(app.needs_model_refresh);
}

#[tokio::test]
async fn test_overlay_returns_false_when_none() {
    let mut app = test_app();
    let consumed = handle_overlay_key(&mut app, key(KeyCode::Char('j'))).await;
    assert!(!consumed);
}

#[tokio::test]
async fn test_overlay_returns_true_when_active() {
    let mut app = test_app();
    prompt::open_blank_popup(&mut app);
    let consumed = handle_overlay_key(&mut app, key(KeyCode::Char('a'))).await;
    assert!(consumed);
}

#[tokio::test]
async fn test_insert_mode_types_text() {
    let mut app = test_app();
    prompt::open_blank_popup(&mut app);

    handle_overlay_key(&mut app, key(KeyCode::Char('h'))).await;
    handle_overlay_key(&mut app, key(KeyCode::Char('i'))).await;

    if let Some(OverlayState::Prompt { surface, .. }) = app.focused_input_overlay() {
        assert_eq!(surface.textarea.lines(), &["hi"]);
    } else {
        panic!("Expected Prompt overlay");
    }
}

#[tokio::test]
async fn test_esc_switches_to_normal_mode() {
    let mut app = test_app();
    prompt::open_blank_popup(&mut app);

    handle_overlay_key(&mut app, key(KeyCode::Esc)).await;

    if let Some(OverlayState::Prompt { surface, .. }) = app.focused_input_overlay() {
        assert_eq!(surface.mode, PopupMode::Normal);
    } else {
        panic!("Expected Prompt overlay");
    }
}

#[tokio::test]
async fn test_normal_mode_ctrl_q_closes() {
    let mut app = test_app();
    prompt::open_blank_popup(&mut app);

    // Switch to normal mode
    handle_overlay_key(&mut app, key(KeyCode::Esc)).await;
    // Press Ctrl+Q to close.
    handle_overlay_key(&mut app, ctrl_key(KeyCode::Char('q'))).await;

    assert!(app.input_overlays.is_empty());
}

#[tokio::test]
async fn test_insert_mode_ctrl_q_closes_new_session_modal() {
    let mut app = test_app();
    prompt::open_blank_popup(&mut app);

    // Blank popup opens in insert mode; Ctrl+Q must still close it.
    handle_overlay_key(&mut app, ctrl_key(KeyCode::Char('q'))).await;

    assert!(app.input_overlays.is_empty());
}

#[tokio::test]
async fn test_ctrl_e_uses_prompt_override_when_default_model_lacks_effort() {
    let mut app = test_app();
    // Global default model supports no effort ladder.
    app.selected_provider = rsi_common::types::SessionProvider::Claude;
    app.selected_model = Some("claude-haiku-5".to_string());
    app.selected_effort = None;
    prompt::open_blank_popup(&mut app);

    // Switch the modal's model to one that supports effort.
    if let Some(OverlayState::Prompt {
        model_override,
        provider_override,
        ..
    }) = app.input_overlays.last_mut()
    {
        *model_override = Some("claude-opus-5".to_string());
        *provider_override = Some(rsi_common::types::SessionProvider::Claude);
    }

    // Ctrl+E requires normal mode.
    handle_overlay_key(&mut app, key(KeyCode::Esc)).await;
    handle_overlay_key(&mut app, ctrl_key(KeyCode::Char('e'))).await;

    // Cycling must follow the override model's ladder (Opus 5 → xhigh).
    assert_eq!(app.selected_effort.as_deref(), Some("xhigh"));
}

#[tokio::test]
async fn bedrock_prompt_cycles_profile_effort() {
    let mut app = test_app();
    app.selected_provider = rsi_common::types::SessionProvider::Bedrock;
    app.selected_model = Some("global.openai.gpt-5.6-sol".to_string());
    app.selected_effort = None;
    prompt::open_blank_popup(&mut app);

    handle_overlay_key(&mut app, key(KeyCode::Esc)).await;
    handle_overlay_key(&mut app, ctrl_key(KeyCode::Char('e'))).await;
    assert_eq!(app.selected_effort.as_deref(), Some("low"));
    handle_overlay_key(&mut app, ctrl_key(KeyCode::Char('e'))).await;
    assert_eq!(app.selected_effort.as_deref(), Some("medium"));
}

#[tokio::test]
async fn test_normal_mode_esc_does_not_close() {
    let mut app = test_app();
    prompt::open_blank_popup(&mut app);

    // Switch to normal mode
    handle_overlay_key(&mut app, key(KeyCode::Esc)).await;
    // Press Esc again — should NOT close (Esc only switches modes, not close)
    handle_overlay_key(&mut app, key(KeyCode::Esc)).await;

    // Overlay should still be open (Esc is not a close key in normal mode)
    if let Some(OverlayState::Prompt { surface, .. }) = app.focused_input_overlay() {
        assert_eq!(surface.mode, PopupMode::Normal);
    } else {
        panic!("Expected Prompt overlay in normal mode");
    }
}

#[tokio::test]
async fn test_normal_mode_i_reenters_insert() {
    let mut app = test_app();
    prompt::open_blank_popup(&mut app);

    // Switch to normal, then back to insert
    handle_overlay_key(&mut app, key(KeyCode::Esc)).await;
    handle_overlay_key(&mut app, key(KeyCode::Char('i'))).await;

    if let Some(OverlayState::Prompt { surface, .. }) = app.focused_input_overlay() {
        assert_eq!(surface.mode, PopupMode::Insert);
    } else {
        panic!("Expected Prompt overlay");
    }
}

#[tokio::test]
async fn test_ctrl_enter_config_pending_preserves_prompt_draft() {
    let mut app = test_app();
    prompt::open_blank_popup(&mut app);

    // Type some text
    handle_overlay_key(&mut app, key(KeyCode::Char('t'))).await;
    handle_overlay_key(&mut app, key(KeyCode::Char('e'))).await;
    handle_overlay_key(&mut app, key(KeyCode::Char('s'))).await;
    handle_overlay_key(&mut app, key(KeyCode::Char('t'))).await;

    // Submit with Ctrl+Enter
    handle_overlay_key(&mut app, ctrl_key(KeyCode::Enter)).await;

    let Some(OverlayState::Prompt { surface, .. }) = app.focused_input_overlay() else {
        panic!("config-pending rejection preserves the prompt overlay");
    };
    assert_eq!(surface.textarea.lines(), &["test"]);
    assert!(app.notifications.iter().any(|notification| {
        notification
            .message
            .contains("Daemon configuration is still loading; draft preserved")
    }));
}

async fn assert_rejected_prompt_navigation_intent_is_not_reused(stacked: bool, key_code: KeyCode) {
    let mut app = test_app();
    prompt::open_blank_popup(&mut app);
    if !stacked {
        app.overlay = app.input_overlays.pop().expect("legacy prompt overlay");
    }
    handle_overlay_key(&mut app, key(KeyCode::Char('d'))).await;
    handle_overlay_key(&mut app, key(KeyCode::Char('r'))).await;
    handle_overlay_key(&mut app, key(KeyCode::Char('a'))).await;
    handle_overlay_key(&mut app, key(KeyCode::Char('f'))).await;
    handle_overlay_key(&mut app, key(KeyCode::Char('t'))).await;
    handle_overlay_key(&mut app, ctrl_key(key_code)).await;

    assert!(app.accepted_launch_placements.is_empty());
    let prompt = if stacked {
        app.focused_input_overlay()
    } else {
        Some(&app.overlay)
    };
    assert!(matches!(prompt, Some(OverlayState::Prompt { .. })));

    let unrelated_id = Uuid::new_v4();
    let mut unrelated = crate::app::app_test_helpers::baseline_session(
        unrelated_id,
        rsi_common::types::SessionKind::Standard,
    );
    unrelated.title = Some("Unrelated preserved insertion".to_string());
    app.update_sessions(vec![unrelated]);

    assert_eq!(app.tabs.len(), 1);
    assert!(matches!(
        app.tabs[app.active_tab].layout,
        crate::types::SplitNode::Leaf { .. }
    ));
    assert_eq!(
        app.sessions[&unrelated_id].session.title.as_deref(),
        Some("Unrelated preserved insertion")
    );
}

#[tokio::test]
async fn rejected_ctrl_tab_and_split_do_not_leak_from_legacy_prompt() {
    assert_rejected_prompt_navigation_intent_is_not_reused(false, KeyCode::Char('t')).await;
    assert_rejected_prompt_navigation_intent_is_not_reused(false, KeyCode::Char('s')).await;
}

#[tokio::test]
async fn rejected_ctrl_tab_and_split_do_not_leak_from_stacked_prompt() {
    assert_rejected_prompt_navigation_intent_is_not_reused(true, KeyCode::Char('t')).await;
    assert_rejected_prompt_navigation_intent_is_not_reused(true, KeyCode::Char('s')).await;
}

async fn assert_semantic_launch_response_owns_surface_and_placement(
    stacked: bool,
    key_code: KeyCode,
) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let temp_dir =
        crate::test_support::socket_tempdir().expect("temporary prompt socket directory");
    let socket_path = temp_dir.path().join("daemon.sock");
    let listener = tokio::net::UnixListener::bind(&socket_path).expect("prompt listener");
    let returned_id = Uuid::new_v4();
    let server = tokio::spawn(async move {
        for attempt in 0..2 {
            let (stream, _) = listener.accept().await.expect("prompt client");
            let (reader, mut writer) = stream.into_split();
            let mut lines = BufReader::new(reader).lines();
            let line = lines
                .next_line()
                .await
                .expect("prompt request read")
                .expect("prompt request line");
            let request: serde_json::Value =
                serde_json::from_str(&line).expect("prompt request JSON");
            assert_eq!(request["method"], "LaunchSession");
            assert_eq!(request["params"]["query"], "durable draft");
            let response = if attempt == 0 {
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": request["id"].clone(),
                    "error": {"code": -32071, "message": "launch rejected exactly"},
                })
            } else {
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": request["id"].clone(),
                    "result": {"session_id": returned_id},
                })
            };
            writer
                .write_all(format!("{response}\n").as_bytes())
                .await
                .expect("prompt response write");
        }
    });

    let mut app = test_app_at(socket_path);
    app.poll.connected = true;
    app.poll.authoritative_config_ready = true;
    prompt::open_blank_popup(&mut app);
    if !stacked {
        app.overlay = app.input_overlays.pop().expect("legacy prompt");
    }
    for c in "durable draft".chars() {
        handle_overlay_key(&mut app, key(KeyCode::Char(c))).await;
    }
    handle_overlay_key(&mut app, ctrl_key(key_code)).await;

    let draft = if stacked {
        app.focused_input_overlay()
    } else {
        Some(&app.overlay)
    };
    assert!(matches!(
        draft,
        Some(OverlayState::Prompt { surface, .. })
            if surface.content_for_send() == "durable draft"
    ));
    assert!(app.interactive_launch_pending.is_some());

    let unrelated_id = Uuid::new_v4();
    let mut unrelated = crate::app::app_test_helpers::baseline_session(
        unrelated_id,
        rsi_common::types::SessionKind::Standard,
    );
    unrelated.title = Some("Unrelated arrives before acceptance".to_string());
    app.upsert_session(unrelated);
    assert_eq!(app.tabs.len(), 1);
    assert!(matches!(
        app.tabs[app.active_tab].layout,
        crate::types::SplitNode::Leaf { .. }
    ));

    let rejected = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        app.interactive_launch_rx.recv(),
    )
    .await
    .expect("semantic rejection deadline")
    .expect("semantic rejection result");
    assert!(app.apply_interactive_launch_result(rejected));
    let draft = if stacked {
        app.focused_input_overlay()
    } else {
        Some(&app.overlay)
    };
    assert!(matches!(
        draft,
        Some(OverlayState::Prompt { surface, .. })
            if surface.content_for_send() == "durable draft"
    ));
    assert!(
        app.notifications
            .iter()
            .any(|notification| { notification.message.contains("launch rejected exactly") })
    );
    assert!(app.accepted_launch_placements.is_empty());

    handle_overlay_key(&mut app, ctrl_key(key_code)).await;
    let accepted = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        app.interactive_launch_rx.recv(),
    )
    .await
    .expect("semantic acceptance deadline")
    .expect("semantic acceptance result");
    assert!(app.apply_interactive_launch_result(accepted));
    assert!(app.accepted_launch_placements.contains_key(&returned_id));

    let another_id = Uuid::new_v4();
    let mut another = crate::app::app_test_helpers::baseline_session(
        another_id,
        rsi_common::types::SessionKind::Standard,
    );
    another.title = Some("Another unrelated preserved insertion".to_string());
    app.upsert_session(another);
    assert!(app.accepted_launch_placements.contains_key(&returned_id));
    assert_eq!(app.tabs.len(), 1);
    assert!(matches!(
        app.tabs[app.active_tab].layout,
        crate::types::SplitNode::Leaf { .. }
    ));

    let mut returned = crate::app::app_test_helpers::baseline_session(
        returned_id,
        rsi_common::types::SessionKind::Standard,
    );
    returned.title = Some("Exact accepted launch".to_string());
    app.upsert_session(returned);
    assert_eq!(
        app.sessions[&returned_id].session.title.as_deref(),
        Some("Exact accepted launch")
    );
    if key_code == KeyCode::Char('t') {
        assert_eq!(app.tabs.len(), 2);
    } else {
        assert!(matches!(
            app.tabs[app.active_tab].layout,
            crate::types::SplitNode::Split { .. }
        ));
    }
    server.await.expect("prompt server");
}

#[tokio::test]
async fn semantic_rejection_and_retry_bind_ctrl_placement_to_exact_legacy_launch() {
    assert_semantic_launch_response_owns_surface_and_placement(false, KeyCode::Char('t')).await;
    assert_semantic_launch_response_owns_surface_and_placement(false, KeyCode::Char('s')).await;
}

#[tokio::test]
async fn semantic_rejection_and_retry_bind_ctrl_placement_to_exact_stacked_launch() {
    assert_semantic_launch_response_owns_surface_and_placement(true, KeyCode::Char('t')).await;
    assert_semantic_launch_response_owns_surface_and_placement(true, KeyCode::Char('s')).await;
}

#[tokio::test]
async fn blank_and_typed_prompts_survive_semantic_launch_rejection() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    for typed in [false, true] {
        let temp_dir =
            crate::test_support::socket_tempdir().expect("temporary typed prompt socket directory");
        let socket_path = temp_dir.path().join("daemon.sock");
        let listener = tokio::net::UnixListener::bind(&socket_path).expect("typed prompt listener");
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("typed prompt client");
            let (reader, mut writer) = stream.into_split();
            let mut lines = BufReader::new(reader).lines();
            let line = lines
                .next_line()
                .await
                .expect("typed prompt request read")
                .expect("typed prompt request line");
            let request: serde_json::Value =
                serde_json::from_str(&line).expect("typed prompt request JSON");
            assert_eq!(request["method"], "LaunchSession");
            assert_eq!(
                request["params"]["session_kind"],
                if typed { "Task" } else { "Standard" }
            );
            let response = serde_json::json!({
                "jsonrpc": "2.0",
                "id": request["id"].clone(),
                "error": {"code": -32072, "message": "typed launch rejected exactly"},
            });
            writer
                .write_all(format!("{response}\n").as_bytes())
                .await
                .expect("typed prompt response write");
        });

        let mut app = test_app_at(socket_path);
        app.poll.connected = true;
        app.poll.authoritative_config_ready = true;
        if typed {
            prompt::open_typed_prompt(&mut app, rsi_common::types::SessionKind::Task, None);
        } else {
            prompt::open_blank_popup(&mut app);
        }
        for c in "keep exact draft".chars() {
            handle_overlay_key(&mut app, key(KeyCode::Char(c))).await;
        }
        handle_overlay_key(&mut app, ctrl_key(KeyCode::Enter)).await;
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            app.interactive_launch_rx.recv(),
        )
        .await
        .expect("typed rejection deadline")
        .expect("typed rejection result");
        assert!(app.apply_interactive_launch_result(result));
        assert!(matches!(
            app.focused_input_overlay(),
            Some(OverlayState::Prompt { surface, .. })
                if surface.content_for_send() == "keep exact draft"
        ));
        assert!(app.notifications.iter().any(|notification| {
            notification
                .message
                .contains("typed launch rejected exactly")
        }));
        server.await.expect("typed prompt server");
    }
}

#[tokio::test]
async fn ctrl_tab_and_split_submit_continue_without_launch_navigation_intent() {
    for key_code in [KeyCode::Char('t'), KeyCode::Char('s')] {
        let mut app = test_app();
        let session_id = Uuid::new_v4();
        let session = crate::app::app_test_helpers::baseline_session(
            session_id,
            rsi_common::types::SessionKind::Standard,
        );
        app.sessions
            .insert(session_id, crate::types::SessionState::new(session));
        prompt::open_continue_popup(&mut app, session_id);
        handle_overlay_key(&mut app, key(KeyCode::Char('x'))).await;

        handle_overlay_key(&mut app, ctrl_key(key_code)).await;

        assert!(app.accepted_launch_placements.is_empty());
        // No daemon: the continue failed, so the pop-up is still open with
        // what was typed.
        assert_eq!(continue_popup_lines(&app), Some(vec!["x".to_owned()]));
        assert!(
            app.notifications
                .iter()
                .any(|notification| { notification.message.contains("Not connected to daemon") })
        );
    }
}

#[tokio::test]
async fn test_ctrl_enter_empty_does_not_launch() {
    let mut app = test_app();
    prompt::open_blank_popup(&mut app);

    // Submit empty content — overlay closes but no session launched
    handle_overlay_key(&mut app, ctrl_key(KeyCode::Enter)).await;

    assert!(app.input_overlays.is_empty());
    // No notifications because nothing was launched
    assert!(app.notifications.is_empty());
}

#[tokio::test]
async fn test_multiline_input() {
    // Under the new default (submit_on_enter: true), Shift+Enter is the
    // newline-insert key; plain Enter would submit the overlay instead.
    let mut app = test_app();
    prompt::open_blank_popup(&mut app);

    handle_overlay_key(&mut app, key(KeyCode::Char('a'))).await;
    handle_overlay_key(&mut app, shift_key(KeyCode::Enter)).await;
    handle_overlay_key(&mut app, key(KeyCode::Char('b'))).await;

    if let Some(OverlayState::Prompt { surface, .. }) = app.focused_input_overlay() {
        assert_eq!(surface.textarea.lines(), &["a", "b"]);
    } else {
        panic!("Expected Prompt overlay");
    }
}

#[tokio::test]
async fn test_plain_enter_inserts_newline_in_session_prompt() {
    let mut app = test_app();
    assert!(app.settings.submit_on_enter);
    prompt::open_blank_popup(&mut app);

    // Type some text
    handle_overlay_key(&mut app, key(KeyCode::Char('t'))).await;
    handle_overlay_key(&mut app, key(KeyCode::Char('e'))).await;
    handle_overlay_key(&mut app, key(KeyCode::Char('s'))).await;
    handle_overlay_key(&mut app, key(KeyCode::Char('t'))).await;

    // Session prompt overlays intentionally require Ctrl+Enter; plain Enter
    // remains a newline even when the global submit_on_enter setting is true.
    handle_overlay_key(&mut app, key(KeyCode::Enter)).await;
    handle_overlay_key(&mut app, key(KeyCode::Char('x'))).await;

    let Some(OverlayState::Prompt { surface, .. }) = app.focused_input_overlay() else {
        panic!("Expected Prompt overlay");
    };
    assert_eq!(surface.textarea.lines(), &["test", "x"]);
    assert!(app.notifications.is_empty());
}

#[tokio::test]
async fn test_plain_enter_keeps_session_prompt_open_when_suggestions_visible() {
    let mut app = test_app();
    assert!(app.settings.submit_on_enter);
    app.available_commands = vec![crate::suggestions::CommandSuggestion {
        name: "debug".to_string(),
        description: "Debug command".to_string(),
        source: crate::suggestions::CommandSource::CustomCommand,
    }];
    prompt::open_blank_popup(&mut app);

    handle_overlay_key(&mut app, key(KeyCode::Char('/'))).await;

    let Some(OverlayState::Prompt { surface, .. }) = app.focused_input_overlay() else {
        panic!("Expected Prompt overlay");
    };
    assert!(surface.suggestions_visible);

    handle_overlay_key(&mut app, key(KeyCode::Enter)).await;

    let Some(OverlayState::Prompt { surface, .. }) = app.focused_input_overlay() else {
        panic!("Expected Prompt overlay");
    };
    assert_eq!(surface.textarea.lines(), &["/", ""]);
    assert!(app.notifications.is_empty());
}

#[tokio::test]
async fn test_plain_enter_legacy_inserts_newline_in_overlay() {
    let mut app = test_app();
    app.settings.submit_on_enter = false;
    prompt::open_blank_popup(&mut app);

    handle_overlay_key(&mut app, key(KeyCode::Char('a'))).await;
    handle_overlay_key(&mut app, key(KeyCode::Enter)).await;
    handle_overlay_key(&mut app, key(KeyCode::Char('b'))).await;

    if let Some(OverlayState::Prompt { surface, .. }) = app.focused_input_overlay() {
        assert_eq!(surface.textarea.lines(), &["a", "b"]);
    } else {
        panic!(
            "Expected Prompt overlay (legacy submit_on_enter=false should not submit on plain Enter)"
        );
    }
}

#[tokio::test]
async fn test_provider_form_paste_reaches_every_field() {
    let mut app = test_app();

    for field in 0..4 {
        crate::overlay::open_provider_form(&mut app, None);

        if let OverlayState::ProviderForm {
            focused_field,
            name,
            base_url,
            api_key,
            default_model,
            ..
        } = &mut app.overlay
        {
            *focused_field = field;
            match field {
                0 => name.mode = PopupMode::Normal,
                1 => base_url.mode = PopupMode::Normal,
                2 => api_key.mode = PopupMode::Normal,
                3 => default_model.mode = PopupMode::Normal,
                _ => unreachable!(),
            }
        } else {
            panic!("Expected ProviderForm overlay");
        }

        assert!(crate::overlay::try_paste_text_overlay(
            &mut app,
            "hello\nworld"
        ));

        match &app.overlay {
            OverlayState::ProviderForm {
                name,
                base_url,
                api_key,
                default_model,
                ..
            } => {
                let surface = match field {
                    0 => name,
                    1 => base_url,
                    2 => api_key,
                    3 => default_model,
                    _ => unreachable!(),
                };

                assert_eq!(surface.mode, PopupMode::Insert);
                assert_eq!(surface.content_for_send(), "hello world");
            }
            _ => panic!("Expected ProviderForm overlay"),
        }
    }
}

#[tokio::test]
async fn test_open_continue_popup_sets_purpose() {
    let mut app = test_app();
    let session_id = uuid::Uuid::new_v4();

    // Add a session
    let session = rsi_common::types::Session {
        context_fill_pct: None,
        id: session_id,
        provider: rsi_common::types::SessionProvider::Claude,
        claude_session_id: None,
        query: "test".to_string(),
        title: None,
        agent_role: None,
        epic_spawn_ordinal: None,
        description: None,
        short_summary: None,
        pending_question: None,
        pending_archive: false,
        working_dir: std::path::PathBuf::from("/custom/path"),
        git_branch: None,
        status: rsi_common::types::SessionStatus::Completed,
        project_id: None,
        session_kind: rsi_common::types::SessionKind::Standard,
        pinned_at: None,
        testing_needed_at: None,
        rotation_disabled_at: None,
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
        cost_usd: None,
        duration_ms: None,
        num_turns: None,
        model: None,
        input_tokens: None,
        output_tokens: None,
        context_window: None,
        resolved_context_budget: None,
        usage_limit_hold_until: None,
        total_input_tokens: None,
        total_prompt_tokens: None,
        total_output_tokens: None,
        total_cache_creation_tokens: None,
        total_cache_read_tokens: None,
        stop_reason: None,
        context_usage_confidence: rsi_common::types::ContextUsageConfidence::default(),
        continued_from: None,
        handoff_filepath: None,
        active_task: None,
        group_id: None,
        scheduled_job_id: None,
        pipeline_artifact: None,
        workflow_id: None,
        workflow_id_override: None,
        rotation_depth: 0,
        retry_attempt: None,
        max_retries: None,
        daemon_input_tokens: None,
        daemon_output_tokens: None,
        effort: None,
        issue_identifier: None,
        issue_url: None,
        issue_tracker_id: None,
        rating: None,
        harness_version_hash: None,
        test_passed: None,
        clippy_passed: None,
        turn_count: None,
        retry_count: None,
        approval_wait_ms: None,
        work_time_ms: None,
        approval_started_at: None,
        sandbox_kind: None,
        sandbox_root: None,
        sandbox_branch: None,
        sandbox_cleanup_state: None,
        tag: String::new(),
        tags: Vec::new(),
        parent_id: None,
        lead_session_id: None,
        is_eval: false,
        capability_class: None,
        topology_node_id: None,
        topology_iteration: 0,
        provider_cli_version: None,
        provider_capabilities: Vec::new(),
        thinking_tokens: None,
        service_tier: None,
        cache_creation_1h_tokens: None,
        cache_creation_5m_tokens: None,
        permission_denial_count: None,
        subagent_stats_json: None,
        queued_turn_count: None,
        terminal_reason: None,
        provider_model_mismatch: None,
    };
    app.sessions
        .insert(session_id, crate::types::SessionState::new(session));

    prompt::open_continue_popup(&mut app, session_id);

    match &app.overlay {
        OverlayState::Prompt {
            purpose,
            working_dir,
            ..
        } => {
            use crate::types::PromptPurpose;
            assert_eq!(*purpose, PromptPurpose::ContinueSession(session_id));
            assert_eq!(working_dir, &std::path::PathBuf::from("/custom/path"));
        }
        _ => panic!("Expected Prompt overlay"),
    }
}

#[tokio::test]
async fn test_submit_prompt_routes_to_continue_session() {
    let mut app = test_app();
    let session_id = uuid::Uuid::new_v4();

    // Add a completed session
    let session = rsi_common::types::Session {
        context_fill_pct: None,
        id: session_id,
        provider: rsi_common::types::SessionProvider::Claude,
        claude_session_id: Some("abc123".to_string()),
        query: "original".to_string(),
        title: None,
        agent_role: None,
        epic_spawn_ordinal: None,
        description: None,
        short_summary: None,
        working_dir: std::path::PathBuf::from("/tmp"),
        git_branch: None,
        status: rsi_common::types::SessionStatus::Completed,
        project_id: None,
        session_kind: rsi_common::types::SessionKind::Standard,
        pinned_at: None,
        testing_needed_at: None,
        rotation_disabled_at: None,
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
        cost_usd: None,
        duration_ms: None,
        num_turns: None,
        model: None,
        input_tokens: None,
        output_tokens: None,
        context_window: None,
        resolved_context_budget: None,
        usage_limit_hold_until: None,
        total_input_tokens: None,
        total_prompt_tokens: None,
        total_output_tokens: None,
        total_cache_creation_tokens: None,
        total_cache_read_tokens: None,
        stop_reason: None,
        context_usage_confidence: rsi_common::types::ContextUsageConfidence::default(),
        continued_from: None,
        handoff_filepath: None,
        active_task: None,
        group_id: None,
        scheduled_job_id: None,
        pipeline_artifact: None,
        workflow_id: None,
        workflow_id_override: None,
        pending_question: None,
        pending_archive: false,
        rotation_depth: 0,
        retry_attempt: None,
        max_retries: None,
        daemon_input_tokens: None,
        daemon_output_tokens: None,
        effort: None,
        issue_identifier: None,
        issue_url: None,
        issue_tracker_id: None,
        rating: None,
        harness_version_hash: None,
        test_passed: None,
        clippy_passed: None,
        turn_count: None,
        retry_count: None,
        approval_wait_ms: None,
        work_time_ms: None,
        approval_started_at: None,
        sandbox_kind: None,
        sandbox_root: None,
        sandbox_branch: None,
        sandbox_cleanup_state: None,
        tag: String::new(),
        tags: Vec::new(),
        parent_id: None,
        lead_session_id: None,
        is_eval: false,
        capability_class: None,
        topology_node_id: None,
        topology_iteration: 0,
        provider_cli_version: None,
        provider_capabilities: Vec::new(),
        thinking_tokens: None,
        service_tier: None,
        cache_creation_1h_tokens: None,
        cache_creation_5m_tokens: None,
        permission_denial_count: None,
        subagent_stats_json: None,
        queued_turn_count: None,
        terminal_reason: None,
        provider_model_mismatch: None,
    };
    app.sessions
        .insert(session_id, crate::types::SessionState::new(session));

    // Open continue popup and type a query
    prompt::open_continue_popup(&mut app, session_id);
    handle_overlay_key(&mut app, key(KeyCode::Char('h'))).await;
    handle_overlay_key(&mut app, key(KeyCode::Char('i'))).await;

    // Submit
    handle_overlay_key(&mut app, ctrl_key(KeyCode::Enter)).await;

    // The submit went to the continue path, which has no daemon here: the
    // notice says so, and the pop-up is still open with what was typed.
    assert!(
        crate::app::app_test_helpers::notification_texts(&app)
            .contains(&"Not connected to daemon".to_owned()),
        "{:?}",
        crate::app::app_test_helpers::notification_texts(&app)
    );
    assert_eq!(continue_popup_lines(&app), Some(vec!["hi".to_owned()]));
}

#[tokio::test]
async fn test_dd_deletes_line_in_overlay() {
    let mut app = test_app();
    prompt::open_blank_popup(&mut app);

    // Type "hello"
    for c in "hello".chars() {
        handle_overlay_key(&mut app, key(KeyCode::Char(c))).await;
    }

    // Switch to normal mode
    handle_overlay_key(&mut app, key(KeyCode::Esc)).await;

    // 'd' enters operator-pending, second 'd' deletes the line
    handle_overlay_key(&mut app, key(KeyCode::Char('d'))).await;

    // Verify pending operator is set
    if let Some(OverlayState::Prompt { surface, .. }) = app.focused_input_overlay() {
        assert_eq!(surface.vim_state.pending_operator, Some('d'));
    } else {
        panic!("Expected Prompt overlay");
    }

    // Second 'd' completes dd
    handle_overlay_key(&mut app, key(KeyCode::Char('d'))).await;

    // Line should be deleted (textarea empty)
    if let Some(OverlayState::Prompt { surface, .. }) = app.focused_input_overlay() {
        assert!(surface.textarea.lines().join("").is_empty());
        assert_eq!(surface.vim_state.pending_operator, None);
    } else {
        panic!("Expected Prompt overlay");
    }
}

#[tokio::test]
async fn test_dw_deletes_word_in_overlay() {
    let mut app = test_app();
    prompt::open_blank_popup(&mut app);

    // Type "hello world"
    for c in "hello world".chars() {
        handle_overlay_key(&mut app, key(KeyCode::Char(c))).await;
    }

    // Switch to normal mode, go to start of line
    handle_overlay_key(&mut app, key(KeyCode::Esc)).await;
    handle_overlay_key(&mut app, key(KeyCode::Char('0'))).await;

    // 'dw' should delete first word
    handle_overlay_key(&mut app, key(KeyCode::Char('d'))).await;
    handle_overlay_key(&mut app, key(KeyCode::Char('w'))).await;

    if let Some(OverlayState::Prompt { surface, .. }) = app.focused_input_overlay() {
        let text = surface.textarea.lines().join("");
        assert_eq!(text, "world");
    } else {
        panic!("Expected Prompt overlay");
    }
}

// === Sandbox toggle tests ===

#[tokio::test]
async fn prompt_overlay_sandbox_toggle() {
    let mut app = test_app();

    // Open a Blank popup — sandbox_enabled starts on for every new session.
    crate::overlay::open_blank_popup(&mut app);

    let sandbox_enabled_before = match app.focused_input_overlay() {
        Some(OverlayState::Prompt {
            sandbox_enabled, ..
        }) => *sandbox_enabled,
        _ => panic!("Expected Prompt overlay"),
    };
    assert!(sandbox_enabled_before, "sandbox_enabled should start true");

    // Plain `s` reaches shared text handling instead of changing sandbox state.
    handle_overlay_key(&mut app, key(KeyCode::Char('s'))).await;
    let plain_s_text = match app.focused_input_overlay() {
        Some(OverlayState::Prompt { surface, .. }) => surface.textarea.lines().join(""),
        _ => panic!("Expected Prompt overlay"),
    };
    assert_eq!(plain_s_text, "s");

    // With sandbox_supported=false (default), Ctrl+B is a no-op.
    handle_overlay_key(&mut app, key(KeyCode::Esc)).await;
    handle_overlay_key(&mut app, ctrl_key(KeyCode::Char('b'))).await;
    let sandbox_enabled_no_caps = match app.focused_input_overlay() {
        Some(OverlayState::Prompt {
            sandbox_enabled, ..
        }) => *sandbox_enabled,
        _ => panic!("Expected Prompt overlay"),
    };
    assert!(
        sandbox_enabled_no_caps,
        "Ctrl+B is a no-op when sandbox_supported=false"
    );

    // Enable capability — now Ctrl+B should toggle.
    app.poll.sandbox_supported = true;

    handle_overlay_key(&mut app, ctrl_key(KeyCode::Char('b'))).await;
    let sandbox_enabled_after = match app.focused_input_overlay() {
        Some(OverlayState::Prompt {
            sandbox_enabled, ..
        }) => *sandbox_enabled,
        _ => panic!("Expected Prompt overlay"),
    };
    assert!(
        !sandbox_enabled_after,
        "sandbox_enabled should be false after Ctrl+B toggle with caps"
    );

    // Toggle back on.
    handle_overlay_key(&mut app, ctrl_key(KeyCode::Char('b'))).await;
    let sandbox_enabled_off = match app.focused_input_overlay() {
        Some(OverlayState::Prompt {
            sandbox_enabled, ..
        }) => *sandbox_enabled,
        _ => panic!("Expected Prompt overlay"),
    };
    assert!(
        sandbox_enabled_off,
        "sandbox_enabled should toggle back to true after Ctrl+B"
    );
}

#[tokio::test]
async fn prompt_overlay_modifier_controls_preserve_vim_text_keys() {
    let mut app = test_app();
    app.selected_provider = rsi_common::types::SessionProvider::Claude;
    app.selected_model = Some("claude-opus-5".to_string());
    app.selected_effort = None;
    crate::overlay::open_blank_popup(&mut app);

    // Plain M remains editable text; Ctrl+M opens the prompt model selector.
    handle_overlay_key(&mut app, key(KeyCode::Char('M'))).await;
    let plain_m_text = match app.focused_input_overlay() {
        Some(OverlayState::Prompt { surface, .. }) => surface.textarea.lines().join(""),
        _ => panic!("Expected Prompt overlay"),
    };
    assert_eq!(plain_m_text, "M");

    handle_overlay_key(&mut app, key(KeyCode::Esc)).await;
    handle_overlay_key(&mut app, key(KeyCode::Char('E'))).await;
    assert_eq!(
        app.selected_effort, None,
        "plain E must remain a Vim motion"
    );

    handle_overlay_key(&mut app, ctrl_key(KeyCode::Char('e'))).await;
    assert_eq!(app.selected_effort.as_deref(), Some("xhigh"));

    handle_overlay_key(&mut app, ctrl_key(KeyCode::Char('m'))).await;
    let dropdown_open = match app.focused_input_overlay() {
        Some(OverlayState::Prompt { model_dropdown, .. }) => model_dropdown.open,
        _ => panic!("Expected Prompt overlay"),
    };
    assert!(
        dropdown_open,
        "Ctrl+M should open the prompt model selector"
    );
}

#[tokio::test]
async fn legacy_prompt_uses_modifier_controls() {
    let mut app = test_app();
    app.selected_provider = rsi_common::types::SessionProvider::Claude;
    app.selected_model = Some("claude-opus-5".to_string());
    app.selected_effort = None;
    crate::overlay::open_blank_popup(&mut app);
    app.overlay = app.input_overlays.pop().expect("prompt overlay");
    app.poll.sandbox_supported = true;

    handle_overlay_key(&mut app, key(KeyCode::Char('s'))).await;
    let plain_s_text = match &app.overlay {
        OverlayState::Prompt { surface, .. } => surface.textarea.lines().join(""),
        _ => panic!("Expected Prompt overlay"),
    };
    assert_eq!(plain_s_text, "s");

    handle_overlay_key(&mut app, key(KeyCode::Esc)).await;
    handle_overlay_key(&mut app, ctrl_key(KeyCode::Char('b'))).await;
    let sandbox_disabled = match &app.overlay {
        OverlayState::Prompt {
            sandbox_enabled, ..
        } => !*sandbox_enabled,
        _ => panic!("Expected Prompt overlay"),
    };
    assert!(
        sandbox_disabled,
        "Ctrl+B should toggle sandbox in legacy prompts"
    );

    handle_overlay_key(&mut app, key(KeyCode::Char('E'))).await;
    assert_eq!(
        app.selected_effort, None,
        "plain E must remain a Vim motion"
    );

    handle_overlay_key(&mut app, ctrl_key(KeyCode::Char('e'))).await;
    assert_eq!(app.selected_effort.as_deref(), Some("xhigh"));

    handle_overlay_key(&mut app, ctrl_key(KeyCode::Char('m'))).await;
    let dropdown_open = match &app.overlay {
        OverlayState::Prompt { model_dropdown, .. } => model_dropdown.open,
        _ => panic!("Expected Prompt overlay"),
    };
    assert!(
        dropdown_open,
        "Ctrl+M should open the legacy prompt model selector"
    );
}

// -- RSI-026: QuestionModal submit_on_enter dual-mode coverage ----------------

/// Build a single-question QuestionModal overlay directly for testing the
/// bespoke handler at `crates/rsi/src/overlay/question_modal.rs`. The modal
/// owns its own textarea (no `InputSurface`), so we exercise it without
/// having to wire up a real `WaitingApproval` session.
fn install_question_modal(app: &mut App, mode: PopupMode) -> Uuid {
    let session_id = Uuid::new_v4();
    let questions = vec![rsi_common::types::QuestionItem {
        question: "free-text question".to_string(),
        header: "header".to_string(),
        options: Vec::new(),
        multi_select: false,
    }];
    let mut textarea = ratatui_textarea::TextArea::default();
    textarea.set_cursor_line_style(ratatui::style::Style::default());

    app.overlay = OverlayState::QuestionModal {
        session_id,
        publication_id: Some(Uuid::new_v4()),
        notice: None,
        questions,
        current_question: 0,
        cursor: vec![0],
        selections: vec![crate::types::QuestionSelection::Single(None)],
        textarea: Box::new(textarea),
        mode,
        pending_operator: None,
    };
    session_id
}

/// Press `submit` in the installed modal against a stub daemon that accepts
/// the answer with null, and hand back the request the daemon saw.
async fn press_with_an_accepting_daemon(app: &mut App, submit: KeyEvent) -> serde_json::Value {
    use crate::app::app_test_helpers as helpers;
    let (_directory, listener) = helpers::connect_app_to_stub_socket(app).await;
    let (_, request) = tokio::join!(
        handle_overlay_key(app, submit),
        helpers::answer_next_request(&listener, Ok(serde_json::Value::Null))
    );
    request
}

#[tokio::test]
async fn test_question_modal_plain_enter_submits_in_insert_mode() {
    let mut app = test_app();
    assert!(app.settings.submit_on_enter);
    install_question_modal(&mut app, PopupMode::Insert);

    // Type "answer" in the textarea
    for ch in "answer".chars() {
        handle_overlay_key(&mut app, key(KeyCode::Char(ch))).await;
    }

    // Plain Enter must trigger submit: the daemon sees the typed answer.
    let request = press_with_an_accepting_daemon(&mut app, key(KeyCode::Enter)).await;
    assert_eq!(request["method"], "AnswerQuestion");
    assert_eq!(request["params"]["response_text"], "answer");

    // An accepted answer closes the modal.
    assert!(
        !matches!(app.overlay, OverlayState::QuestionModal { .. }),
        "QuestionModal should be dismissed after plain-Enter submit"
    );
}

#[tokio::test]
async fn test_question_modal_shift_enter_inserts_newline_in_insert_mode() {
    let mut app = test_app();
    install_question_modal(&mut app, PopupMode::Insert);

    handle_overlay_key(&mut app, key(KeyCode::Char('a'))).await;
    handle_overlay_key(&mut app, shift_key(KeyCode::Enter)).await;
    handle_overlay_key(&mut app, key(KeyCode::Char('b'))).await;

    if let OverlayState::QuestionModal { textarea, mode, .. } = &app.overlay {
        assert_eq!(*mode, PopupMode::Insert);
        assert_eq!(textarea.lines(), &["a", "b"]);
    } else {
        panic!("Expected QuestionModal overlay to survive Shift+Enter");
    }
}

#[tokio::test]
async fn test_question_modal_ctrl_enter_still_submits() {
    let mut app = test_app();
    install_question_modal(&mut app, PopupMode::Insert);

    for ch in "hi".chars() {
        handle_overlay_key(&mut app, key(KeyCode::Char(ch))).await;
    }
    let request = press_with_an_accepting_daemon(&mut app, ctrl_key(KeyCode::Enter)).await;
    assert_eq!(request["params"]["response_text"], "hi");

    assert!(
        !matches!(app.overlay, OverlayState::QuestionModal { .. }),
        "Ctrl+Enter must always submit regardless of submit_on_enter"
    );
}

#[tokio::test]
async fn test_question_modal_legacy_plain_enter_inserts_newline() {
    let mut app = test_app();
    app.settings.submit_on_enter = false;
    install_question_modal(&mut app, PopupMode::Insert);

    handle_overlay_key(&mut app, key(KeyCode::Char('a'))).await;
    handle_overlay_key(&mut app, key(KeyCode::Enter)).await;
    handle_overlay_key(&mut app, key(KeyCode::Char('b'))).await;

    if let OverlayState::QuestionModal { textarea, mode, .. } = &app.overlay {
        assert_eq!(*mode, PopupMode::Insert);
        assert_eq!(textarea.lines(), &["a", "b"]);
    } else {
        panic!("Legacy submit_on_enter=false: plain Enter must insert newline, not submit");
    }
}

#[tokio::test]
async fn test_question_modal_normal_mode_plain_enter_advances_question() {
    // Regression guard for the Normal-mode KeyCode::Enter arm in
    // question_modal.rs — it advances to the next question. The new
    // plain-Enter submit branch is gated on PopupMode::Insert, so Normal-mode
    // Enter must NOT be intercepted by the submit path.
    let mut app = test_app();
    let session_id = Uuid::new_v4();
    let questions = vec![
        rsi_common::types::QuestionItem {
            question: "q1".to_string(),
            header: "h1".to_string(),
            options: vec![rsi_common::types::QuestionOption {
                label: "yes".to_string(),
                description: String::new(),
            }],
            multi_select: false,
        },
        rsi_common::types::QuestionItem {
            question: "q2".to_string(),
            header: "h2".to_string(),
            options: vec![rsi_common::types::QuestionOption {
                label: "yes".to_string(),
                description: String::new(),
            }],
            multi_select: false,
        },
    ];
    let mut textarea = ratatui_textarea::TextArea::default();
    textarea.set_cursor_line_style(ratatui::style::Style::default());

    app.overlay = OverlayState::QuestionModal {
        session_id,
        publication_id: Some(Uuid::new_v4()),
        notice: None,
        questions,
        current_question: 0,
        cursor: vec![0, 0],
        selections: vec![
            crate::types::QuestionSelection::Single(None),
            crate::types::QuestionSelection::Single(None),
        ],
        textarea: Box::new(textarea),
        mode: PopupMode::Normal,
        pending_operator: None,
    };

    handle_overlay_key(&mut app, key(KeyCode::Enter)).await;

    if let OverlayState::QuestionModal {
        current_question, ..
    } = &app.overlay
    {
        assert_eq!(
            *current_question, 1,
            "Normal-mode plain Enter must advance current_question to next index"
        );
    } else {
        panic!("Normal-mode plain Enter must not submit the modal");
    }
}

#[tokio::test]
async fn test_question_modal_legacy_ctrl_enter_still_submits() {
    let mut app = test_app();
    app.settings.submit_on_enter = false;
    install_question_modal(&mut app, PopupMode::Insert);

    for ch in "hi".chars() {
        handle_overlay_key(&mut app, key(KeyCode::Char(ch))).await;
    }
    let request = press_with_an_accepting_daemon(&mut app, ctrl_key(KeyCode::Enter)).await;
    assert_eq!(request["params"]["response_text"], "hi");

    assert!(
        !matches!(app.overlay, OverlayState::QuestionModal { .. }),
        "Ctrl+Enter must still submit in legacy submit_on_enter=false mode"
    );
}

#[tokio::test]
async fn test_question_modal_normal_mode_d_declines_and_closes() {
    let mut app = test_app();
    install_question_modal(&mut app, PopupMode::Normal);

    let request = press_with_an_accepting_daemon(&mut app, key(KeyCode::Char('d'))).await;
    assert_eq!(
        request["params"]["response_text"],
        "(declined — no preference; use your best judgment)"
    );

    assert!(
        !matches!(app.overlay, OverlayState::QuestionModal { .. }),
        "Normal-mode d should decline and dismiss the QuestionModal"
    );
}
/// Fake daemon for the Scheduled Jobs paging tests: answers `ListScheduledJobs`
/// from the request's `include_history` and `cursor` (two pages per filter) and
/// records every request.
#[allow(clippy::expect_used)]
fn spawn_paged_schedule_daemon(
    listener: tokio::net::UnixListener,
    default_pages: (Vec<ScheduledJob>, Vec<ScheduledJob>),
    history_page: Vec<ScheduledJob>,
    log: std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
) -> tokio::task::JoinHandle<()> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("schedule client");
        let (reader, mut writer) = stream.into_split();
        let mut lines = BufReader::new(reader).lines();
        while let Some(line) = lines.next_line().await.expect("request read") {
            let request: serde_json::Value = serde_json::from_str(&line).expect("request JSON");
            log.lock().expect("log").push(request.clone());
            let result = match request["method"].as_str() {
                Some("ListScheduledJobHolds") => serde_json::json!([]),
                Some("ListScheduledJobs") => {
                    let history = request["params"]["include_history"] == true;
                    let cursor = request["params"]["cursor"].as_str();
                    let (jobs, next) = match (history, cursor) {
                        (true, _) => (&history_page, None),
                        (false, None) => (&default_pages.0, Some("page-2")),
                        (false, Some(_)) => (&default_pages.1, None),
                    };
                    serde_json::json!({
                        "jobs": jobs,
                        "next_cursor": next,
                        "include_history": history,
                    })
                }
                other => panic!("unexpected request {other:?}"),
            };
            let response = serde_json::json!({
                "jsonrpc": "2.0",
                "id": request["id"].clone(),
                "result": result,
            });
            writer
                .write_all(format!("{response}\n").as_bytes())
                .await
                .expect("response write");
        }
    })
}

fn listed_requests(log: &std::sync::Mutex<Vec<serde_json::Value>>) -> Vec<serde_json::Value> {
    log.lock()
        .expect("log")
        .iter()
        .filter(|request| request["method"] == "ListScheduledJobs")
        .map(|request| request["params"].clone())
        .collect()
}

#[tokio::test]
#[allow(clippy::expect_used)]
async fn schedule_browser_pages_and_toggles_history() {
    let temp_dir =
        crate::test_support::socket_tempdir().expect("temporary schedule socket directory");
    let socket_path = temp_dir.path().join("daemon.sock");
    let listener = tokio::net::UnixListener::bind(&socket_path).expect("schedule listener");
    let first = scheduled_job("active-1");
    let second = scheduled_job("active-2");
    let old = scheduled_job("old-disabled");
    let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let _server = spawn_paged_schedule_daemon(
        listener,
        // The second page repeats `first`, as when a row crosses the filter
        // between pages; the view must not show it twice.
        (vec![first.clone()], vec![first.clone(), second.clone()]),
        vec![first.clone(), second.clone(), old.clone()],
        std::sync::Arc::clone(&log),
    );
    let mut app = test_app_at(socket_path);
    app.client.connect().await.expect("connect schedule client");
    app.poll.connected = true;

    crate::overlay::schedule_browser::open_schedule_browser(&mut app).await;
    let names = |app: &App| -> Vec<String> {
        match &app.overlay {
            OverlayState::ScheduleBrowser { jobs, .. } => {
                jobs.iter().map(|job| job.name.clone()).collect()
            }
            _ => panic!("schedule browser must stay open"),
        }
    };
    let paging = |app: &App| match &app.overlay {
        OverlayState::ScheduleBrowser { paging, .. } => paging.clone(),
        _ => panic!("schedule browser must stay open"),
    };
    assert_eq!(names(&app), ["active-1"]);
    assert!(!paging(&app).include_history, "default filter first");
    assert_eq!(paging(&app).next_cursor.as_deref(), Some("page-2"));

    // `m` loads the next page and skips the row already shown.
    assert!(handle_overlay_key(&mut app, key(KeyCode::Char('m'))).await);
    assert_eq!(names(&app), ["active-1", "active-2"]);
    assert_eq!(paging(&app).next_cursor, None);

    // Nothing left: `m` sends no further request.
    let before = listed_requests(&log).len();
    assert!(handle_overlay_key(&mut app, key(KeyCode::Char('m'))).await);
    assert_eq!(listed_requests(&log).len(), before);

    // `H` reloads the first page with history included, and `r` keeps it.
    assert!(handle_overlay_key(&mut app, key(KeyCode::Char('H'))).await);
    assert_eq!(names(&app), ["active-1", "active-2", "old-disabled"]);
    assert!(paging(&app).include_history);
    assert!(handle_overlay_key(&mut app, key(KeyCode::Char('r'))).await);
    assert!(paging(&app).include_history, "refresh keeps the filter");

    // `H` again returns to the default filter.
    assert!(handle_overlay_key(&mut app, key(KeyCode::Char('H'))).await);
    assert_eq!(names(&app), ["active-1"]);
    assert!(!paging(&app).include_history);

    let requests = listed_requests(&log);
    assert_eq!(requests[0]["include_history"], false);
    assert_eq!(requests[1]["cursor"], "page-2");
    assert_eq!(requests[2]["include_history"], true);
    assert_eq!(requests[3]["include_history"], true);
    assert_eq!(requests[4]["include_history"], false);
}

#[tokio::test]
#[allow(clippy::expect_used)]
async fn schedule_form_return_restores_the_history_filter() {
    let temp_dir =
        crate::test_support::socket_tempdir().expect("temporary schedule socket directory");
    let socket_path = temp_dir.path().join("daemon.sock");
    let listener = tokio::net::UnixListener::bind(&socket_path).expect("schedule listener");
    let active = scheduled_job("active-1");
    let old = scheduled_job("old-disabled");
    let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let _server = spawn_paged_schedule_daemon(
        listener,
        (vec![active.clone()], Vec::new()),
        vec![active.clone(), old.clone()],
        std::sync::Arc::clone(&log),
    );
    let mut app = test_app_at(socket_path);
    app.client.connect().await.expect("connect schedule client");
    app.poll.connected = true;

    crate::overlay::schedule_browser::open_schedule_browser(&mut app).await;
    assert!(handle_overlay_key(&mut app, key(KeyCode::Char('H'))).await);
    assert!(handle_overlay_key(&mut app, key(KeyCode::Char('n'))).await);
    assert!(matches!(app.overlay, OverlayState::ScheduleForm { .. }));

    // Leaving the form returns to the browser with history still included.
    assert!(handle_overlay_key(&mut app, key(KeyCode::Esc)).await);
    match &app.overlay {
        OverlayState::ScheduleBrowser { jobs, paging, .. } => {
            assert!(paging.include_history);
            assert_eq!(jobs.len(), 2, "history rows are back");
        }
        _ => panic!("expected the schedule browser"),
    }
    let requests = listed_requests(&log);
    assert_eq!(requests.last().expect("reload")["include_history"], true);

    // A fresh open (not a form return) starts on the default filter again.
    crate::overlay::schedule_browser::open_schedule_browser(&mut app).await;
    assert!(matches!(
        &app.overlay,
        OverlayState::ScheduleBrowser { paging, .. } if !paging.include_history
    ));
}

/// Which overlay sends the continue.
#[derive(Clone, Copy)]
enum ContinueOverlay {
    Prompt,
    InputModal,
}

/// Type "hi" into `overlay` for a completed session, submit it against a stub
/// daemon that answers with `answer`, and return the app, the session and the
/// request the daemon saw.
async fn submit_hi_from(
    overlay: ContinueOverlay,
    answer: Result<serde_json::Value, serde_json::Value>,
) -> (App, Uuid, serde_json::Value) {
    use crate::app::app_test_helpers as helpers;
    let mut app = test_app();
    let session_id = Uuid::new_v4();
    let mut session =
        helpers::baseline_session(session_id, rsi_common::types::SessionKind::Standard);
    session.status = rsi_common::types::SessionStatus::Completed;
    app.sessions
        .insert(session_id, crate::types::SessionState::new(session));
    let (_directory, listener) = helpers::connect_app_to_stub_socket(&mut app).await;
    match overlay {
        ContinueOverlay::Prompt => {
            prompt::open_continue_popup(&mut app, session_id);
            handle_overlay_key(&mut app, key(KeyCode::Char('h'))).await;
            handle_overlay_key(&mut app, key(KeyCode::Char('i'))).await;
        }
        ContinueOverlay::InputModal => {
            app.overlay = OverlayState::InputModal {
                overlay_id: Uuid::new_v4(),
                surface: crate::input_surface::InputSurface::new_insert_with_content(vec![
                    "hi".to_owned(),
                ]),
                session_id,
            };
        }
    }
    let (_, request) = tokio::join!(
        handle_overlay_key(&mut app, ctrl_key(KeyCode::Enter)),
        helpers::answer_next_request(&listener, answer)
    );
    (app, session_id, request)
}

fn input_bar_lines(app: &App, session_id: Uuid) -> Vec<String> {
    app.sessions[&session_id]
        .input_bar
        .surface
        .textarea
        .lines()
        .to_vec()
}

#[tokio::test]
async fn an_uncertain_continue_from_an_overlay_keeps_the_prompt_cleared_and_shows_the_line() {
    use crate::app::app_test_helpers as helpers;
    let invocation = Uuid::new_v4();
    let short = invocation.simple().to_string()[..8].to_owned();
    for overlay in [ContinueOverlay::Prompt, ContinueOverlay::InputModal] {
        let answer = Err(helpers::turn_attempt_uncertain_error(invocation, true));
        let (app, session_id, request) = submit_hi_from(overlay, answer).await;
        assert_eq!(request["method"], "ContinueSession");
        assert!(matches!(app.overlay, OverlayState::None));
        assert_eq!(
            input_bar_lines(&app, session_id),
            [""],
            "attempt recorded, not put back"
        );
        assert!(
            helpers::notification_texts(&app).contains(&format!(
                "Attempt recorded; delivery unknown (invocation {short}). Check the transcript before sending again."
            )),
            "{:?}",
            helpers::notification_texts(&app)
        );
    }
}

#[tokio::test]
async fn a_refused_continue_from_an_overlay_restores_the_prompt() {
    use crate::app::app_test_helpers as helpers;
    for overlay in [ContinueOverlay::Prompt, ContinueOverlay::InputModal] {
        let answer = Err(serde_json::json!({"code": -32000, "message": "refused by test"}));
        let (app, session_id, _) = submit_hi_from(overlay, answer).await;
        // The expanded editor and the input bar are one draft: the text goes
        // back to the bar. The pop-up has a text of its own: it stays open
        // with it and the bar is not touched.
        let (in_the_bar, in_the_popup) = match overlay {
            ContinueOverlay::InputModal => ("hi", None),
            ContinueOverlay::Prompt => ("", Some(vec!["hi".to_owned()])),
        };
        assert_eq!(input_bar_lines(&app, session_id), [in_the_bar]);
        assert_eq!(continue_popup_lines(&app), in_the_popup);
        assert!(
            helpers::notification_texts(&app).iter().any(|text| text
                .starts_with("Continue failed:")
                && text.contains("refused by test"))
        );
    }
}

#[tokio::test]
async fn an_accepted_continue_from_an_overlay_shows_resuming() {
    use crate::app::app_test_helpers as helpers;
    for overlay in [ContinueOverlay::Prompt, ContinueOverlay::InputModal] {
        let (app, session_id, _) = submit_hi_from(overlay, Ok(serde_json::Value::Null)).await;
        assert_eq!(input_bar_lines(&app, session_id), [""]);
        assert!(helpers::notification_texts(&app).contains(&"Session resuming...".to_owned()));
    }
}

/// The lines of the `:continue` pop-up while it is open.
fn continue_popup_lines(app: &App) -> Option<Vec<String>> {
    match &app.overlay {
        OverlayState::Prompt {
            surface,
            purpose: crate::types::PromptPurpose::ContinueSession(_),
            ..
        } => Some(surface.textarea.lines().to_vec()),
        _ => None,
    }
}

const BAR_DRAFT: &str = "draft-kept-in-the-bar";
const POPUP_TEXT: &str = "typed-in-the-pop-up";

/// A completed session open in the detail pane with `BAR_DRAFT` in its input
/// bar, and over it the `:continue` pop-up with `POPUP_TEXT` typed into it.
async fn popup_over_a_draft() -> (App, Uuid) {
    let mut app = crate::app::app_test_helpers::with_session_list(1);
    let session_id = app.selected_session_id().expect("fixture session");
    app.open_session_in_current_pane(session_id);
    let state = app.sessions.get_mut(&session_id).expect("session");
    state.session.status = rsi_common::types::SessionStatus::Completed;
    state.input_bar.surface =
        crate::input_surface::InputSurface::new_insert_with_content(vec![BAR_DRAFT.to_owned()]);
    state.input_bar.surface.mode = PopupMode::Normal;
    prompt::open_continue_popup(&mut app, session_id);
    for character in POPUP_TEXT.chars() {
        handle_overlay_key(&mut app, key(KeyCode::Char(character))).await;
    }
    (app, session_id)
}

/// Send the pop-up's text to a stub daemon that answers the continue with
/// `answer`; the request it saw.
async fn send_the_popup(
    app: &mut App,
    answer: Result<serde_json::Value, serde_json::Value>,
) -> serde_json::Value {
    use crate::app::app_test_helpers as helpers;
    let (_directory, listener) = helpers::connect_app_to_stub_socket(app).await;
    let (_, request) = tokio::join!(
        handle_overlay_key(app, ctrl_key(KeyCode::Enter)),
        helpers::answer_next_request(&listener, answer)
    );
    request
}

/// The whole screen at 100x30, one string per row.
fn drawn_rows(app: &mut App) -> Vec<String> {
    let _pinned = crate::ui::theme::pin_theme_state();
    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30)).expect("terminal");
    terminal
        .draw(|frame| crate::ui::render(frame, app))
        .expect("draw");
    let buffer = terminal.backend().buffer();
    (0..30)
        .map(|y| (0..100).map(|x| buffer[(x, y)].symbol()).collect())
        .collect()
}

fn on_the_screen(rows: &[String], text: &str) -> bool {
    rows.iter().any(|row| row.contains(text))
}

#[tokio::test]
async fn a_failed_continue_from_the_popup_keeps_the_bars_draft_and_the_popup_with_its_text() {
    use crate::app::app_test_helpers as helpers;
    let (mut app, session_id) = popup_over_a_draft().await;
    let rows = drawn_rows(&mut app);
    assert!(on_the_screen(&rows, BAR_DRAFT), "{}", rows.join("\n"));
    assert!(on_the_screen(&rows, POPUP_TEXT), "{}", rows.join("\n"));

    let refusal = Err(serde_json::json!({"code": -32000, "message": "refused by test"}));
    let request = send_the_popup(&mut app, refusal).await;

    assert_eq!(request["method"], "ContinueSession");
    assert!(
        request["params"].to_string().contains(POPUP_TEXT),
        "{request}"
    );
    assert!(
        helpers::notification_texts(&app)
            .contains(&"Continue failed: RPC error (-32000): refused by test".to_owned()),
        "{:?}",
        helpers::notification_texts(&app)
    );
    assert_eq!(input_bar_lines(&app, session_id), [BAR_DRAFT]);
    assert_eq!(
        continue_popup_lines(&app),
        Some(vec![POPUP_TEXT.to_owned()])
    );
    let rows = drawn_rows(&mut app);
    assert!(
        on_the_screen(&rows, BAR_DRAFT),
        "the bar's draft is as it was:\n{}",
        rows.join("\n")
    );
    assert!(
        on_the_screen(&rows, POPUP_TEXT),
        "the pop-up is open with what was typed:\n{}",
        rows.join("\n")
    );

    // The operator sends again without retyping. This time the daemon takes
    // it: the pop-up closes, and the bar's draft is still the bar's.
    let request = send_the_popup(&mut app, Ok(serde_json::Value::Null)).await;
    assert_eq!(request["method"], "ContinueSession");
    assert!(
        request["params"].to_string().contains(POPUP_TEXT),
        "{request}"
    );
    assert!(matches!(app.overlay, OverlayState::None));
    assert_eq!(input_bar_lines(&app, session_id), [BAR_DRAFT]);
    let rows = drawn_rows(&mut app);
    assert!(on_the_screen(&rows, BAR_DRAFT), "{}", rows.join("\n"));
}

#[tokio::test]
async fn an_uncertain_continue_from_the_popup_closes_it_and_leaves_the_bars_draft() {
    use crate::app::app_test_helpers as helpers;
    let (mut app, session_id) = popup_over_a_draft().await;
    let invocation = Uuid::from_u128(0x0123_abcd_4567_89ef_0123_4567_89ab_cdef);

    let uncertain = Err(helpers::turn_attempt_uncertain_error(invocation, false));
    let request = send_the_popup(&mut app, uncertain).await;

    assert_eq!(request["method"], "ContinueSession");
    assert!(
        helpers::notification_texts(&app).contains(
            &"Attempt recorded; delivery unknown (invocation 0123abcd). Check the transcript before sending again."
                .to_owned()
        ),
        "{:?}",
        helpers::notification_texts(&app)
    );
    assert!(
        matches!(app.overlay, OverlayState::None),
        "the pop-up is closed: nothing invites a second send"
    );
    assert_eq!(input_bar_lines(&app, session_id), [BAR_DRAFT]);
    let rows = drawn_rows(&mut app);
    assert!(
        on_the_screen(&rows, BAR_DRAFT),
        "the bar's draft is as it was:\n{}",
        rows.join("\n")
    );
    assert!(
        !on_the_screen(&rows, POPUP_TEXT),
        "the text that may have been delivered is nowhere to send again:\n{}",
        rows.join("\n")
    );
}

#[tokio::test]
async fn a_failed_continue_for_a_session_that_left_the_list_keeps_the_popup_with_its_text() {
    use crate::app::app_test_helpers as helpers;
    let (mut app, session_id) = popup_over_a_draft().await;
    app.sessions.remove(&session_id);
    app.session_order.retain(|id| *id != session_id);
    app.filtered_session_order.retain(|id| *id != session_id);

    let refusal = Err(serde_json::json!({"code": -32000, "message": "session not found"}));
    let request = send_the_popup(&mut app, refusal).await;

    assert_eq!(request["method"], "ContinueSession");
    assert!(
        helpers::notification_texts(&app)
            .contains(&"Continue failed: RPC error (-32000): session not found".to_owned()),
        "{:?}",
        helpers::notification_texts(&app)
    );
    assert_eq!(
        continue_popup_lines(&app),
        Some(vec![POPUP_TEXT.to_owned()])
    );
    let rows = drawn_rows(&mut app);
    assert!(
        on_the_screen(&rows, POPUP_TEXT),
        "the pop-up is open with what was typed:\n{}",
        rows.join("\n")
    );
}

const LINE_TEXT: &str = "typed-on-the-command-line";

/// A completed session selected in the session list, with `BAR_DRAFT` in its
/// input bar, and the app connected to a stub socket.
async fn selected_session_with_a_draft() -> (App, Uuid, tempfile::TempDir, tokio::net::UnixListener)
{
    let mut app = crate::app::app_test_helpers::with_session_list(1);
    let session_id = app.selected_session_id().expect("fixture session");
    let state = app.sessions.get_mut(&session_id).expect("session");
    state.session.status = rsi_common::types::SessionStatus::Completed;
    state.input_bar.surface =
        crate::input_surface::InputSurface::new_insert_with_content(vec![BAR_DRAFT.to_owned()]);
    state.input_bar.surface.mode = PopupMode::Normal;
    let (directory, listener) =
        crate::app::app_test_helpers::connect_app_to_stub_socket(&mut app).await;
    (app, session_id, directory, listener)
}

/// Type `:continue <LINE_TEXT>` and Enter, key by key, to a stub daemon that
/// answers the continue with `answer`; the request it saw.
async fn send_from_the_command_line(
    app: &mut App,
    listener: &tokio::net::UnixListener,
    answer: Result<serde_json::Value, serde_json::Value>,
) -> serde_json::Value {
    use crate::app::app_test_helpers as helpers;
    let line = format!("continue {LINE_TEXT}");
    crate::event::step_once(app, key(KeyCode::Char(':'))).await;
    for character in line.chars() {
        crate::event::step_once(app, key(KeyCode::Char(character))).await;
    }
    assert!(
        matches!(&app.overlay, OverlayState::CommandPalette { query, .. } if *query == line),
        "the command line holds what was typed"
    );
    let sent = async {
        tokio::join!(
            crate::event::step_once(app, key(KeyCode::Enter)),
            helpers::answer_next_request(listener, answer)
        )
    };
    let answered = tokio::time::timeout(std::time::Duration::from_secs(10), sent).await;
    let Ok(((), request)) = answered else {
        panic!(
            "the command line sent no request: {:?}",
            helpers::notification_texts(app)
        );
    };
    request
}

#[tokio::test]
async fn a_failed_continue_from_the_command_line_puts_its_text_in_the_popup_to_send_again() {
    use crate::app::app_test_helpers as helpers;
    let (mut app, session_id, _directory, listener) = selected_session_with_a_draft().await;

    let refusal = Err(serde_json::json!({"code": -32000, "message": "refused by test"}));
    let request = send_from_the_command_line(&mut app, &listener, refusal).await;

    assert_eq!(request["method"], "ContinueSession");
    assert!(
        request["params"]
            .to_string()
            .contains(&session_id.to_string()),
        "{request}"
    );
    assert!(
        request["params"].to_string().contains(LINE_TEXT),
        "{request}"
    );
    assert!(
        helpers::notification_texts(&app)
            .contains(&"Continue failed: RPC error (-32000): refused by test".to_owned()),
        "{:?}",
        helpers::notification_texts(&app)
    );
    // The text is in the `:continue` pop-up of that session, on the screen,
    // and the bar's own draft is as it was.
    assert_eq!(continue_popup_lines(&app), Some(vec![LINE_TEXT.to_owned()]));
    assert!(matches!(
        &app.overlay,
        OverlayState::Prompt {
            purpose: crate::types::PromptPurpose::ContinueSession(id),
            ..
        } if *id == session_id
    ));
    assert_eq!(input_bar_lines(&app, session_id), [BAR_DRAFT]);
    let rows = drawn_rows(&mut app);
    assert!(
        on_the_screen(&rows, LINE_TEXT),
        "the pop-up is open with what was typed:\n{}",
        rows.join("\n")
    );

    // The send key, with no key between: the same text goes out, the daemon
    // takes it, and the pop-up closes.
    let request = send_the_popup(&mut app, Ok(serde_json::Value::Null)).await;
    assert_eq!(request["method"], "ContinueSession");
    assert!(
        request["params"]
            .to_string()
            .contains(&session_id.to_string()),
        "{request}"
    );
    assert!(
        request["params"].to_string().contains(LINE_TEXT),
        "{request}"
    );
    assert!(matches!(app.overlay, OverlayState::None));
    assert!(
        helpers::notification_texts(&app).contains(&"Session resuming...".to_owned()),
        "{:?}",
        helpers::notification_texts(&app)
    );

    // The session's own draft is still in its bar when the session is opened.
    assert_eq!(input_bar_lines(&app, session_id), [BAR_DRAFT]);
    app.open_session_in_current_pane(session_id);
    let rows = drawn_rows(&mut app);
    assert!(
        on_the_screen(&rows, BAR_DRAFT),
        "the bar's draft is as it was:\n{}",
        rows.join("\n")
    );
}

#[tokio::test]
async fn a_failed_continue_from_the_command_line_can_be_edited_before_it_is_sent_again() {
    let (mut app, _session_id, _directory, listener) = selected_session_with_a_draft().await;
    let refusal = Err(serde_json::json!({"code": -32000, "message": "refused by test"}));
    send_from_the_command_line(&mut app, &listener, refusal).await;

    // The cursor stands after the text: what is typed now follows it.
    for character in "-and-more".chars() {
        handle_overlay_key(&mut app, key(KeyCode::Char(character))).await;
    }
    let edited = format!("{LINE_TEXT}-and-more");
    assert_eq!(continue_popup_lines(&app), Some(vec![edited.clone()]));
    let rows = drawn_rows(&mut app);
    assert!(on_the_screen(&rows, &edited), "{}", rows.join("\n"));

    // A second refusal leaves the pop-up as it is, as for any continue typed
    // in it.
    let refusal = Err(serde_json::json!({"code": -32000, "message": "refused again"}));
    let request = send_the_popup(&mut app, refusal).await;
    assert!(request["params"].to_string().contains(&edited), "{request}");
    assert_eq!(continue_popup_lines(&app), Some(vec![edited]));
}

#[tokio::test]
async fn an_uncertain_and_an_accepted_continue_from_the_command_line_leave_no_popup() {
    use crate::app::app_test_helpers as helpers;
    let invocation = Uuid::from_u128(0x0123_abcd_4567_89ef_0123_4567_89ab_cdef);
    let answers = [
        (
            Err(helpers::turn_attempt_uncertain_error(invocation, false)),
            "Attempt recorded; delivery unknown (invocation 0123abcd). Check the transcript before sending again.",
        ),
        (Ok(serde_json::Value::Null), "Session resuming..."),
    ];
    for (answer, notice) in answers {
        let (mut app, session_id, _directory, listener) = selected_session_with_a_draft().await;

        let request = send_from_the_command_line(&mut app, &listener, answer).await;

        assert_eq!(request["method"], "ContinueSession");
        assert!(
            helpers::notification_texts(&app).contains(&notice.to_owned()),
            "{:?}",
            helpers::notification_texts(&app)
        );
        assert!(
            matches!(app.overlay, OverlayState::None),
            "{notice}: no pop-up, nothing invites a second send"
        );
        assert_eq!(input_bar_lines(&app, session_id), [BAR_DRAFT], "{notice}");
        let rows = drawn_rows(&mut app);
        assert!(
            !on_the_screen(&rows, LINE_TEXT),
            "{notice}: the text is nowhere to send again:\n{}",
            rows.join("\n")
        );
    }
}
