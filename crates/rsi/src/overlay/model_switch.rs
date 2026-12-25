//! Session-detail model/effort picker (Issue #681).
//!
//! Opens on the focused session, asks the daemon what a switch may use
//! (`GetSessionModelSwitchOptions`), offers the provider's models narrowed by
//! the operator launch-model allowlist and the chosen model's effort levels,
//! and queues the pick for the session's next turn (`QueueSessionModelUpdate`).
//! The daemon never interrupts a running turn: a switch applies at the next
//! turn boundary.

use crate::app::App;
use crate::types::OverlayState;
use crossterm::event::{KeyCode, KeyEvent};
use rsi_common::rpc::{PendingSessionModelUpdate, SessionModelSwitchOptions};
use rsi_common::types::SessionProvider;
use uuid::Uuid;

use super::list;

pub use rsi_tui_base::overlay::model_switch::*;

/// Builds the picker from the `App`'s model catalog; `ModelSwitchState` lives
/// in `rsi-tui-base`, so the `App`-bound constructor is this trait (#4228).
pub(crate) trait ModelSwitchStateFromApp: Sized {
    /// Build the picker for `options`, seeding the highlight from the
    /// session's current model and effort. `None` when the provider offers no
    /// model the operator may switch to.
    fn new(app: &App, options: SessionModelSwitchOptions) -> Option<Self>;
}

impl ModelSwitchStateFromApp for ModelSwitchState {
    fn new(app: &App, options: SessionModelSwitchOptions) -> Option<Self> {
        let provider = options.provider;
        ModelSwitchState::from_choices(options, provider_models(app, provider), |model| {
            effort_choices(app, provider, model)
        })
    }
}

/// The provider's selectable models: the discovered list when the picker's
/// provider is the launch provider, else the static catalog.
fn provider_models(app: &App, provider: SessionProvider) -> Vec<(String, String)> {
    if provider == app.selected_provider
        && app.custom_provider_index.is_none()
        && !app.available_models.is_empty()
    {
        app.available_models.clone()
    } else {
        crate::app::models_for_provider(provider)
    }
}

/// Effort rows for `model`: the model default first, then every level both
/// the model's ladder and the provider's switchable levels allow.
fn effort_choices(app: &App, provider: SessionProvider, model: &str) -> Vec<Option<String>> {
    let allowed = rsi_common::model_utils::session_switch_effort_levels(provider).unwrap_or(&[]);
    std::iter::once(None)
        .chain(
            app.model_effort_ladder(provider, model)
                .into_iter()
                .filter(|level| allowed.contains(level))
                .map(|level| Some(level.to_string())),
        )
        .collect()
}

/// `"opus-5 · xhigh"`, or `"opus-5 · default effort"` without an effort.
pub(crate) fn tuple_label(model: &str, effort: Option<&str>) -> String {
    format!(
        "{} \u{00B7} {}",
        crate::ui::session::abbreviate_model_name(model),
        effort.unwrap_or("default effort")
    )
}

/// Open the picker for the focused session. A session that cannot switch
/// (unsupported provider, no invocation yet, not running or terminal) gets the
/// daemon's reason as an error toast instead of an overlay.
pub async fn open_model_switch_picker(app: &mut App) {
    let Some(session_id) = app.selected_session_id() else {
        app.notify("No session selected");
        return;
    };
    let options = match app
        .client
        .get_session_model_switch_options(session_id)
        .await
    {
        Ok(options) => options,
        Err(error) => {
            app.notify_error(format!("Model switch unavailable: {error}"));
            return;
        }
    };
    record_pending(app, session_id, options.pending.clone());
    if !options.switchable {
        let reason = options
            .unavailable_reason
            .clone()
            .unwrap_or_else(|| "model switch unavailable for this session".to_string());
        app.notify_error(reason);
        return;
    }
    let Some(state) = ModelSwitchState::new(app, options) else {
        app.notify_error("No models are available to switch to for this session");
        return;
    };
    app.overlay = OverlayState::ModelSwitch(Box::new(state));
    app.mark_dirty();
}

/// Keep the status line's queued-switch marker in step with the daemon.
fn record_pending(app: &mut App, session_id: Uuid, pending: Option<PendingSessionModelUpdate>) {
    match pending {
        Some(pending) => {
            app.pending_model_switches.insert(session_id, pending);
        }
        None => {
            app.pending_model_switches.remove(&session_id);
        }
    }
}

/// Re-derive the effort rows after the model highlight moved, keeping the
/// highlighted effort when the new model also offers it.
fn refresh_efforts(app: &mut App) {
    let OverlayState::ModelSwitch(state) = &app.overlay else {
        return;
    };
    let provider = state.options.provider;
    let model = state.models[state.model_index].0.clone();
    let kept = state.efforts.get(state.effort_index).cloned().flatten();
    let efforts = effort_choices(app, provider, &model);
    let effort_index = kept
        .as_ref()
        .and_then(|level| {
            efforts
                .iter()
                .position(|choice| choice.as_deref() == Some(level.as_str()))
        })
        .unwrap_or(0);
    if let OverlayState::ModelSwitch(state) = &mut app.overlay {
        state.efforts = efforts;
        state.effort_index = effort_index;
    }
}

