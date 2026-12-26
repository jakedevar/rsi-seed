use crate::app::App;
use crate::claude_config::{HookEdit, PendingHookSave};
use crate::settings::CustomProviderEntry;
use crate::types::OverlayState;
use rsi_common::claude_hooks::ClaudeHooks;
use rsi_common::operator_config::PutCustomProviderParams;

use super::daemon_config::require_authoritative_config;

/// Replace the provider list with the daemon's and keep every selection index
/// that pointed into it in range.
fn store_custom_providers(app: &mut App, providers: Vec<CustomProviderEntry>) {
    app.settings.custom_providers = providers;
    let len = app.settings.custom_providers.len();
    if app.custom_provider_index.is_some_and(|index| index >= len) {
        app.custom_provider_index = None;
    }
    if app.settings_state.section == crate::types::SettingsSection::ApiProviders {
        let max = len.saturating_sub(1);
        if app.settings_state.selected_index > max {
            app.settings_state.selected_index = max;
        }
    }
    app.needs_model_refresh = true;
    app.mark_dirty();
}

#[allow(clippy::future_not_send)]
async fn reload_custom_providers(app: &mut App) -> bool {
    match app.client.list_custom_providers().await {
        Ok(result) => {
            let providers = result
                .providers
                .into_iter()
                .map(CustomProviderEntry::from)
                .collect();
            store_custom_providers(app, providers);
            true
        }
        Err(error) => {
            // #1380: start-up asks for this; a daemon without it is not an error to show.
            if error.is_method_not_found() {
                tracing::debug!("custom providers not supported by this daemon");
                return false;
            }
            tracing::warn!("Failed to list custom providers: {}", error);
            app.notify_error(format!("Failed to load custom providers: {error}"));
            false
        }
    }
}

/// `LcAction::RefreshCustomProviders`: load the list, then point each daemon
/// model role at the provider the settings select (the daemon resolves the
/// key; a role whose provider is gone is detached).
#[allow(clippy::future_not_send)]
pub async fn refresh_custom_providers(app: &mut App) {
    if !require_authoritative_config(app) {
        return;
    }
    if reload_custom_providers(app).await {
        super::daemon_config::sync_custom_provider_routes(app).await;
    }
}

#[allow(clippy::future_not_send)]
pub async fn put_custom_provider(app: &mut App, params: PutCustomProviderParams) {
    if !require_authoritative_config(app) {
        return;
    }
    let editing = params.id.is_some();
    match app.client.put_custom_provider(params).await {
        Ok(summary) => {
            if matches!(app.overlay, OverlayState::ProviderForm { .. }) {
                app.overlay = OverlayState::None;
            }
            let verb = if editing { "Updated" } else { "Added" };
            app.notify_success(format!("{verb} provider: {}", summary.name));
            reload_custom_providers(app).await;
        }
        Err(error) => {
            tracing::warn!("Failed to save custom provider: {}", error);
            app.notify_error(format!("Failed to save provider: {error}"));
        }
    }
}

#[allow(clippy::future_not_send)]
pub async fn delete_custom_provider(app: &mut App, id: uuid::Uuid) {
    if !require_authoritative_config(app) {
        return;
    }
    match app.client.delete_custom_provider(id).await {
        Ok(_) => {
            app.notify_success("Deleted provider and its stored key");
            reload_custom_providers(app).await;
        }
        Err(error) => {
            tracing::warn!("Failed to delete custom provider: {}", error);
            app.notify_error(format!("Failed to delete provider: {error}"));
        }
    }
}

#[allow(clippy::future_not_send)]
pub async fn refresh_claude_hooks(app: &mut App) {
    if !require_authoritative_config(app) {
        return;
    }
    match app.client.list_claude_hooks().await {
        Ok(view) => app.set_claude_hooks(view),
        Err(error) => {
            // `claude_hooks_requested` stays set, so render does not retry in
            // a loop; a reload or a save asks again.
            tracing::warn!("Failed to read Claude hooks: {}", error);
            app.notify_error(format!(
                "Failed to read ~/.claude/settings.json hooks: {error}"
            ));
        }
    }
}

