//! #1380 STEP 8, family case C4: models (hub #9529).
//!
//! Methods: `DiscoverModels`, `GetModelSegments`, `GetSessionModelSwitchOptions`,
//! `QueueSessionModelUpdate`, `UpdateModelControlPolicy`, `CancelModelInvocation`
//! (and `GetModelControlStatus`, which the seed's daemon already serves and
//! the case reads). The case does what an operator does and then reads the
//! daemon:
//!
//! - lists the models the daemon discovers and opens the terminal's model list
//!   (`:model`, then Settings > Model Roles > Default model) to see them;
//! - switches a finished session's model from the picker (`<Space>mm`: the
//!   daemon's `GetSessionModelSwitchOptions`, then `QueueSessionModelUpdate`),
//!   sees the queued switch in the picker, lets the daemon apply it with a
//!   second turn, and reads `GetModelSegments` and the options again;
//! - cancels a live model invocation from Settings > Usage ("LIVE MODEL
//!   WORK", `Enter` on the row: `CancelModelInvocation`);
//! - picks the Dream model role in Settings > Model Roles and reads the
//!   daemon's config (`UpdateDaemonConfig`, served today);
//! - applies the emergency stop (`:stopall`: `UpdateModelControlPolicy` with
//!   `mode: stop_all, interrupt_active: true`), reads the mode back and what
//!   Settings > Usage shows ("Allowed work"), then sets the mode back to
//!   `normal` in Settings > Model Control (Enter stages the next choice, `w`
//!   applies) and reads both again.
//!
//! BLOCKED by design, not failed: a step needs what the stand-in provider may
//! not give (a model invocation on the session to fence a switch, a live
//! invocation to cancel). The case then says why. The reference is the old
//! daemon at 54767c1d6148 (TERMINAL-LANE.md, "STEP 8 part 2"). Gated like every
//! other case (`RSI_E2E=1`); compiled and never run by the terminal lane.
use super::family_support::{
    Case, Fault, Place, Seen, WINDOW, Walk, daemon_holds, launch, run_family_case, select_row,
    wait_completed,
};
use super::first_daemon::visible;
use super::*;
use rsi::settings_registry::SettingsGroup;
use rsi_common::model_control::{
    ModelControlMode, ModelControlStatusReport, ModelInvocationStatus,
};
use rsi_common::rpc::SessionModelSwitchOptions;
use rsi_common::types::ModelSegment;
use std::future::Future;
use std::pin::Pin;
use std::result::Result;

/// The methods of this family.
const FAMILY: &[&str] = &[
    "DiscoverModels",
    "GetModelSegments",
    "GetSessionModelSwitchOptions",
    "QueueSessionModelUpdate",
    "UpdateModelControlPolicy",
    "CancelModelInvocation",
    "GetModelControlStatus",
];
const SESSION_QUERY: &str = "model case row";
/// A turn the stand-in holds until the release file exists.
const HELD_QUERY: &str = "model cancel hold FAKE_CLAUDE_HOLD";
/// The first words of the held session's row in Settings > Usage (its title is
/// its prompt).
const HELD_ROW: &str = "model cancel hold";
/// The picker the model switch opens.
const SWITCH_TITLE: &str = "Switch Model / Effort";
/// Time for a key's effect to reach the screen before it is read.
const SETTLE: Duration = Duration::from_millis(900);

#[derive(Default)]
struct State {
    session: Option<uuid::Uuid>,
    /// The first model `DiscoverModels` listed: id and display name.
    first_model: Option<(String, String)>,
    /// The model the session ran, as the daemon's switch options say.
    current_model: Option<String>,
    /// Whether a switch is possible for the session, and why not.
    switchable: bool,
    unavailable: String,
    /// The model the picker queued.
    target: Option<String>,
}

fn session_of(state: &State) -> Result<uuid::Uuid, Fault> {
    state
        .session
        .ok_or_else(|| Fault::failed("no session was launched"))
}

// ---------------------------------------------------------------------------
// Settings, reached by the registry's group order
// ---------------------------------------------------------------------------