/// Keys: `j`/`k`/`g`/`G` pick the model, `h`/`l` step the effort, `Enter`
/// queues the switch, `Esc`/`q` cancels.
pub(super) async fn handle_model_switch_key(app: &mut App, key: KeyEvent) {
    let moved_model = if let OverlayState::ModelSwitch(state) = &mut app.overlay {
        let count = state.models.len();
        let before = state.model_index;
        list::handle_list_nav_key(&mut state.model_index, count, &key)
            .then_some(before != state.model_index)
    } else {
        return;
    };
    if let Some(changed) = moved_model {
        if changed {
            refresh_efforts(app);
        }
        app.mark_dirty();
        return;
    }
    match key.code {
        KeyCode::Char('h') | KeyCode::Left => step_effort(app, false),
        KeyCode::Char('l') | KeyCode::Right => step_effort(app, true),
        KeyCode::Enter => submit_model_switch(app).await,
        KeyCode::Esc | KeyCode::Char('q') => {
            app.overlay = OverlayState::None;
            app.mark_dirty();
        }
        _ => {}
    }
}

fn step_effort(app: &mut App, forward: bool) {
    if let OverlayState::ModelSwitch(state) = &mut app.overlay {
        let last = state.efforts.len().saturating_sub(1);
        state.effort_index = if forward {
            (state.effort_index + 1).min(last)
        } else {
            state.effort_index.saturating_sub(1)
        };
        app.mark_dirty();
    }
}

async fn submit_model_switch(app: &mut App) {
    let OverlayState::ModelSwitch(state) = &app.overlay else {
        return;
    };
    let session_id = state.session_id;
    let Some(fence) = state.options.model_invocation_id else {
        app.notify_error("Model switch unavailable: no model invocation to fence it");
        return;
    };
    let (model, effort) = state.chosen();
    let (model, effort) = (model.to_string(), effort.map(str::to_string));
    let unchanged = state.is_current() && state.options.pending.is_none();
    app.overlay = OverlayState::None;
    app.mark_dirty();
    if unchanged {
        app.notify(format!(
            "Already running {}",
            tuple_label(&model, effort.as_deref())
        ));
        return;
    }
    match app
        .client
        .queue_session_model_update(session_id, fence, &model, effort.as_deref(), Uuid::new_v4())
        .await
    {
        Ok(receipt) => {
            let label = tuple_label(&model, effort.as_deref());
            if receipt["state"] == "applied" {
                app.pending_model_switches.remove(&session_id);
                app.notify(format!("Already running {label}"));
            } else {
                app.pending_model_switches.insert(
                    session_id,
                    PendingSessionModelUpdate {
                        model: model.clone(),
                        effort: effort.clone(),
                    },
                );
                app.notify_success(format!("Switching to {label} from the next turn"));
            }
        }
        Err(error) => show_model_switch_refusal(app, session_id, &error).await,
    }
}

/// The refusals of `QueueSessionModelUpdate` that say the picker worked from
/// options the daemon no longer holds.
const REFETCH_CODES: [&str; 3] = [
    "stale_invocation",
    "model_effort_conflict",
    "effort_required",
];

/// Which of [`REFETCH_CODES`] `error` carries, as `data.code` or as the
/// `code: detail` start of its message.
fn refetch_code(error: &crate::client::ClientError) -> Option<&'static str> {
    let named = error.data_code().or_else(|| match error {
        crate::client::ClientError::Rpc { message, .. } => message.split(':').next(),
        _ => None,
    })?;
    REFETCH_CODES.into_iter().find(|code| *code == named.trim())
}

/// A switch the daemon refused. For one of [`REFETCH_CODES`] the options are
/// read again once and the picker reopens on them under a line that names the
/// code; any other error keeps its plain line and reads nothing.
async fn show_model_switch_refusal(
    app: &mut App,
    session_id: Uuid,
    error: &crate::client::ClientError,
) {
    let Some(code) = refetch_code(error) else {
        app.notify_error(format!("Model switch failed: {error}"));
        return;
    };
    let detail = error
        .data_detail()
        .map_or_else(|| error.to_string(), str::to_owned);
    let refused = format!("Model switch refused ({code}): {detail}");
    let options = match app
        .client
        .get_session_model_switch_options(session_id)
        .await
    {
        Ok(options) => options,
        Err(reread) => {
            app.notify_error(format!(
                "{refused}. The options could not be read again: {reread}"
            ));
            return;
        }
    };
    record_pending(app, session_id, options.pending.clone());
    if !options.switchable {
        let reason = options
            .unavailable_reason
            .clone()
            .unwrap_or_else(|| "model switch unavailable for this session".to_string());
        app.notify_error(format!("{refused}. {reason}"));
        return;
    }
    let Some(state) = ModelSwitchState::new(app, options) else {
        app.notify_error(format!(
            "{refused}. No models are available to switch to for this session"
        ));
        return;
    };
    app.overlay = OverlayState::ModelSwitch(Box::new(state));
    app.notify_error(format!(
        "{refused}. The options were read again: pick again"
    ));
    app.mark_dirty();
}

#[cfg(test)]
#[path = "model_switch_tests.rs"]
mod tests;