/// `LcAction::SaveClaudeHooks`: write through the daemon. A stale revision
/// replays `edit` on the current hooks and opens the Overwrite / Reload /
/// Cancel prompt, as the TUI's own write used to.
#[allow(clippy::future_not_send)]
pub async fn save_claude_hooks(
    app: &mut App,
    expected_revision: String,
    hooks: ClaudeHooks,
    edit: HookEdit,
) {
    if !require_authoritative_config(app) {
        return;
    }
    let deleting = matches!(edit, HookEdit::Delete { .. });
    match app.client.put_claude_hooks(expected_revision, hooks).await {
        Ok(Ok(view)) => {
            app.set_claude_hooks(view);
            if matches!(
                app.overlay,
                OverlayState::HookForm { .. } | OverlayState::HookConflictPrompt { .. }
            ) {
                app.overlay = OverlayState::None;
            }
            let max = app.cached_hook_rows.len().saturating_sub(1);
            if app.settings_state.section == crate::types::SettingsSection::ClaudeHooks
                && app.settings_state.selected_index > max
            {
                app.settings_state.selected_index = max;
            }
            app.notify_success(if deleting {
                "Deleted hook. Applies to new Claude sessions."
            } else {
                "Saved. Applies to new Claude sessions."
            });
        }
        Ok(Err(_current_revision)) => match app.client.list_claude_hooks().await {
            Ok(current) => {
                let hooks = edit.apply(current.hooks.clone());
                let revision = current.revision.clone();
                app.set_claude_hooks(current);
                app.overlay = OverlayState::HookConflictPrompt {
                    pending: Box::new(PendingHookSave {
                        edit,
                        revision,
                        hooks,
                    }),
                };
            }
            Err(error) => {
                app.notify_error(format!(
                    "~/.claude/settings.json changed and could not be re-read: {error}"
                ));
            }
        },
        Err(error) => {
            tracing::warn!("Failed to save Claude hooks: {}", error);
            app.notify_error(format!("Failed to save: {error}"));
        }
    }
}

/// `LcAction::RefreshClaudeSkills`: the daemon user's skills (`ListSkills`).
#[allow(clippy::future_not_send)]
pub async fn refresh_claude_skills(app: &mut App) {
    match app.client.list_user_skills().await {
        Ok(listing) => app.set_user_skills(&listing),
        Err(error) => {
            // `claude_skills_requested` stays set, so render does not retry
            // in a loop; a change or a re-entry asks again.
            tracing::warn!("Failed to list Claude skills: {}", error);
            app.notify_error(format!("Failed to list ~/.claude/skills: {error}"));
        }
    }
}

/// `LcAction::OpenSkillPreview`: read SKILL.md through the daemon (`GetSkill`).
#[allow(clippy::future_not_send)]
pub async fn open_skill_preview(app: &mut App, name: String) {
    match app.client.get_user_skill(&name).await {
        Ok(skill) => crate::overlay::open_skill_preview(app, &name, skill.content),
        Err(error) => app.notify_error(format!("Failed to read SKILL.md: {error}")),
    }
}

/// `LcAction::SetSkillEnabled`: the `e` key (`SetSkillEnabled`).
#[allow(clippy::future_not_send)]
pub async fn set_skill_enabled(app: &mut App, name: String, enabled: bool) {
    match app.client.set_skill_enabled(&name, enabled).await {
        Ok(changed) => {
            let verb = if changed.enabled {
                "Enabled"
            } else {
                "Disabled"
            };
            app.notify_success(format!("{verb} skill: {name}"));
            refresh_claude_skills(app).await;
        }
        Err(error) => app.notify_error(format!("Toggle failed: {error}")),
    }
}

