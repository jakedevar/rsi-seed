//! A private input surface. Keystrokes never go through a command, textarea or action queue.
use crate::{
    app::App,
    client::{ClientError, DaemonClient},
    overlay::provider_credential_form::scrub_secret,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    Frame,
    widgets::{Block, Clear, Paragraph, Wrap},
};
use rsi_common::harness_keys::{KeyStatus, POLICY, valid_key};
use std::borrow::Cow;
use std::io::{IsTerminal, Read};

const INVALID: &str = "Enter one nonempty key without spaces or line breaks.";

// A test's stand-in for the OS clipboard.
#[cfg(test)]
thread_local!(pub(crate) static TEST_CLIPBOARD: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) });

fn clipboard_text() -> Option<String> {
    #[cfg(test)]
    if let Some(text) = TEST_CLIPBOARD.get() {
        return Some(text.into());
    }
    crate::clipboard::read_text()
}

fn failure(e: ClientError) -> Cow<'static, str> {
    if let ClientError::Rpc {
        data: Some(data),
        message,
        ..
    } = e
    {
        match data["code"].as_str() {
            // The daemon names what is running or the command that fixes it.
            // None of these carries anything of a key.
            Some(
                "harness_fence_required"
                | "harness_key_home_unsafe"
                | "harness_key_home_in_repository"
                | "harness_key_core_dumps_unprotected"
                | "harness_unfenced_record_unusable",
            ) => return message.into(),
            Some("harness_route_unknown") => return "Unknown route. Run seed key list.".into(),
            Some("harness_key_invalid") => return INVALID.into(),
            _ => (),
        }
    }
    "Could not confirm the key status. Check the daemon and reopen the key list.".into()
}

pub async fn command(args: &[String]) -> Result<(), Cow<'static, str>> {
    const USAGE: &str =
        "usage: seed key list | seed key set ROUTE < private-file | seed key clear ROUTE";
    let mut client = DaemonClient::for_operator_command();
    let mut input = String::new();
    let edit = match args {
        [action] if action == "list" => None,
        [action, route] if action == "clear" => Some((route, None)),
        [action, route] if action == "set" => {
            if std::io::stdin().is_terminal() {
                return Err(
                    "Pipe the key on standard input or press F8 in Seed for hidden entry.".into(),
                );
            }
            std::io::stdin()
                .take(POLICY.max_key_bytes as u64 + 3)
                .read_to_string(&mut input)
                .map_err(|_| INVALID)?;
            let key = input
                .strip_suffix("\r\n")
                .or_else(|| input.strip_suffix('\n'))
                .unwrap_or(&input);
            if !valid_key(key) {
                return Err(INVALID.into());
            }
            Some((route, Some(key)))
        }
        _ => return Err(USAGE.into()),
    };
    client.connect().await.map_err(failure)?;
    let result = match edit {
        None => client.harness_keys().await,
        Some((route, key)) => client.update_harness_key(route, key).await,
    };
    scrub_secret(&mut input);
    for row in result.map_err(failure)? {
        println!("{} ({})  {}", row.route, row.slot, status(&row));
    }
    Ok(())
}

fn status(row: &KeyStatus) -> String {
    row.set_at
        .map_or_else(|| "Unset".into(), |at| format!("Set {}", at.to_rfc3339()))
}

enum Mode {
    Browse,
    Set(String),
    Clear,
}

pub(crate) struct Form {
    rows: Vec<KeyStatus>,
    selected: usize,
    mode: Mode,
    notice: Cow<'static, str>,
}

impl Form {
    /// A paste replaces what the field holds, so however often and whenever the
    /// terminal reports one, the key is there once. A final line break is
    /// dropped, as `seed key set` drops it.
    pub(crate) fn paste(&mut self, text: &str) {
        let Mode::Set(input) = &mut self.mode else {
            return;
        };
        scrub_secret(input);
        let text = text
            .strip_suffix("\r\n")
            .or_else(|| text.strip_suffix(['\n', '\r']))
            .unwrap_or(text);
        self.push(text);
    }

    fn push(&mut self, text: &str) {
        if let Mode::Set(input) = &mut self.mode {
            if !valid_key(text) || input.len() + text.len() > POLICY.max_key_bytes {
                scrub_secret(input);
                self.notice = INVALID.into();
                self.mode = Mode::Browse;
                return;
            }
            input.push_str(text);
        }
    }

