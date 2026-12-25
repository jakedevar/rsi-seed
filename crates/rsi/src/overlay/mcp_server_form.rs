//! MCP server definition and credential forms.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::app::App;
use crate::modalkit_types::LcAction;
use crate::types::OverlayState;
use rsi_common::mcp::{McpServerDefinition, McpServerSummary, McpTransport};

const FIELD_COUNT: usize = 7;
const ENABLED_FIELD: usize = 6;

fn split_list(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect()
}

pub(crate) fn open_mcp_server_form(app: &mut App, editing: Option<&McpServerSummary>) {
    let definition = editing.map(|summary| summary.definition.clone());
    let definition = definition.unwrap_or_default();
    app.overlay = OverlayState::McpServerForm {
        focused_field: 0,
        id: definition.id,
        command: definition.command,
        args: definition.args.join(","),
        secret_env_names: definition.secret_env_names.join(","),
        working_dir: definition.working_dir.unwrap_or_default(),
        url: definition.url.unwrap_or_default(),
        enabled: definition.enabled,
        editing: None,
    };
}

pub(super) fn handle_mcp_server_form_key(app: &mut App, key: KeyEvent) {
    let focused_field = match &app.overlay {
        OverlayState::McpServerForm { focused_field, .. } => *focused_field,
        _ => return,
    };
    // Standard editing: a real cursor and selection in the focused text field.
    if app.edit_field(key, |overlay| match overlay {
        OverlayState::McpServerForm {
            id,
            command,
            args,
            secret_env_names,
            working_dir,
            url,
            ..
        } => match focused_field {
            0 => Some(id),
            1 => Some(command),
            2 => Some(args),
            3 => Some(secret_env_names),
            4 => Some(working_dir),
            5 => Some(url),
            _ => None,
        },
        _ => None,
    }) != crate::field_edit::FieldKey::Ignored
    {
        return;
    }
    match key.code {
        KeyCode::Tab if key.modifiers.contains(KeyModifiers::SHIFT) => cycle_field(app, false),
        KeyCode::Tab => cycle_field(app, true),
        KeyCode::Enter => submit_mcp_server_form(app),
        KeyCode::Esc => app.overlay = OverlayState::None,
        KeyCode::Char(' ') if focused_field == ENABLED_FIELD => toggle_enabled(app),
        KeyCode::Char(character) => {
            if let OverlayState::McpServerForm {
                focused_field,
                id,
                command,
                args,
                secret_env_names,
                working_dir,
                url,
                ..
            } = &mut app.overlay
            {
                match focused_field {
                    0 => id.push(character),
                    1 => command.push(character),
                    2 => args.push(character),
                    3 => secret_env_names.push(character),
                    4 => working_dir.push(character),
                    5 => url.push(character),
                    _ => {}
                }
            }
        }
        KeyCode::Backspace => {
            if let OverlayState::McpServerForm {
                focused_field,
                id,
                command,
                args,
                secret_env_names,
                working_dir,
                url,
                ..
            } = &mut app.overlay
            {
                match focused_field {
                    0 => id.pop(),
                    1 => command.pop(),
                    2 => args.pop(),
                    3 => secret_env_names.pop(),
                    4 => working_dir.pop(),
                    5 => url.pop(),
                    _ => None,
                };
            }
        }
        _ => {}
    }
}

fn cycle_field(app: &mut App, forward: bool) {
    if let OverlayState::McpServerForm { focused_field, .. } = &mut app.overlay {
        *focused_field = if forward {
            (*focused_field + 1) % FIELD_COUNT
        } else {
            (*focused_field + FIELD_COUNT - 1) % FIELD_COUNT
        };
    }
}

fn toggle_enabled(app: &mut App) {
    if let OverlayState::McpServerForm { enabled, .. } = &mut app.overlay {
        *enabled = !*enabled;
    }
}

fn submit_mcp_server_form(app: &mut App) {
    let OverlayState::McpServerForm {
        id,
        command,
        args,
        secret_env_names,
        working_dir,
        url,
        enabled,
        ..
    } = &app.overlay
    else {
        return;
    };
    let url = url.trim();
    let server = McpServerDefinition {
        id: id.clone(),
        command: command.clone(),
        args: split_list(args),
        secret_env_names: split_list(secret_env_names),
        working_dir: (!working_dir.is_empty()).then(|| working_dir.clone()),
        enabled: *enabled,
        transport: if url.is_empty() {
            McpTransport::Stdio
        } else {
            McpTransport::StreamableHttp
        },
        url: (!url.is_empty()).then(|| url.to_owned()),
    };
    if let Err(error) = rsi_common::mcp::validate_mcp_server_definition(&server) {
        app.notify_error(error);
        return;
    }
    app.pending_lc_actions
        .push(LcAction::UpsertMcpServer { server });
    app.overlay = OverlayState::None;
}

pub(crate) fn open_mcp_server_secret_form(app: &mut App, id: String, rotate: bool) {
    app.overlay = OverlayState::McpServerSecretForm {
        id,
        rotate,
        secret: crate::types::McpSecretString::default(),
    };
}