/// Open Settings on `group`'s tab that shows `marker` (a row label or heading
/// that only that tab holds). The rail is taken to the top first (`h`, then
/// `k`), then down to the group, then the tabs are stepped with `]` from the
/// first one: tabs the daemon's `served_methods` list hides are not in the
/// strip, so the tab is found by what it shows, not by its position.
async fn open_settings_tab(case: &Case, group: SettingsGroup, marker: &str) -> Result<(), Fault> {
    let group_index = SettingsGroup::ALL
        .iter()
        .position(|candidate| *candidate == group)
        .ok_or_else(|| Fault::failed("the settings group is missing from the registry"))?;
    case.to_main().await?;
    case.keys(" ,").await?;
    visible(&case.term, "≡ Settings  ›").await?;
    case.key(Key::Char('h')).await?;
    for _ in 0..SettingsGroup::ALL.len() {
        case.key(Key::Char('k')).await?;
    }
    for _ in 0..group_index {
        case.key(Key::Char('j')).await?;
    }
    for _ in 0..16 {
        case.key(Key::Char('[')).await?;
    }
    for _ in 0..16 {
        if case.screen().await.contains(marker) {
            case.key(Key::Char('h')).await?;
            case.key(Key::Char('l')).await?;
            return Ok(());
        }
        case.key(Key::Char(']')).await?;
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    let screen = case.screen().await;
    Err(Fault::failed(format!(
        "no tab of {group:?} showed {marker:?}; screen:\n{screen}"
    )))
}

/// Leave Settings for the main view.
async fn leave_settings(case: &Case) -> Result<(), Fault> {
    case.key(Key::Char('q')).await?;
    case.to_main().await?;
    Ok(())
}

/// Move Settings' selection down to the row whose line holds `text`.
async fn select_row_holding(case: &Case, text: &str) -> Result<(), Fault> {
    for _ in 0..80 {
        let screen = case.screen().await;
        let selected = screen
            .lines()
            .find(|line| line.contains('\u{258C}') && line.contains(text));
        if selected.is_some() {
            return Ok(());
        }
        case.key(Key::Char('j')).await?;
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
    let screen = case.screen().await;
    Err(Fault::failed(format!(
        "the selection never reached the row holding {text:?}; screen:\n{screen}"
    )))
}

// ---------------------------------------------------------------------------
// Waiting on what the daemon holds
// ---------------------------------------------------------------------------

async fn status_holds(
    client: &mut DaemonClient,
    what: &str,
    holds: impl Fn(&ModelControlStatusReport) -> bool,
) -> Result<ModelControlStatusReport, Fault> {
    let deadline = tokio::time::Instant::now() + WINDOW;
    loop {
        let status = client.get_model_control_status(Some(12)).await?;
        if holds(&status) {
            return Ok(status);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(Fault::failed(format!(
                "GetModelControlStatus never showed {what}; mode {:?}, {} active, {} recent",
                status.mode,
                status.active_invocations.len(),
                status.recent_invocations.len()
            )));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

async fn options_hold(
    client: &mut DaemonClient,
    id: uuid::Uuid,
    what: &str,
    holds: impl Fn(&SessionModelSwitchOptions) -> bool,
) -> Result<SessionModelSwitchOptions, Fault> {
    let deadline = tokio::time::Instant::now() + WINDOW;
    loop {
        let options = client.get_session_model_switch_options(id).await?;
        if holds(&options) {
            return Ok(options);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(Fault::failed(format!(
                "GetSessionModelSwitchOptions never showed {what}; model {:?}, pending {:?}",
                options.model, options.pending
            )));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

async fn segments_hold(
    client: &mut DaemonClient,
    id: uuid::Uuid,
    what: &str,
    holds: impl Fn(&[ModelSegment]) -> bool,
) -> Result<Vec<ModelSegment>, Fault> {
    let deadline = tokio::time::Instant::now() + WINDOW;
    loop {
        let segments = client.get_model_segments(id).await?;
        if holds(&segments) {
            return Ok(segments);
        }
        if tokio::time::Instant::now() >= deadline {
            let models: Vec<&str> = segments.iter().map(|s| s.model_id.as_str()).collect();
            return Err(Fault::failed(format!(
                "GetModelSegments never showed {what}; segments: {models:?}"
            )));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

// ---------------------------------------------------------------------------
// The steps
// ---------------------------------------------------------------------------

async fn setup(case: &mut Case, state: &mut State) -> Result<String, Fault> {
    let id = launch(&mut case.client, &case.daemon.work, SESSION_QUERY).await?;
    state.session = Some(id);
    wait_completed(&mut case.client, id).await?;
    case.wait_for(SESSION_QUERY).await?;
    case.shot("session-row").await?;
    Ok("a session is Completed on the daemon and in the terminal's list".to_string())
}

/// What the terminal asks (`discover_models_with_capabilities`, client.rs:4253)
/// is `DiscoverModels {provider, include_capabilities: true}`; the old daemon
/// answers `{models: [[id, name], ...], effort_capabilities, source, ...}`
/// (rpc/models.rs:813). The provider is the one the stand-in session runs
/// under.
async fn discover_models(case: &mut Case, state: &mut State) -> Result<String, Fault> {
    let found = case
        .client
        .discover_models_with_capabilities(SessionProvider::Claude)
        .await?;
    let Some((id, name)) = found.models.first().cloned() else {
        return Err(Fault::failed(
            "DiscoverModels answered an empty model list for the Claude provider",
        ));
    };
    let detail = format!(
        "DiscoverModels lists {} models for Claude (first {id}); source {:?}, degraded {}",
        found.models.len(),
        found.source,
        found.degraded
    );
    state.first_model = Some((id, name));
    Ok(detail)
}

/// `:model` opens the global model list; the terminal asks `DiscoverModels` in
/// the background when it opens (`needs_model_refresh`, event.rs:994) and
/// falls back to its built-in list silently when the daemon does not answer,
/// so the daemon's first model must be on the screen and the list must not be
/// empty.
async fn model_list_in_the_terminal(case: &mut Case, state: &State) -> Result<String, Fault> {
    let (id, name) = state
        .first_model
        .clone()
        .ok_or_else(|| Fault::failed("no model was discovered"))?;
    let shown = if name.is_empty() { id.clone() } else { name };
    case.to_main().await?;
    case.command("model").await?;
    let result = case.wait_for(&shown).await;
    let screen = case.shot("model-list").await?;
    case.escape().await?;
    result?;
    if screen.contains("No models in this catalog") {
        return Err(Fault::failed("the model list says it holds no models"));
    }
    Ok(format!(
        "the terminal's model list shows the daemon's first model {shown:?}"
    ))
}

/// What the terminal asks when it opens a session (`get_model_segments`,
/// client.rs:2604, navigation.rs:252); the old daemon answers the session's
/// rows of `model_segments` ordered by `from_sequence` (store metrics.rs:162).
/// A refusal is invisible in the terminal (logged as non-fatal), so the daemon
/// is asked directly.
async fn model_segments(case: &mut Case, state: &State) -> Result<String, Fault> {
    let id = session_of(state)?;
    let segments = case.client.get_model_segments(id).await?;
    let open = segments.iter().filter(|s| s.to_sequence.is_none()).count();
    if open > 1 {
        return Err(Fault::failed(format!(
            "GetModelSegments lists {open} open segments for one session; at most one is active"
        )));
    }
    Ok(format!(
        "GetModelSegments answers {} segment(s), {open} open",
        segments.len()
    ))
}

/// `GetSessionModelSwitchOptions {session_id}`: the old daemon says whether a
/// switch is possible for the session (a leaf session, a provider that can
/// switch, a running or terminal status, a model invocation to fence it;
/// store session_model_updates.rs:263).
async fn switch_options(case: &mut Case, state: &mut State) -> Result<String, Fault> {
    let id = session_of(state)?;
    let options = case.client.get_session_model_switch_options(id).await?;
    state.current_model = options.model.clone();
    state.switchable = options.switchable;
    state.unavailable = options.unavailable_reason.clone().unwrap_or_default();
    Ok(format!(
        "model {:?}, switchable {}, fence {:?}, reason {:?}, allowlist {} entries",
        options.model,
        options.switchable,
        options.model_invocation_id,
        options.unavailable_reason,
        options.model_allowlist.len()
    ))
}

/// The rows of the picker below its `Context` line: the models. The first one
/// is the line two below `Context` (the separator is the line between).
fn first_model_row(screen: &str) -> Option<&str> {
    screen
        .lines()
        .skip_while(|line| !line.contains("Context  "))
        .nth(2)
}

/// `<Space>mm` on the session row: the picker opens with `Current`, `Queued`,
/// `Context` and the model rows. A daemon that refuses the options shows the
/// one line as "Model switch unavailable: ...".
async fn open_switch_picker(case: &mut Case, state: &State) -> Result<String, Fault> {
    session_of(state)?;
    case.to_main().await?;
    select_row(&case.term, SESSION_QUERY).await?;
    case.keys(" mm").await?;
    let seen = case
        .await_seen(
            SWITCH_TITLE,
            &["GetSessionModelSwitchOptions"],
            &["Model switch unavailable", "No models are available"],
        )
        .await?;
    case.shot("switch-picker").await?;
    seen.into_result("the picker opened for the session")
}

/// In the open picker: `g`, then `j` when the first row is the current model,
/// then Enter. The terminal sends `QueueSessionModelUpdate {session_id,
/// expected_model_invocation_id, new_model, new_effort, idempotency_key}` and
/// says "Switching to <label> from the next turn" on `state: queued`
/// (overlay/model_switch.rs:210-231); the old daemon queues (state `queued`,
/// supersedes an older queued row) or answers `applied` for the same tuple
/// (store session_model_updates.rs:116).
async fn queue_switch(case: &mut Case, state: &mut State) -> Result<String, Fault> {
    let id = session_of(state)?;
    case.key(Key::Char('g')).await?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let screen = case.screen().await;
    if first_model_row(&screen).is_some_and(|row| row.contains('\u{25CF}')) {
        case.key(Key::Char('j')).await?;
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    case.shot("switch-picker-target").await?;
    case.key(Key::Enter).await?;
    let seen = case
        .await_seen(
            "from the next turn",
            &["QueueSessionModelUpdate"],
            &["Model switch failed", "Already running"],
        )
        .await?;
    case.shot("switch-queued").await?;
    if !matches!(seen, Seen::Success) {
        case.escape().await?;
        return seen.into_result("");
    }
    let options = options_hold(&mut case.client, id, "the queued switch", |options| {
        options.pending.is_some()
    })
    .await?;
    let pending = options
        .pending
        .ok_or_else(|| Fault::failed("the switch options lost the queued switch"))?;
    if Some(&pending.model) == state.current_model.as_ref() {
        return Err(Fault::failed(format!(
            "the daemon queued the model the session already runs: {}",
            pending.model
        )));
    }
    let detail = format!(
        "the daemon holds a queued switch to {} (effort {:?})",
        pending.model, pending.effort
    );
    state.target = Some(pending.model);
    Ok(detail)
}

/// The picker, opened again, shows the queued switch on its `Queued` line.
async fn picker_shows_queued(case: &mut Case, state: &State) -> Result<String, Fault> {
    session_of(state)?;
    case.to_main().await?;
    select_row(&case.term, SESSION_QUERY).await?;
    case.keys(" mm").await?;
    case.wait_for(SWITCH_TITLE).await?;
    let screen = case.shot("switch-picker-queued").await?;
    case.escape().await?;
    let queued = screen
        .lines()
        .find(|line| line.contains("Queued   "))
        .ok_or_else(|| Fault::failed("the picker has no Queued line"))?;
    if queued.contains("none") {
        return Err(Fault::failed(format!(
            "the picker shows no queued switch: {}",
            queued.trim()
        )));
    }
    Ok(format!("the picker's Queued line: {}", queued.trim()))
}

/// A second turn through the harness client makes the daemon apply the queued
/// tuple at the turn boundary: the options then show the new model and no
/// pending switch, and `GetModelSegments` has an open segment of the new
/// model.
async fn switch_applies(case: &mut Case, state: &State) -> Result<String, Fault> {
    let id = session_of(state)?;
    let target = state
        .target
        .clone()
        .ok_or_else(|| Fault::failed("no switch was queued"))?;
    let key = uuid::Uuid::new_v4();
    case.client.continue_session(id, "second turn", key).await?;
    let options = options_hold(&mut case.client, id, "the switch applied", |options| {
        options.pending.is_none() && options.model.as_deref() == Some(target.as_str())
    })
    .await?;
    wait_completed(&mut case.client, id).await?;
    let segments = segments_hold(
        &mut case.client,
        id,
        "an open segment of the new model",
        |s| {
            s.iter()
                .any(|segment| segment.to_sequence.is_none() && segment.model_id == target)
        },
    )
    .await?;
    case.to_main().await?;
    case.shot("switch-applied").await?;
    Ok(format!(
        "the session runs {target} (model {:?}); {} segments, the last open one is {target}",
        options.model,
        segments.len()
    ))
}

/// A turn held by the stand-in has a live model invocation. The case finds it
/// through `GetModelControlStatus` (served today); when the daemon records none
/// for the stand-in's turn there is nothing to cancel and the step is
/// BLOCKED. In Settings > Usage the row of that session sits under "LIVE
/// MODEL WORK"; Enter sends `CancelModelInvocation {invocation_id}` and the
/// terminal says "Invocation <8 hex> cancelled via <mechanism>" or
/// "Invocation <8 hex> unchanged: <message>" (action_handler/daemon_config.rs
/// :1186); the old daemon cancels through the owning session's interrupt
/// (rpc/models.rs:451).
async fn cancel_invocation(case: &mut Case) -> Result<String, Fault> {
    let held = launch(&mut case.client, &case.daemon.work, HELD_QUERY).await?;
    daemon_holds(
        &mut case.client,
        held,
        Place::Live,
        "the held session is Running",
        |found| found.is_some_and(|row| row.status == SessionStatus::Running),
    )
    .await?;
    let status = case.client.get_model_control_status(Some(12)).await?;
    let live = status.active_invocations.iter().find(|view| {
        view.record.owner.session_id == Some(held)
            && view.record.status == ModelInvocationStatus::Running
    });
    let Some(live) = live else {
        let _ = fs::write(case.release_file(), "");
        return Err(Fault::failed(
            "BLOCKED: GetModelControlStatus lists no running model invocation owned by the held stand-in session, so there is nothing to cancel (the stand-in's turn recorded none)",
        ));
    };
    let invocation = live.record.id;
    let short = invocation.to_string()[..8].to_string();
    open_settings_tab(case, SettingsGroup::SafetyAndSpend, "LIFETIME USAGE").await?;
    select_row_holding(case, HELD_ROW).await?;
    case.shot("usage-live-row").await?;
    case.key(Key::Enter).await?;
    let seen = case
        .await_seen(
            &format!("Invocation {short}"),
            &["CancelModelInvocation"],
            &["Failed to cancel model invocation"],
        )
        .await?;
    case.shot("invocation-cancel").await?;
    let _ = fs::write(case.release_file(), "");
    leave_settings(case).await?;
    seen.into_result("")?;
    let after = status_holds(
        &mut case.client,
        "the invocation no longer running",
        |status| {
            !status.active_invocations.iter().any(|view| {
                view.record.id == invocation && view.record.status == ModelInvocationStatus::Running
            })
        },
    )
    .await?;
    Ok(format!(
        "the terminal reported the cancel of {short}; the daemon lists {} active invocation(s) after it",
        after.active_invocations.len()
    ))
}

/// Settings > Model Roles > Default model: Enter opens the model list of the
/// launch provider (the daemon's discovery refreshes it, event.rs:994).
async fn roles_default_model(case: &mut Case, state: &State) -> Result<String, Fault> {
    let (id, name) = state
        .first_model
        .clone()
        .ok_or_else(|| Fault::failed("no model was discovered"))?;
    let shown = if name.is_empty() { id } else { name };
    open_settings_tab(case, SettingsGroup::Models, "Default model").await?;
    select_row_holding(case, "Default model").await?;
    case.key(Key::Enter).await?;
    let result = case.wait_for(&shown).await;
    case.shot("roles-default-dropdown").await?;
    case.escape().await?;
    leave_settings(case).await?;
    result?;
    Ok(format!(
        "the Default model dropdown shows the daemon's first model {shown:?}"
    ))
}

/// Settings > Model Roles > Dream model: pick the next model of its list. The
/// terminal writes `dream_model`, `dream_model_provider` and
/// `dream_model_base_url` to the daemon's config (`SyncMemoryModelConfig`,
/// through `UpdateDaemonConfig`); the daemon's config is read before and after.
async fn roles_dream_model(case: &mut Case) -> Result<String, Fault> {
    let before = case.client.get_daemon_config().await?["dream_model"].clone();
    open_settings_tab(case, SettingsGroup::Models, "Dream model").await?;
    select_row_holding(case, "Dream model").await?;
    case.key(Key::Enter).await?;
    tokio::time::sleep(SETTLE).await;
    case.key(Key::Char('j')).await?;
    case.shot("roles-dream-dropdown").await?;
    case.key(Key::Enter).await?;
    let deadline = tokio::time::Instant::now() + WINDOW;
    let after = loop {
        let config = case.client.get_daemon_config().await?;
        if config["dream_model"] != before {
            break config["dream_model"].clone();
        }
        if tokio::time::Instant::now() >= deadline {
            let screen = case.screen().await;
            leave_settings(case).await?;
            return Err(Fault::failed(format!(
                "the daemon still holds dream_model {before} after the pick; screen:\n{screen}"
            )));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    leave_settings(case).await?;
    Ok(format!(
        "the daemon's dream_model went from {before} to {after}"
    ))
}

/// What Settings > Usage says of the admission mode ("Allowed work").
async fn usage_says(case: &mut Case, text: &str, shot: &str) -> Result<(), Fault> {
    open_settings_tab(case, SettingsGroup::SafetyAndSpend, "LIFETIME USAGE").await?;
    let result = case.wait_for(text).await;
    case.shot(shot).await?;
    leave_settings(case).await?;
    result?;
    Ok(())
}

/// `:stopall` sends `UpdateModelControlPolicy {mode: stop_all,
/// interrupt_active: true}`; the terminal says "Emergency stop applied: <n>
/// cancelled, <n> interrupted" (daemon_config.rs:1159). The old daemon sets the
/// mode, requests the cancel of every cancelable invocation and answers
/// `ModelControlPolicyUpdateReport` with `cancelled_invocations` always empty
/// and `requested_invocations` / `interrupted_sessions` filled
/// (rpc/models.rs:303-424), so the count of "cancelled" is 0 by design.
async fn emergency_stop_on(case: &mut Case) -> Result<String, Fault> {
    case.to_main().await?;
    case.command("stopall").await?;
    let seen = case
        .await_seen(
            "Emergency stop applied",
            &["UpdateModelControlPolicy"],
            &["Failed to apply emergency stop"],
        )
        .await?;
    case.shot("emergency-stop").await?;
    seen.into_result("")?;
    let status = status_holds(&mut case.client, "the mode stop_all", |status| {
        status.mode == ModelControlMode::StopAll
    })
    .await?;
    Ok(format!(
        "the terminal said the stop was applied; the daemon's mode is {:?} (circuit {:?})",
        status.mode, status.circuit_state
    ))
}

async fn stop_shown(case: &mut Case) -> Result<String, Fault> {
    usage_says(case, "All model work stopped", "usage-stopped").await?;
    Ok("Settings > Usage says \"All model work stopped\"".to_string())
}

/// Settings > Model Control > "Model control mode": Enter stages the next
/// choice (from `stop-all` the list wraps to `normal`), `w` applies it: the
/// terminal sends `UpdateModelControlPolicy {mode: normal, interrupt_active:
/// false}` and says "Model control mode: normal" (daemon_config.rs:1127).
async fn emergency_stop_off(case: &mut Case) -> Result<String, Fault> {
    open_settings_tab(case, SettingsGroup::Models, "Model control mode").await?;
    select_row_holding(case, "Model control mode").await?;
    case.key(Key::Enter).await?;
    tokio::time::sleep(SETTLE).await;
    case.shot("mode-staged").await?;
    case.key(Key::Char('w')).await?;
    let seen = case
        .await_seen(
            "Model control mode: normal",
            &["UpdateModelControlPolicy"],
            &["were not applied"],
        )
        .await?;
    case.shot("mode-applied").await?;
    leave_settings(case).await?;
    seen.into_result("")?;
    let status = status_holds(&mut case.client, "the mode normal", |status| {
        status.mode == ModelControlMode::Normal
    })
    .await?;
    Ok(format!(
        "the terminal said the mode is normal; the daemon's mode is {:?}",
        status.mode
    ))
}

async fn normal_shown(case: &mut Case) -> Result<String, Fault> {
    usage_says(case, "Normal \u{00B7} budgets apply", "usage-normal").await?;
    Ok("Settings > Usage says \"Normal · budgets apply\"".to_string())
}

/// A step that could not run with the stand-in as it is: the text of the
/// failure starts with `BLOCKED:`; it is recorded as blocked, not failed.
fn record(case: &mut Case, id: &str, result: Result<String, Fault>) {
    match result {
        Err(Fault::Failed(why)) if why.starts_with("BLOCKED:") => case.steps.blocked(id, why),
        other => case.steps.record(id, other),
    }
}

async fn walk(case: &mut Case) -> E2eResult<()> {
    let mut state = State::default();
    let result = setup(case, &mut state).await;
    case.steps.record("setup-session", result);
    if case
        .steps
        .skip_unless_passed("discover-models-by-daemon", "setup-session")
    {
        return Ok(());
    }

    let result = discover_models(case, &mut state).await;
    case.steps.record("discover-models-by-daemon", result);
    if !case
        .steps
        .skip_unless_passed("model-list-in-the-terminal", "discover-models-by-daemon")
    {
        let result = model_list_in_the_terminal(case, &state).await;
        case.steps.record("model-list-in-the-terminal", result);
    }
    if !case
        .steps
        .skip_unless_passed("roles-default-model", "discover-models-by-daemon")
    {
        let result = roles_default_model(case, &state).await;
        case.steps.record("roles-default-model", result);
    }

    let result = model_segments(case, &state).await;
    case.steps.record("model-segments-by-daemon", result);

    let result = switch_options(case, &mut state).await;
    case.steps.record("switch-options-by-daemon", result);
    let options_known = !case
        .steps
        .skip_unless_passed("model-switch-picker-opens", "switch-options-by-daemon");
    if options_known && !state.switchable {
        let why = format!(
            "BLOCKED: the daemon says the stand-in's session cannot switch: {}",
            state.unavailable
        );
        for id in [
            "model-switch-picker-opens",
            "model-switch-queued",
            "picker-shows-queued",
            "model-switch-applies",
        ] {
            case.steps.blocked(id, why.clone());
        }
    } else if options_known {
        let result = open_switch_picker(case, &state).await;
        case.steps.record("model-switch-picker-opens", result);
        if !case
            .steps
            .skip_unless_passed("model-switch-queued", "model-switch-picker-opens")
        {
            let result = queue_switch(case, &mut state).await;
            case.steps.record("model-switch-queued", result);
        }
        if let Err(error) = case.escape().await {
            case.steps.failed("leave-switch-picker", error.to_string());
        }
        if !case
            .steps
            .skip_unless_passed("picker-shows-queued", "model-switch-queued")
        {
            let result = picker_shows_queued(case, &state).await;
            case.steps.record("picker-shows-queued", result);
        }
        if !case
            .steps
            .skip_unless_passed("model-switch-applies", "model-switch-queued")
        {
            let result = switch_applies(case, &state).await;
            case.steps.record("model-switch-applies", result);
        }
    }

    let result = cancel_invocation(case).await;
    record(case, "cancel-model-invocation", result);
    let _ = fs::write(case.release_file(), "");

    let result = roles_dream_model(case).await;
    case.steps.record("roles-dream-model", result);

    let result = emergency_stop_on(case).await;
    case.steps.record("emergency-stop-on", result);
    if !case
        .steps
        .skip_unless_passed("emergency-stop-shown", "emergency-stop-on")
    {
        let result = stop_shown(case).await;
        case.steps.record("emergency-stop-shown", result);
    }
    if !case
        .steps
        .skip_unless_passed("emergency-stop-off", "emergency-stop-on")
    {
        let result = emergency_stop_off(case).await;
        case.steps.record("emergency-stop-off", result);
    }
    if !case
        .steps
        .skip_unless_passed("emergency-stop-off-shown", "emergency-stop-off")
    {
        let result = normal_shown(case).await;
        case.steps.record("emergency-stop-off-shown", result);
    }
    Ok(())
}

fn walk_boxed(case: &mut Case) -> Pin<Box<dyn Future<Output = E2eResult<()>> + '_>> {
    Box::pin(walk(case))
}

#[tokio::test]
async fn test_e2e_family_models() -> E2eResult<()> {
    if std::env::var("RSI_E2E").unwrap_or_default() != "1" {
        return Ok(());
    }
    let walk: Walk = walk_boxed;
    run_family_case("models", FAMILY, walk).await
}