/// `LcAction::DeleteSkill`: the confirmed `d d` (`DeleteSkill`), which moves
/// the skill into the daemon's skill trash.
#[allow(clippy::future_not_send)]
pub async fn delete_skill(app: &mut App, name: String) {
    match app.client.delete_skill(&name).await {
        Ok(deleted) => {
            app.notify_success(format!(
                "Deleted skill: {name} (moved to {})",
                deleted.trash_path
            ));
            refresh_claude_skills(app).await;
            let new_max = app
                .cached_user_skills
                .as_ref()
                .map_or(0, |skills| skills.len().saturating_sub(1));
            if app.settings_state.selected_index > new_max {
                app.settings_state.selected_index = new_max;
            }
        }
        Err(error) => app.notify_error(format!("Delete failed: {error}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claude_config::{HookCommand, HookEvent, KnownHookEvent};
    use rsi_common::operator_config::{CustomProviderKeyChange, CustomProviderRole};
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    const FAKE_KEY: &str = "fake-key-3039-tui-not-a-real-credential";

    type Log = Arc<Mutex<Vec<(String, serde_json::Value)>>>;
    type Reply = std::result::Result<serde_json::Value, serde_json::Value>;

    /// A fake daemon on a short socket path (macOS caps socket paths at 104
    /// bytes) that records each request and answers from `reply`.
    async fn app_with_daemon(
        reply: impl Fn(&str, &serde_json::Value) -> Reply + Send + Sync + 'static,
    ) -> (tempfile::TempDir, Log, App) {
        let directory = tempfile::Builder::new()
            .prefix("rsi-oc")
            .tempdir_in("/tmp")
            .expect("temp dir");
        let socket = directory.path().join("d.sock");
        let listener = tokio::net::UnixListener::bind(&socket).expect("bind fake daemon");
        let log = Log::default();
        let recorded = Arc::clone(&log);
        let reply = Arc::new(reply);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let recorded = Arc::clone(&recorded);
                let reply = Arc::clone(&reply);
                tokio::spawn(async move {
                    let (read, mut write) = stream.into_split();
                    let mut lines = BufReader::new(read).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let request: serde_json::Value = serde_json::from_str(&line).unwrap();
                        let method = request["method"].as_str().unwrap_or_default().to_owned();
                        let params = request["params"].clone();
                        recorded
                            .lock()
                            .unwrap()
                            .push((method.clone(), params.clone()));
                        let body = match reply(&method, &params) {
                            Ok(result) => {
                                serde_json::json!({"jsonrpc": "2.0", "id": request["id"], "result": result})
                            }
                            Err(data) => serde_json::json!({"jsonrpc": "2.0", "id": request["id"],
                                "error": {"code": -32602, "message": "refused", "data": data}}),
                        };
                        let _ = write.write_all(format!("{body}\n").as_bytes()).await;
                    }
                });
            }
        });
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        app.client = crate::client::DaemonClient::new(socket);
        app.client.connect().await.expect("connect fake daemon");
        app.poll.connected = true;
        app.poll.authoritative_config_ready = true;
        (directory, log, app)
    }

    fn summary(id: uuid::Uuid, name: &str, key_set: bool) -> serde_json::Value {
        serde_json::json!({
            "id": id, "name": name, "base_url": "https://api.example.invalid/v1",
            "default_model": "m",
            "api_key": if key_set {
                serde_json::json!({"state": "set", "fingerprint": "abc123"})
            } else {
                serde_json::json!({"state": "absent"})
            },
        })
    }

    /// Acceptance: the TUI's provider list is the daemon's `ListCustomProviders`,
    /// and the model roles are pointed at providers by id only.
    #[tokio::test]
    async fn the_tui_reads_the_daemon_provider_list_and_routes_roles_by_id() {
        let (groq, local) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        let providers = serde_json::json!({"providers": [summary(groq, "Groq", true), summary(local, "Local", false)]});
        let (_dir, log, mut app) = app_with_daemon(move |method, params| match method {
            "ListCustomProviders" => Ok(providers.clone()),
            "SetCustomProviderRoute" => Ok(serde_json::json!({
                "role": params["role"], "id": params["id"], "api_key_set": !params["id"].is_null()
            })),
            other => panic!("unexpected {other}"),
        })
        .await;
        app.settings.title_model_custom_provider_id = Some(groq);
        app.settings.dream_model_custom_provider_id = Some(uuid::Uuid::new_v4()); // gone

        refresh_custom_providers(&mut app).await;

        let listed: Vec<_> = app
            .settings
            .custom_providers
            .iter()
            .map(|entry| (entry.id, entry.name.as_str(), entry.api_key_set))
            .collect();
        assert_eq!(listed, [(groq, "Groq", true), (local, "Local", false)]);
        assert_eq!(
            app.settings.custom_providers[0]
                .api_key_fingerprint
                .as_deref(),
            Some("abc123")
        );
        let routes: Vec<_> = log
            .lock()
            .unwrap()
            .iter()
            .filter(|(method, _)| method == "SetCustomProviderRoute")
            .map(|(_, params)| {
                (
                    params["role"].as_str().unwrap().to_owned(),
                    params["id"].clone(),
                )
            })
            .collect();
        assert_eq!(
            routes,
            [
                (
                    CustomProviderRole::TitleModel.as_str().to_owned(),
                    serde_json::json!(groq)
                ),
                ("memory_model_fallback".to_owned(), serde_json::Value::Null),
                ("dream_model".to_owned(), serde_json::Value::Null),
                ("prompt_compile_model".to_owned(), serde_json::Value::Null),
                ("session_summary_model".to_owned(), serde_json::Value::Null),
                ("stall_classifier_model".to_owned(), serde_json::Value::Null),
            ]
        );
    }

    /// The key typed into the form reaches the daemon once and the TUI keeps
    /// no copy: not in its provider list and not in what it persists.
    #[tokio::test]
    async fn a_submitted_key_goes_to_the_daemon_once_and_the_tui_keeps_none() {
        let id = uuid::Uuid::new_v4();
        let created = summary(id, "Groq", true);
        let list = serde_json::json!({"providers": [created.clone()]});
        let (_dir, log, mut app) = app_with_daemon(move |method, _| match method {
            "PutCustomProvider" => Ok(created.clone()),
            "ListCustomProviders" => Ok(list.clone()),
            other => panic!("unexpected {other}"),
        })
        .await;

        put_custom_provider(
            &mut app,
            PutCustomProviderParams {
                id: None,
                name: "Groq".into(),
                base_url: "https://api.example.invalid/v1".into(),
                default_model: "m".into(),
                api_key: CustomProviderKeyChange::Set {
                    secret: FAKE_KEY.into(),
                },
                disable_deferred_tool_loading: None,
            },
        )
        .await;

        let requests = log.lock().unwrap().clone();
        assert_eq!(requests[0].0, "PutCustomProvider");
        assert_eq!(requests[0].1["api_key"]["secret"], FAKE_KEY);
        assert_eq!(
            requests
                .iter()
                .filter(|(_, params)| params.to_string().contains(FAKE_KEY))
                .count(),
            1
        );
        assert_eq!(app.settings.custom_providers[0].id, id);
        assert!(app.settings.custom_providers[0].api_key_set);
        let held = format!("{:?}", app.settings.custom_providers);
        let persisted = serde_json::to_string(&app.settings).unwrap();
        assert_eq!(
            held.matches(FAKE_KEY).count() + persisted.matches(FAKE_KEY).count(),
            0
        );
    }

    /// A stale revision replays the edit on the daemon's current hooks and
    /// opens the conflict prompt, which an overwrite answers with that
    /// revision.
    #[tokio::test]
    async fn a_stale_hooks_revision_replays_the_edit_and_opens_the_conflict_prompt() {
        let current = serde_json::json!({
            "path": "/home/op/.claude/settings.json", "exists": true, "revision": "r2",
            "hooks": {"Stop": [{"hooks": [{"type": "command", "command": "theirs.sh"}]}]},
        });
        let (_dir, log, mut app) = app_with_daemon(move |method, params| match method {
            "PutClaudeHooks" if params["expected_revision"] == "r1" => Err(serde_json::json!({
                "code": "claude_hooks_conflict", "current_revision": "r2"
            })),
            "ListClaudeHooks" => Ok(current.clone()),
            other => panic!("unexpected {other} {params}"),
        })
        .await;
        let edit = HookEdit::Upsert {
            editing: None,
            event: HookEvent::Known(KnownHookEvent::SessionStart),
            matcher: None,
            command: HookCommand {
                kind: "command".into(),
                command: "mine.sh".into(),
                timeout: 60,
            },
        };
        let hooks = edit.apply(ClaudeHooks::new());

        save_claude_hooks(&mut app, "r1".into(), hooks, edit.clone()).await;

        let OverlayState::HookConflictPrompt { pending } = &app.overlay else {
            panic!("expected the conflict prompt");
        };
        assert_eq!(pending.revision, "r2");
        assert_eq!(pending.edit, edit);
        let commands: Vec<_> = crate::claude_config::flatten_hooks(&pending.hooks)
            .into_iter()
            .map(|row| row.command)
            .collect();
        assert_eq!(commands, ["mine.sh", "theirs.sh"]);
        assert_eq!(app.cached_claude_hooks.as_ref().unwrap().revision, "r2");
        assert_eq!(log.lock().unwrap()[1].0, "ListClaudeHooks");
    }

    mod hook_conflict {
        use super::*;
        use crate::action_registry::ActionId;
        use crate::event::step_once;
        use crate::modalkit_types::LcAction;
        use crate::types::{InputMode, Pane, SettingsFocus, SettingsSection};
        use crossterm::event::{
            KeyCode::{self, Char, Enter, Esc, Tab},
            KeyEvent, KeyModifiers,
        };
        use serde_json::{Value, json};

        const BEFORE: [&str; 3] = ["GetDaemonCapabilities", "PutClaudeHooks", "ListClaudeHooks"];

        fn ours() -> Value {
            json!({"PreToolUse": [{"hooks": [{"type": "command", "command": "x"}]}]})
        }

        fn theirs() -> Value {
            json!({"Stop": [{"hooks": [{"type": "command", "command": "theirs.sh", "timeout": 17}]}]})
        }

        fn merged() -> Value {
            json!({"PreToolUse": ours()["PreToolUse"], "Stop": theirs()["Stop"]})
        }

        fn view(revision: &str, hooks: Value) -> Value {
            json!({"path": "/fixture/settings.json", "exists": true, "revision": revision, "hooks": hooks})
        }

        fn requests(log: &Log, expected: &[&str]) {
            let entries = log.lock().unwrap();
            assert_eq!(
                entries
                    .iter()
                    .map(|(name, _)| name.as_str())
                    .collect::<Vec<_>>(),
                expected
            );
        }

        fn cached(app: &App, revision: &str, hooks: Value) {
            let current = app.cached_claude_hooks.as_ref().unwrap();
            assert_eq!(current.revision, revision);
            assert_eq!(serde_json::to_value(&current.hooks).unwrap(), hooks);
        }

        async fn press(app: &mut App, code: KeyCode) {
            step_once(app, KeyEvent::new(code, KeyModifiers::NONE)).await;
        }

        async fn palette(listed: Option<bool>) -> (tempfile::TempDir, Log, Box<App>) {
            let (dir, log, app) = app_with_daemon(move |method, params| match method {
                "GetDaemonCapabilities" => {
                    let mut caps = json!({"version":"1.0.0", "incremental_polling":false, "batch_fetch":false, "health_status":false});
                    if let Some(hooks) = listed {
                        caps["served_methods"] = if hooks {
                            json!(["ListClaudeHooks", "PutClaudeHooks", "ListSkills"])
                        } else {
                            json!(["ListSkills"])
                        };
                    }
                    Ok(caps)
                }
                "PutClaudeHooks" if params["expected_revision"] == "r1" => Err(json!({
                    "code":"claude_hooks_conflict", "current_revision":"r2"
                })),
                "ListClaudeHooks" => Ok(view("r2", theirs())),
                "PutClaudeHooks" => Ok(view("r3", params["hooks"].clone())),
                "ListSkills" => Ok(json!({"skills_dir":"/fixture/skills", "skills":[],
                    "truncated":false, "skipped_outside_root":0})),
                other => panic!("unexpected {other} {params}"),
            }).await;
            let mut app = Box::new(app);
            app.client.get_daemon_capabilities().await.unwrap();
            let path = app.client.socket_path();
            for method in ["ListClaudeHooks", "PutClaudeHooks"] {
                assert_eq!(crate::served_methods::method_listed(path, method), listed);
            }
            let visible = listed != Some(false);
            assert_eq!(
                crate::settings_keys::hidden_sections(path).contains(&SettingsSection::ClaudeHooks),
                !visible
            );
            if visible {
                app.set_claude_hooks(serde_json::from_value(view("r1", json!({}))).unwrap());
            }
            assert!(matches!(app.focused_pane(), Some(Pane::SessionList { .. })));
            assert_eq!(app.input_mode, InputMode::Normal);
            assert!(
                !app.standard_editing() && !app.any_overlay_active() && !app.vim_machine_pending
            );
            assert!(!app.settings_state.query_active && app.pending_lc_actions.is_empty());
            for ch in " ;hooks".chars() {
                press(&mut app, Char(ch)).await;
            }
            let OverlayState::CommandPalette { query, results, .. } = &app.overlay else {
                panic!("expected command palette");
            };
            assert_eq!(query, "hooks");
            assert_eq!(results.contains(&ActionId::Hooks), visible);
            press(&mut app, Enter).await;
            assert!(matches!(app.overlay, OverlayState::None));
            assert!(app.pending_lc_actions.is_empty() && !app.vim_machine_pending);
            requests(&log, &["GetDaemonCapabilities"]);
            if visible {
                assert!(matches!(app.focused_pane(), Some(Pane::Settings)));
                assert_eq!(app.settings_state.section, SettingsSection::ClaudeHooks);
                assert_eq!(app.settings_state.focus, SettingsFocus::Items);
            } else {
                assert!(matches!(app.focused_pane(), Some(Pane::SessionList { .. })));
                assert!(
                    app.notifications
                        .iter()
                        .any(|n| n.message == crate::action_registry::NOT_SERVED_REASON)
                );
            }
            (dir, log, app)
        }

        #[tokio::test]
        async fn hooks_are_hidden_when_omitted_and_available_without_a_method_list() {
            for listed in [Some(false), None] {
                let (_dir, log, mut app) = palette(listed).await;
                if listed.is_none() {
                    press(&mut app, Char('a')).await;
                    assert!(matches!(app.overlay, OverlayState::HookForm { .. }));
                    press(&mut app, Esc).await;
                    assert!(matches!(app.overlay, OverlayState::None));
                }
                requests(&log, &["GetDaemonCapabilities"]);
                crate::served_methods::forget_served_methods(app.client.socket_path());
            }
        }

        fn conflict(app: &App) {
            let OverlayState::HookConflictPrompt { pending } = &app.overlay else {
                panic!("expected the overwrite / reload / cancel prompt");
            };
            assert_eq!(pending.revision, "r2");
            assert_eq!(serde_json::to_value(&pending.hooks).unwrap(), merged());
            cached(app, "r2", theirs());
            assert!(matches!(app.focused_pane(), Some(Pane::Settings)));
            assert_eq!(app.settings_state.focus, SettingsFocus::Categories);
            assert!(!app.vim_machine_pending && !app.overlay_leader_pending);
        }

        async fn stale_save() -> (tempfile::TempDir, Log, Box<App>) {
            let (dir, log, mut app) = palette(Some(true)).await;
            press(&mut app, Char('a')).await;
            assert!(
                matches!(&app.overlay, OverlayState::HookForm { focused_field:0, snapshot_revision, .. } if snapshot_revision == "r1")
            );
            for code in [Tab, Tab, Char('x'), Enter] {
                press(&mut app, code).await;
            }
            assert!(
                matches!(&app.overlay, OverlayState::HookForm { focused_field:2, command, .. } if command == "x")
            );
            let save = LcAction::SaveClaudeHooks {
                expected_revision: "r1".into(),
                hooks: serde_json::from_value(ours()).unwrap(),
                edit: HookEdit::Upsert {
                    editing: None,
                    event: HookEvent::Known(KnownHookEvent::PreToolUse),
                    matcher: None,
                    command: HookCommand {
                        kind: "command".into(),
                        command: "x".into(),
                        timeout: 60,
                    },
                },
            };
            assert_eq!(app.pending_lc_actions, [save.clone()]);
            press(&mut app, Esc).await;
            assert!(matches!(app.overlay, OverlayState::None));
            assert_eq!(app.pending_lc_actions, [save]);
            requests(&log, &["GetDaemonCapabilities"]);
            press(&mut app, Char('h')).await;
            conflict(&app);
            assert!(app.pending_lc_actions.is_empty());
            requests(&log, &BEFORE);
            assert_eq!(
                log.lock().unwrap()[1].1,
                json!({"expected_revision":"r1", "hooks":ours()})
            );
            (dir, log, app)
        }

        async fn simulate_push_drain(app: &mut App) {
            app.apply_notification_stream_event(
                crate::notification_stream::NotificationStreamEvent::Bus(
                    rsi_common::rpc::BusEvent {
                        event_type: "fixture".into(),
                        data: Value::Null,
                        timestamp: chrono::Utc::now(),
                    },
                ),
            );
            for action in std::mem::take(&mut app.pending_lc_actions) {
                crate::action_handler::dispatch_lc_action(app, action).await;
            }
        }

        #[tokio::test]
        async fn modified_hook_choices_and_cancel_leave_no_overwrite_for_settings_or_push() {
            for (mods, choices, cancel) in [
                (KeyModifiers::ALT, "o", Esc),
                (KeyModifiers::CONTROL, "o", Char('c')),
                (KeyModifiers::ALT, "rc", Char('c')),
                (KeyModifiers::CONTROL, "rc", Esc),
            ] {
                let (_dir, log, mut app) = stale_save().await;
                app.pending_lc_actions.push(LcAction::RefreshClaudeSkills);
                for ch in choices.chars() {
                    step_once(&mut app, KeyEvent::new(Char(ch), mods)).await;
                    if ch == 'c' && mods == KeyModifiers::CONTROL {
                        assert!(
                            app.notifications
                                .iter()
                                .any(|n| n.message.contains("Ctrl-C does not quit"))
                        );
                    }
                    conflict(&app);
                    assert_eq!(app.pending_lc_actions, [LcAction::RefreshClaudeSkills]);
                    requests(&log, &BEFORE);
                }
                press(&mut app, cancel).await;
                assert!(matches!(app.overlay, OverlayState::None));
                assert!(
                    app.notifications
                        .iter()
                        .any(|n| n.message.contains("Save canceled"))
                );
                assert_eq!(app.pending_lc_actions, [LcAction::RefreshClaudeSkills]);
                requests(&log, &BEFORE);
                if cancel == Char('c') {
                    simulate_push_drain(&mut app).await;
                    assert!(app.pending_lc_actions.is_empty());
                    requests(&log, &[&BEFORE[..], &["ListSkills"]].concat());
                }
                press(&mut app, Char('l')).await;
                assert_eq!(app.settings_state.focus, SettingsFocus::Items);
                assert!(app.pending_lc_actions.is_empty());
                simulate_push_drain(&mut app).await;
                requests(&log, &[&BEFORE[..], &["ListSkills"]].concat());
                assert!(app.cached_user_skills.is_some());
                cached(&app, "r2", theirs());
                assert!(matches!(app.overlay, OverlayState::None));
                crate::served_methods::forget_served_methods(app.client.socket_path());
            }
        }

        #[tokio::test]
        async fn overwrite_commits_the_merged_hooks_once_before_a_second_o() {
            let (_dir, log, mut app) = stale_save().await;
            app.pending_lc_actions.push(LcAction::RefreshClaudeSkills);
            press(&mut app, Char('o')).await;
            requests(&log, &[&BEFORE[..], &["PutClaudeHooks"]].concat());
            assert_eq!(
                log.lock().unwrap()[3].1,
                json!({"expected_revision":"r2", "hooks":merged()})
            );
            assert!(matches!(app.overlay, OverlayState::None));
            assert!(
                app.notifications
                    .iter()
                    .any(|n| n.message.contains("Saved. Applies to new Claude sessions."))
            );
            cached(&app, "r3", merged());
            assert_eq!(app.pending_lc_actions, [LcAction::RefreshClaudeSkills]);
            press(&mut app, Char('o')).await;
            assert!(matches!(app.overlay, OverlayState::None));
            assert!(matches!(app.focused_pane(), Some(Pane::Settings)));
            assert_eq!(app.pending_lc_actions, [LcAction::RefreshClaudeSkills]);
            requests(&log, &[&BEFORE[..], &["PutClaudeHooks"]].concat());
            simulate_push_drain(&mut app).await;
            press(&mut app, Char('l')).await;
            requests(
                &log,
                &[&BEFORE[..], &["PutClaudeHooks", "ListSkills"]].concat(),
            );
            assert!(app.pending_lc_actions.is_empty());
            assert!(matches!(app.overlay, OverlayState::None));
            cached(&app, "r3", merged());
            crate::served_methods::forget_served_methods(app.client.socket_path());
        }

        #[tokio::test]
        async fn reload_discards_the_edit_and_lists_once_on_the_next_settings_key() {
            let (_dir, log, mut app) = stale_save().await;
            press(&mut app, Char('r')).await;
            assert!(matches!(app.overlay, OverlayState::None));
            assert!(
                app.notifications
                    .iter()
                    .any(|n| n.message.contains("Reloading Claude hooks"))
            );
            assert!(app.cached_claude_hooks.is_none());
            assert_eq!(app.pending_lc_actions, [LcAction::RefreshClaudeHooks]);
            requests(&log, &BEFORE);
            press(&mut app, Char('l')).await;
            assert_eq!(app.settings_state.focus, SettingsFocus::Items);
            assert!(app.pending_lc_actions.is_empty());
            cached(&app, "r2", theirs());
            requests(&log, &[&BEFORE[..], &["ListClaudeHooks"]].concat());
            crate::served_methods::forget_served_methods(app.client.socket_path());
        }
    }

    /// Local #91: the TUI's skills rows are the daemon's (`ListSkills user`),
    /// and the confirmed delete is `DeleteSkill`, whose trash path the notice
    /// names, followed by a fresh listing.
    #[tokio::test]
    async fn skills_list_and_delete_go_through_the_daemon() {
        let deleted = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = Arc::clone(&deleted);
        let (_dir, log, mut app) = app_with_daemon(move |method, params| match method {
            "ListSkills" => {
                let mut skills = vec![serde_json::json!({
                    "name": "beta", "enabled": false, "description": "B", "has_skill_md": true
                })];
                if !seen.load(std::sync::atomic::Ordering::SeqCst) {
                    skills.insert(0, serde_json::json!({
                        "name": "alpha", "enabled": true, "description": null, "has_skill_md": true
                    }));
                }
                Ok(serde_json::json!({
                    "skills_dir": "/home/op/.claude/skills", "skills": skills,
                    "truncated": false, "skipped_outside_root": 0
                }))
            }
            "DeleteSkill" => {
                seen.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(serde_json::json!({
                    "name": params["name"], "enabled": true,
                    "path": "/home/op/.claude/skills/alpha",
                    "trash_path": "/home/op/.rsi/trash/skills/20261019T000000-abcd1234/alpha"
                }))
            }
            other => panic!("unexpected {other} {params}"),
        })
        .await;

        refresh_claude_skills(&mut app).await;
        let rows: Vec<_> = app
            .cached_user_skills
            .clone()
            .unwrap()
            .into_iter()
            .map(|skill| (skill.name, skill.enabled))
            .collect();
        assert_eq!(
            rows,
            [("alpha".to_string(), true), ("beta".to_string(), false)]
        );

        app.settings_state.selected_index = 1;
        delete_skill(&mut app, "alpha".to_string()).await;
        let names: Vec<_> = app
            .cached_user_skills
            .clone()
            .unwrap()
            .into_iter()
            .map(|skill| skill.name)
            .collect();
        assert_eq!(names, ["beta"]);
        assert_eq!(app.settings_state.selected_index, 0);
        assert!(
            app.notifications
                .back()
                .is_some_and(|n| n.message.contains("/home/op/.rsi/trash/skills/")),
            "the notice names the trash path"
        );
        let calls: Vec<_> = log
            .lock()
            .unwrap()
            .iter()
            .map(|(m, p)| (m.clone(), p.clone()))
            .collect();
        assert_eq!(
            calls,
            [
                ("ListSkills".to_string(), serde_json::json!({"user": true})),
                (
                    "DeleteSkill".to_string(),
                    serde_json::json!({"name": "alpha"})
                ),
                ("ListSkills".to_string(), serde_json::json!({"user": true})),
            ]
        );
    }
}