    pub(crate) fn render(&self, frame: &mut Frame) {
        let area = crate::ui::overlay::fixed_centered_rect(frame.area(), 68, 12);
        let row = &self.rows[self.selected];
        let hint = match &self.mode {
            Mode::Browse => "↑ ↓ Choose route    Enter Set or replace    Delete Clear    Esc Close",
            Mode::Set(s) if s.is_empty() => {
                "Type or paste a key (hidden).    Enter Save    Esc Cancel"
            }
            Mode::Set(_) => "Key entered (hidden).    Enter Save    Esc Cancel",
            Mode::Clear => "Clear this key?    Enter Confirm    Esc Cancel",
        };
        let text = format!(
            " {} / {}    {}  (slot {})\n {}\n\n {}\n\n {}",
            self.selected + 1,
            self.rows.len(),
            row.route,
            row.slot,
            status(row),
            hint,
            self.notice
        );
        frame.render_widget(Clear, area);
        frame.render_widget(
            Paragraph::new(text)
                .block(Block::bordered().title(" Harness keys "))
                .wrap(Wrap { trim: false }),
            area,
        );
    }
}

/// The paste chord in the hidden field.
pub(crate) fn paste_clipboard(app: &mut App) {
    if let Some(form) = &mut app.harness_keys
        && let Some(mut text) = clipboard_text()
    {
        form.paste(&text);
        scrub_secret(&mut text);
    }
}

pub(crate) async fn handle(app: &mut App, key: KeyEvent) {
    let Some(form) = app.harness_keys.as_mut() else {
        match app.client.harness_keys().await {
            Ok(rows) if !rows.is_empty() => {
                app.harness_keys = Some(Form {
                    rows,
                    selected: 0,
                    mode: Mode::Browse,
                    notice: Cow::Borrowed(""),
                })
            }
            Ok(_) => app.notify("No Harness routes configured."),
            Err(error) => app.notify(failure(error)),
        }
        return;
    };
    form.notice = Cow::Borrowed("");
    match (&mut form.mode, key.code) {
        (Mode::Browse, KeyCode::Esc) => app.harness_keys = None,
        (Mode::Browse, KeyCode::Down) => form.selected = (form.selected + 1) % form.rows.len(),
        (Mode::Browse, KeyCode::Up) => {
            form.selected = (form.selected + form.rows.len() - 1) % form.rows.len()
        }
        (Mode::Browse, KeyCode::Enter) => {
            form.mode = Mode::Set(String::with_capacity(POLICY.max_key_bytes))
        }
        (Mode::Browse, KeyCode::Delete) => form.mode = Mode::Clear,
        (Mode::Set(s), KeyCode::Backspace) => {
            s.pop();
        }
        (Mode::Set(_), KeyCode::Char(c))
            if !key.modifiers.intersects(
                KeyModifiers::ALT
                    | KeyModifiers::CONTROL
                    | KeyModifiers::SUPER
                    | KeyModifiers::META
                    | KeyModifiers::HYPER,
            ) =>
        {
            form.push(&c.to_string())
        }
        (Mode::Set(s), KeyCode::Enter) if s.is_empty() => form.notice = INVALID.into(),
        (Mode::Set(_) | Mode::Clear, KeyCode::Enter) => {
            let route = &form.rows[form.selected].route;
            let key = match &form.mode {
                Mode::Set(s) => Some(s.as_str()),
                _ => None,
            };
            let result = app.client.update_harness_key(route, key).await;
            if let Mode::Set(s) = &mut form.mode {
                scrub_secret(s);
            }
            form.mode = Mode::Browse;
            match result {
                Ok(rows) if !rows.is_empty() => {
                    form.selected = rows
                        .iter()
                        .position(|r| r.route == *route)
                        .unwrap_or_default();
                    form.rows = rows;
                    form.notice = "Saved.".into();
                }
                Ok(_) => app.harness_keys = None,
                Err(error) => form.notice = failure(error),
            }
        }
        (_, KeyCode::Esc) => {
            if let Mode::Set(s) = &mut form.mode {
                scrub_secret(s);
            }
            form.mode = Mode::Browse;
        }
        _ => (),
    }
}