pub(super) fn handle_mcp_server_secret_form_key(app: &mut App, key: KeyEvent) {
    match key.code {
        KeyCode::Enter => submit_mcp_server_secret_form(app),
        KeyCode::Esc => {
            if let OverlayState::McpServerSecretForm { secret, .. } = &mut app.overlay {
                *secret = crate::types::McpSecretString::default();
            }
            app.overlay = OverlayState::None;
        }
        KeyCode::Char(character) => {
            if let OverlayState::McpServerSecretForm { secret, .. } = &mut app.overlay {
                secret.push(character);
            }
        }
        KeyCode::Backspace => {
            if let OverlayState::McpServerSecretForm { secret, .. } = &mut app.overlay {
                secret.pop();
            }
        }
        _ => {}
    }
}

fn submit_mcp_server_secret_form(app: &mut App) {
    let (id, rotate, secret) = match &mut app.overlay {
        OverlayState::McpServerSecretForm { id, rotate, secret } => {
            (id.clone(), *rotate, secret.take())
        }
        _ => return,
    };
    if secret.expose().trim().is_empty() {
        app.notify_error("Credential cannot be empty");
        return;
    }
    app.pending_lc_actions.push(if rotate {
        LcAction::RotateMcpServerSecret { id, secret }
    } else {
        LcAction::SetMcpServerSecret { id, secret }
    });
    app.overlay = OverlayState::None;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn type_secret(app: &mut App, value: &str) {
        for character in value.chars() {
            handle_mcp_server_secret_form_key(app, key(KeyCode::Char(character)));
        }
    }

    #[test]
    fn mcp_secret_submit_moves_secret_and_clears_overlay() {
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        open_mcp_server_secret_form(&mut app, "docs".to_string(), true);
        type_secret(&mut app, "mcp-secret-canary");
        handle_mcp_server_secret_form_key(&mut app, key(KeyCode::Enter));

        assert!(matches!(app.overlay, OverlayState::None));
        assert!(matches!(
            app.pending_lc_actions.last(),
            Some(LcAction::RotateMcpServerSecret { id, secret })
                if id == "docs" && secret.expose() == "mcp-secret-canary"
        ));
    }

    #[test]
    fn mcp_secret_debug_is_redacted() {
        let secret = crate::types::McpSecretString::new("mcp-secret-canary".to_string());
        let formatted = format!("{secret:?}");

        assert!(formatted.contains("<redacted>"));
        assert!(!formatted.contains("mcp-secret-canary"));
    }

    #[test]
    fn mcp_secret_cancel_scrubs_and_clears_overlay() {
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        open_mcp_server_secret_form(&mut app, "docs".to_string(), false);
        type_secret(&mut app, "mcp-secret-canary");
        handle_mcp_server_secret_form_key(&mut app, key(KeyCode::Esc));

        assert!(matches!(app.overlay, OverlayState::None));
        assert!(app.pending_lc_actions.is_empty());
    }

    #[test]
    fn a_typed_url_submits_a_streamable_http_definition_and_an_edit_shows_it_1383() {
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        open_mcp_server_form(&mut app, None);
        let type_text = |app: &mut App, text: &str| {
            for character in text.chars() {
                handle_mcp_server_form_key(app, key(KeyCode::Char(character)));
            }
        };
        type_text(&mut app, "pages");
        for _ in 0..5 {
            handle_mcp_server_form_key(&mut app, key(KeyCode::Tab));
        }
        type_text(&mut app, "https://mcp.example/mcp");
        handle_mcp_server_form_key(&mut app, key(KeyCode::Tab));
        handle_mcp_server_form_key(&mut app, key(KeyCode::Char(' ')));
        handle_mcp_server_form_key(&mut app, key(KeyCode::Enter));

        assert!(matches!(app.overlay, OverlayState::None));
        let Some(LcAction::UpsertMcpServer { server }) = app.pending_lc_actions.last().cloned()
        else {
            panic!("the form submits an upsert");
        };
        assert_eq!(server.id, "pages");
        assert_eq!(server.transport, McpTransport::StreamableHttp);
        assert_eq!(server.url.as_deref(), Some("https://mcp.example/mcp"));
        assert_eq!(server.command, "");
        assert!(server.enabled);

        let mut summary = crate::mcp_server_rows::fixtures::operator_server("pages");
        summary.definition = server;
        open_mcp_server_form(&mut app, Some(&summary));
        assert!(matches!(
            &app.overlay,
            OverlayState::McpServerForm { url, command, enabled: true, .. }
                if url == "https://mcp.example/mcp" && command.is_empty()
        ));
    }

    #[test]
    fn mcp_definition_form_shows_daemon_validation_error_without_input_echo() {
        let mut app = crate::app::app_test_helpers::with_session_list(0);
        open_mcp_server_form(&mut app, None);
        handle_mcp_server_form_key(&mut app, key(KeyCode::Char('I')));
        handle_mcp_server_form_key(&mut app, key(KeyCode::Tab));
        handle_mcp_server_form_key(&mut app, key(KeyCode::Enter));

        let latest_error = app.notifications.iter().next_back();
        assert!(matches!(
            latest_error,
            Some(notification)
                if notification.kind == crate::types::NotificationKind::OperationFailed
                    && notification.message
                        == "mcp server id must be canonical lowercase ascii"
        ));
        assert!(
            latest_error
                .map(|notification| !notification.message.contains('I'))
                .unwrap_or(false)
        );
    }
}
