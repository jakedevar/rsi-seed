//! "Budgets" settings category add/edit form overlay.
//!
//! Mirrors the shape of `hook_form.rs` (plain String fields edited via
//! push/pop, Tab/BackTab cycling, Enter to submit, Esc to cancel) generalized
//! to TWO cyclable index fields (`scope_kind`, `model_tier`) instead of one.
//! Submit dispatches `LcAction::SubmitBudgetPolicy` on Enter
//! for the daemon RPC round-trip (`UpdateModelControlPolicy` with
//! `replace_policies: true`); see
//! `action_handler::daemon_config::submit_model_budget_policy`.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::app::App;
use crate::modalkit_types::LcAction;
use crate::model_control_budgets::{MODEL_TIERS, SCOPE_KINDS, model_tier_index, scope_kind_index};
use crate::types::OverlayState;
use rsi_common::model_control::{
    BudgetScopeKind, ModelBudgetPolicy, ModelInvocationPurpose, ModelTier,
};

const FIELD_COUNT: usize = 9;
const FIELD_SCOPE_KIND: usize = 0;
const FIELD_SCOPE_ID: usize = 1;
pub(crate) const FIELD_PURPOSE: usize = 2;
const FIELD_MODEL_TIER: usize = 3;
const FIELD_MAX_TOTAL_TOKENS: usize = 4;
const FIELD_MAX_CONCURRENCY: usize = 5;
const FIELD_MAX_CALLS_PER_WINDOW: usize = 6;
const FIELD_RATE_WINDOW_SECONDS: usize = 7;
const FIELD_ALERT_THRESHOLD_RATIO: usize = 8;

/// Open the Budget Policy form overlay. Pass `None` to add a new policy, or
/// `Some((idx, policy))` to edit the policy at `idx` in the current
/// `app.cached_model_control_status.policies` snapshot.
pub fn open_budget_policy_form(app: &mut App, editing: Option<(usize, &ModelBudgetPolicy)>) {
    let (
        scope_kind_idx,
        scope_id,
        purpose,
        model_tier_idx,
        max_total_tokens,
        max_concurrency,
        max_calls_per_window,
        rate_window_seconds,
        alert_threshold_ratio,
        editing_idx,
        original,
    ) = match editing {
        Some((idx, policy)) => (
            scope_kind_index(policy.scope_kind),
            policy.scope_id.clone().unwrap_or_default(),
            policy
                .purpose
                .map(|p| p.as_str().to_string())
                .unwrap_or_default(),
            model_tier_index(policy.model_tier),
            policy
                .max_total_tokens
                .map(|v| v.to_string())
                .unwrap_or_default(),
            policy
                .max_concurrency
                .map(|v| v.to_string())
                .unwrap_or_default(),
            policy
                .max_calls_per_window
                .map(|v| v.to_string())
                .unwrap_or_default(),
            policy
                .rate_window_seconds
                .map(|v| v.to_string())
                .unwrap_or_default(),
            policy
                .alert_threshold_ratio
                .map(|v| v.to_string())
                .unwrap_or_default(),
            Some(idx),
            Some(policy.clone()),
        ),
        None => (
            0,
            String::new(),
            String::new(),
            0,
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
            None,
            None,
        ),
    };

    app.overlay = OverlayState::BudgetPolicyForm {
        focused_field: FIELD_SCOPE_KIND,
        scope_kind_idx,
        scope_id,
        purpose,
        model_tier_idx,
        max_total_tokens,
        max_concurrency,
        max_calls_per_window,
        rate_window_seconds,
        alert_threshold_ratio,
        editing: editing_idx,
        original,
    };
}

pub(super) fn paste_target<'a>(
    overlay: &'a mut OverlayState,
    pasted: &str,
) -> Option<&'a mut String> {
    // FieldEdit::paste deletes the selection first. Whitespace alone must
    // never turn a selected numeric limit into an unset limit on save.
    let numeric = matches!(
        overlay,
        OverlayState::BudgetPolicyForm {
            focused_field: FIELD_MAX_TOTAL_TOKENS..=FIELD_ALERT_THRESHOLD_RATIO,
            ..
        }
    );
    if pasted.is_empty() || (numeric && pasted.trim().is_empty()) {
        return None;
    }
    focused_text(overlay)
}

fn focused_text(overlay: &mut OverlayState) -> Option<&mut String> {
    let OverlayState::BudgetPolicyForm {
        focused_field,
        scope_id,
        purpose,
        max_total_tokens,
        max_concurrency,
        max_calls_per_window,
        rate_window_seconds,
        alert_threshold_ratio,
        ..
    } = overlay
    else {
        return None;
    };
    match *focused_field {
        FIELD_SCOPE_ID => Some(scope_id),
        FIELD_PURPOSE => Some(purpose),
        FIELD_MAX_TOTAL_TOKENS => Some(max_total_tokens),
        FIELD_MAX_CONCURRENCY => Some(max_concurrency),
        FIELD_MAX_CALLS_PER_WINDOW => Some(max_calls_per_window),
        FIELD_RATE_WINDOW_SECONDS => Some(rate_window_seconds),
        FIELD_ALERT_THRESHOLD_RATIO => Some(alert_threshold_ratio),
        _ => None,
    }
}

/// Handle key events inside the `BudgetPolicyForm` overlay.
pub(super) async fn handle_budget_policy_form_key(app: &mut App, key: KeyEvent) {
    let focused_field = match &app.overlay {
        OverlayState::BudgetPolicyForm { focused_field, .. } => *focused_field,
        _ => return,
    };

    // Standard editing: a real cursor and selection in the focused text field.
    let accept: fn(char) -> bool = match focused_field {
        FIELD_SCOPE_ID | FIELD_PURPOSE => |_| true,
        FIELD_ALERT_THRESHOLD_RATIO => |c| c.is_ascii_digit() || c == '.',
        _ => |c| c.is_ascii_digit(),
    };
    if app.edit_field_filtered(key, focused_text, accept) != crate::field_edit::FieldKey::Ignored {
        return;
    }

    match key.code {
        KeyCode::BackTab => cycle_field(app, false),
        KeyCode::Tab if key.modifiers.contains(KeyModifiers::SHIFT) => cycle_field(app, false),
        KeyCode::Tab => cycle_field(app, true),
        KeyCode::Up | KeyCode::Down if focused_field == FIELD_SCOPE_KIND => {
            cycle_scope_kind(app, matches!(key.code, KeyCode::Down));
        }
        KeyCode::Up | KeyCode::Down if focused_field == FIELD_MODEL_TIER => {
            cycle_model_tier(app, matches!(key.code, KeyCode::Down));
        }
        KeyCode::Enter => submit_budget_policy_form(app).await,
        KeyCode::Esc => {
            app.overlay = OverlayState::None;
        }
        KeyCode::Char(_)
            if focused_field == FIELD_SCOPE_ID && super::is_chord_of_a_character(key) => {}
        KeyCode::Char(c) => append_to_field(app, focused_field, c),
        KeyCode::Backspace => pop_from_field(app, focused_field),
        _ => {}
    }
}

fn cycle_field(app: &mut App, forward: bool) {
    if let OverlayState::BudgetPolicyForm { focused_field, .. } = &mut app.overlay {
        if forward {
            *focused_field = (*focused_field + 1) % FIELD_COUNT;
        } else {
            *focused_field = (*focused_field + FIELD_COUNT - 1) % FIELD_COUNT;
        }
        app.field_edit = Default::default();
    }
}

fn cycle_scope_kind(app: &mut App, forward: bool) {
    if let OverlayState::BudgetPolicyForm { scope_kind_idx, .. } = &mut app.overlay {
        let len = SCOPE_KINDS.len();
        *scope_kind_idx = if forward {
            (*scope_kind_idx + 1) % len
        } else {
            (*scope_kind_idx + len - 1) % len
        };
    }
}

fn cycle_model_tier(app: &mut App, forward: bool) {
    if let OverlayState::BudgetPolicyForm { model_tier_idx, .. } = &mut app.overlay {
        let len = MODEL_TIERS.len();
        *model_tier_idx = if forward {
            (*model_tier_idx + 1) % len
        } else {
            (*model_tier_idx + len - 1) % len
        };
    }
}

fn append_to_field(app: &mut App, field: usize, c: char) {
    if let OverlayState::BudgetPolicyForm {
        scope_id,
        purpose,
        max_total_tokens,
        max_concurrency,
        max_calls_per_window,
        rate_window_seconds,
        alert_threshold_ratio,
        ..
    } = &mut app.overlay
    {
        match field {
            FIELD_SCOPE_ID => scope_id.push(c),
            FIELD_PURPOSE => purpose.push(c),
            FIELD_MAX_TOTAL_TOKENS => {
                if c.is_ascii_digit() {
                    max_total_tokens.push(c);
                }
            }
            FIELD_MAX_CONCURRENCY => {
                if c.is_ascii_digit() {
                    max_concurrency.push(c);
                }
            }
            FIELD_MAX_CALLS_PER_WINDOW => {
                if c.is_ascii_digit() {
                    max_calls_per_window.push(c);
                }
            }
            FIELD_RATE_WINDOW_SECONDS => {
                if c.is_ascii_digit() {
                    rate_window_seconds.push(c);
                }
            }
            FIELD_ALERT_THRESHOLD_RATIO => {
                if c.is_ascii_digit() || c == '.' {
                    alert_threshold_ratio.push(c);
                }
            }
            _ => {} // FIELD_SCOPE_KIND / FIELD_MODEL_TIER are cycle fields, no text edit
        }
    }
}

fn pop_from_field(app: &mut App, field: usize) {
    if let OverlayState::BudgetPolicyForm {
        scope_id,
        purpose,
        max_total_tokens,
        max_concurrency,
        max_calls_per_window,
        rate_window_seconds,
        alert_threshold_ratio,
        ..
    } = &mut app.overlay
    {
        match field {
            FIELD_SCOPE_ID => {
                scope_id.pop();
            }
            FIELD_PURPOSE => {
                purpose.pop();
            }
            FIELD_MAX_TOTAL_TOKENS => {
                max_total_tokens.pop();
            }
            FIELD_MAX_CONCURRENCY => {
                max_concurrency.pop();
            }
            FIELD_MAX_CALLS_PER_WINDOW => {
                max_calls_per_window.pop();
            }
            FIELD_RATE_WINDOW_SECONDS => {
                rate_window_seconds.pop();
            }
            FIELD_ALERT_THRESHOLD_RATIO => {
                alert_threshold_ratio.pop();
            }
            _ => {}
        }
    }
}

/// Parse the optional `purpose` free-text field against the real
/// `ModelInvocationPurpose` enum via its serde string representation (there
/// is no hand-rolled `FromStr` on that type — see
/// `rsi_common::model_control::ModelInvocationPurpose`; deserializing a JSON
/// string is the only parse path that can't drift from the real enum).
fn parse_purpose(trimmed: &str) -> Result<Option<ModelInvocationPurpose>, ()> {
    if trimmed.is_empty() {
        return Ok(None);
    }
    serde_json::from_value::<ModelInvocationPurpose>(serde_json::Value::String(trimmed.to_string()))
        .map(Some)
        .map_err(|_| ())
}

fn parse_optional_u64(raw: &str, field_name: &str) -> Result<Option<u64>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    trimmed
        .parse::<u64>()
        .map(Some)
        .map_err(|_| format!("{field_name} must be a non-negative integer"))
}

fn parse_optional_u32(raw: &str, field_name: &str) -> Result<Option<u32>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    trimmed
        .parse::<u32>()
        .map(Some)
        .map_err(|_| format!("{field_name} must be a non-negative integer"))
}

/// All-`None` base policy for the "new policy" case. `ModelBudgetPolicy` has
/// no `Default` impl (every field is a plain `Option<T>` with no
/// `#[serde(default)]` shortcut — confirmed against
/// `rsi_common::model_control`), so this literal is the one place that must
/// be kept in sync with the struct's field list.
fn all_none_policy() -> ModelBudgetPolicy {
    ModelBudgetPolicy {
        scope_kind: BudgetScopeKind::Global,
        scope_id: None,
        purpose: None,
        model_tier: None,
        effort: None,
        ceiling_model_tier: None,
        ceiling_effort: None,
        max_calls: None,
        max_total_tokens: None,
        max_input_tokens: None,
        max_output_tokens: None,
        max_cache_creation_tokens: None,
        max_cache_read_tokens: None,
        max_reasoning_tokens: None,
        max_embedding_inputs: None,
        max_wall_time_ms: None,
        max_concurrency: None,
        max_retries: None,
        max_calls_per_window: None,
        rate_window_seconds: None,
        alert_threshold_ratio: None,
    }
}

/// Build the final policy, validate, and dispatch `LcAction::SubmitBudgetPolicy`.
/// Does NOT close the overlay on validation failure — the user fixes the
/// field and retries (mirrors `provider_form.rs`'s early-return pattern).
async fn submit_budget_policy_form(app: &mut App) {
    let (
        scope_kind_idx,
        scope_id,
        purpose,
        model_tier_idx,
        max_total_tokens,
        max_concurrency,
        max_calls_per_window,
        rate_window_seconds,
        alert_threshold_ratio,
        original,
    ) = match &app.overlay {
        OverlayState::BudgetPolicyForm {
            focused_field: _,
            scope_kind_idx,
            scope_id,
            purpose,
            model_tier_idx,
            max_total_tokens,
            max_concurrency,
            max_calls_per_window,
            rate_window_seconds,
            alert_threshold_ratio,
            editing: _,
            original,
        } => (
            *scope_kind_idx,
            scope_id.clone(),
            purpose.clone(),
            *model_tier_idx,
            max_total_tokens.clone(),
            max_concurrency.clone(),
            max_calls_per_window.clone(),
            rate_window_seconds.clone(),
            alert_threshold_ratio.clone(),
            original.clone(),
        ),
        _ => return,
    };

    let scope_kind = SCOPE_KINDS
        .get(scope_kind_idx)
        .map_or(BudgetScopeKind::Global, |(k, _)| *k);
    let model_tier: Option<ModelTier> = MODEL_TIERS.get(model_tier_idx).and_then(|(t, _)| *t);

    let scope_id_trimmed = scope_id.trim().to_string();
    if scope_kind != BudgetScopeKind::Global && scope_id_trimmed.is_empty() {
        app.notify_error(format!(
            "Budget policy requires scope_id for {scope_kind:?}"
        ));
        return;
    }

    let purpose_trimmed = purpose.trim();
    let Ok(purpose_parsed) = parse_purpose(purpose_trimmed) else {
        app.notify_error(format!("Invalid purpose: {purpose_trimmed}"));
        return;
    };

    let max_total_tokens_parsed = match parse_optional_u64(&max_total_tokens, "max_total_tokens") {
        Ok(v) => v,
        Err(msg) => {
            app.notify_error(msg);
            return;
        }
    };
    let max_concurrency_parsed = match parse_optional_u32(&max_concurrency, "max_concurrency") {
        Ok(v) => v,
        Err(msg) => {
            app.notify_error(msg);
            return;
        }
    };
    let max_calls_per_window_parsed =
        match parse_optional_u64(&max_calls_per_window, "max_calls_per_window") {
            Ok(v) => v,
            Err(msg) => {
                app.notify_error(msg);
                return;
            }
        };
    let rate_window_seconds_parsed =
        match parse_optional_u64(&rate_window_seconds, "rate_window_seconds") {
            Ok(v) => v,
            Err(msg) => {
                app.notify_error(msg);
                return;
            }
        };

    let alert_threshold_ratio_parsed = {
        let trimmed = alert_threshold_ratio.trim();
        if trimmed.is_empty() {
            None
        } else {
            match trimmed.parse::<f64>() {
                Ok(v) if v > 0.0 && v <= 1.0 => Some(v),
                _ => {
                    app.notify_error("alert_threshold_ratio must be in (0, 1]");
                    return;
                }
            }
        }
    };

    // Start from the full original policy (preserves the 12 hidden fields
    // this form doesn't expose: effort, ceiling_model_tier, ceiling_effort,
    // max_calls, max_input_tokens, max_output_tokens,
    // max_cache_creation_tokens, max_cache_read_tokens, max_reasoning_tokens,
    // max_embedding_inputs, max_wall_time_ms, max_retries). New policy = the
    // all-None base.
    // The save names the policy the form was opened on, as the list showed
    // it then: the list may have been read again since, and its rows moved.
    let replaces = original.clone().map(Box::new);
    let mut policy = original.unwrap_or_else(all_none_policy);
    policy.scope_kind = scope_kind;
    policy.scope_id = if scope_kind == BudgetScopeKind::Global {
        Some("global".to_string())
    } else {
        Some(scope_id_trimmed)
    };
    policy.purpose = purpose_parsed;
    policy.model_tier = model_tier;
    policy.max_total_tokens = max_total_tokens_parsed;
    policy.max_concurrency = max_concurrency_parsed;
    policy.max_calls_per_window = max_calls_per_window_parsed;
    policy.rate_window_seconds = rate_window_seconds_parsed;
    policy.alert_threshold_ratio = alert_threshold_ratio_parsed;

    // Mirror rsid's `validate_model_budget_policy` "at least one limit" rule
    // (crates/rsid-store/src/store/model_control.rs) EXACTLY — checked against the
    // final merged policy so a hidden field already set on `original` (e.g.
    // max_retries from some other tool) satisfies the check even though this
    // form doesn't expose it. Note max_cache_creation_tokens/
    // max_cache_read_tokens/max_reasoning_tokens/max_calls_per_window/
    // rate_window_seconds are deliberately NOT part of this union — the
    // daemon does not count them toward "at least one limit".
    let has_limit = policy.max_calls.is_some()
        || policy.max_total_tokens.is_some()
        || policy.max_input_tokens.is_some()
        || policy.max_output_tokens.is_some()
        || policy.max_embedding_inputs.is_some()
        || policy.max_wall_time_ms.is_some()
        || policy.max_concurrency.is_some()
        || policy.max_retries.is_some();
    if !has_limit {
        app.notify_error(
            "Budget policy must set at least one limit (tokens, concurrency, calls, retries, or wall time)",
        );
        return;
    }

    app.overlay = OverlayState::None;
    // Overlay keys do not drain the Settings pane's deferred actions.
    let save = LcAction::SubmitBudgetPolicy { policy, replaces };
    Box::pin(crate::action_handler::dispatch_lc_action(app, save)).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::step_once;
    use crate::settings_registry::SettingsSection;
    use crate::stub_daemon::StubDaemon;
    use crate::types::{Pane, SettingsFocus};
    use KeyCode::{Char, Enter, Esc, Left, Right, Tab};

    fn plain(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(Char(c), KeyModifiers::CONTROL)
    }

    async fn add_budget(mode: &str, field: usize) -> (StubDaemon, Box<App>) {
        let stub = StubDaemon::start().await;
        let mut app = Box::new(crate::app::app_test_helpers::with_session_list(1));
        app.client = stub.client();
        app.client.connect().await.unwrap();
        app.poll.connected = true;
        app.poll.authoritative_config_ready = true;
        crate::settings::DaemonFeatureEntry::update_from_json(
            &mut app.daemon_features,
            &serde_json::json!({"editing_mode": mode}),
        );
        assert_eq!(app.standard_editing(), mode == "standard");
        assert!(matches!(app.focused_pane(), Some(Pane::SessionList { .. })));
        assert!(!app.any_overlay_active() && !app.vim_machine_pending);
        for code in [Char(' '), Char(','), Right, Right, Right, Enter] {
            step_once(&mut app, plain(code)).await;
        }
        assert_eq!(app.settings_state.section, SettingsSection::Budgets);
        assert_eq!(app.settings_state.focus, SettingsFocus::Items);
        assert!(!app.settings_state.query_active && !app.settings_state.model_dropdown.open);
        step_once(&mut app, plain(Char('a'))).await;
        assert!(matches!(
            app.overlay,
            OverlayState::BudgetPolicyForm {
                focused_field: FIELD_SCOPE_KIND,
                editing: None,
                ..
            }
        ));
        for _ in 0..field {
            step_once(&mut app, plain(Tab)).await;
        }
        assert!(
            matches!(app.overlay, OverlayState::BudgetPolicyForm { focused_field, .. } if focused_field == field)
        );
        (stub, app)
    }

    async fn cancel(app: &mut App, stub: &StubDaemon) {
        step_once(app, plain(Esc)).await;
        assert!(matches!(app.overlay, OverlayState::None));
        assert!(matches!(app.focused_pane(), Some(Pane::Settings)));
        assert_eq!(app.settings_state.section, SettingsSection::Budgets);
        assert!(app.pending_lc_actions.is_empty());
        assert_eq!(stub.call_count("UpdateModelControlPolicy"), 0);
    }

    async fn type_text(app: &mut App, text: &str) {
        for c in text.chars() {
            step_once(app, plain(Char(c))).await;
        }
    }

    fn assert_drawn(app: &mut App, label: &str, expected: &str, reversed: &[usize]) {
        use ratatui::{Terminal, backend::TestBackend, style::Modifier};

        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal
            .draw(|frame| crate::ui::render(frame, app))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let prefix = format!("{label}: ");
        for row in buffer.content.chunks_exact(100) {
            let Some(start) = row.windows(prefix.len()).position(|cells| {
                cells
                    .iter()
                    .zip(prefix.bytes())
                    .all(|(cell, byte)| cell.symbol().as_bytes() == [byte])
            }) else {
                continue;
            };
            assert!(
                row[start].modifier.contains(Modifier::BOLD),
                "{label} focused"
            );
            let at = start + prefix.len();
            let cells = &row[at..at + 24];
            let shown: String = cells.iter().map(|cell| cell.symbol()).collect();
            let marked: Vec<_> = cells
                .iter()
                .enumerate()
                .filter(|(_, cell)| cell.modifier.contains(Modifier::REVERSED))
                .map(|(i, _)| i)
                .collect();
            assert_eq!(
                (shown.trim_end(), marked.as_slice()),
                (expected, reversed),
                "{label} text and REVERSED offsets"
            );
            return;
        }
        panic!("missing visible {prefix}");
    }

    fn purpose(app: &App) -> &str {
        let OverlayState::BudgetPolicyForm {
            focused_field: FIELD_PURPOSE,
            purpose,
            ..
        } = &app.overlay
        else {
            panic!("expected Purpose focus");
        };
        purpose
    }

    #[tokio::test]
    async fn blank_purpose_caret_precedes_the_hint() {
        let (stub, mut app) = add_budget("standard", FIELD_PURPOSE).await;
        assert_eq!(purpose(&app), "");
        assert_drawn(&mut app, "Purpose", "█ (blank = all)", &[]);
        cancel(&mut app, &stub).await;
    }

    #[tokio::test]
    async fn purpose_inserts_at_the_drawn_caret() {
        let (stub, mut app) = add_budget("standard", FIELD_PURPOSE).await;
        type_text(&mut app, "ab").await;
        step_once(&mut app, plain(Left)).await;
        assert_eq!(app.field_edit.view(purpose(&app)), (1, None));
        assert_drawn(&mut app, "Purpose", "ab (blank = all)", &[1]);
        type_text(&mut app, "x").await;
        assert_eq!(purpose(&app), "axb");
        assert_drawn(&mut app, "Purpose", "axb (blank = all)", &[2]);
        cancel(&mut app, &stub).await;
    }

    #[tokio::test]
    async fn purpose_selects_and_replaces_only_the_drawn_value() {
        let (stub, mut app) = add_budget("standard", FIELD_PURPOSE).await;
        type_text(&mut app, "ab").await;
        step_once(&mut app, ctrl('a')).await;
        assert_eq!(app.field_edit.selected(purpose(&app)), Some("ab"));
        assert_drawn(&mut app, "Purpose", "ab (blank = all)", &[0, 1]);
        type_text(&mut app, "z").await;
        assert_eq!(purpose(&app), "z");
        assert!(!app.field_edit.has_selection());
        assert_drawn(&mut app, "Purpose", "z█ (blank = all)", &[]);
        cancel(&mut app, &stub).await;
    }

    async fn paste_three(app: &mut App, clipboard: bool) {
        if clipboard {
            app.clipboard_reader = |_| crate::clipboard::ClipboardContent::Text("3".into());
            step_once(app, ctrl('v')).await;
        } else {
            assert!(crate::overlay::try_paste_text_overlay(app, "3"));
        }
    }

    fn limits(app: &App) -> (usize, &str, &str) {
        let OverlayState::BudgetPolicyForm {
            focused_field,
            max_total_tokens,
            max_concurrency,
            ..
        } = &app.overlay
        else {
            panic!("expected Budget form");
        };
        (*focused_field, max_total_tokens, max_concurrency)
    }

    #[tokio::test]
    async fn ctrl_v_lone_lf_preserves_max_tokens_selection_and_caret() {
        check_empty_limit_paste("\n", true).await;
    }

    #[tokio::test]
    async fn bracketed_lone_lf_preserves_max_tokens_selection_and_caret() {
        check_empty_limit_paste("\n", false).await;
    }

    #[tokio::test]
    async fn raw_empty_paste_preserves_max_tokens_selection_and_caret() {
        for clipboard in [true, false] {
            check_empty_limit_paste("", clipboard).await;
        }
    }

    #[tokio::test]
    async fn clipboard_whitespace_preserves_numeric_selection() {
        for pasted in ["   ", "\r", "\t", "\r\n", "\n\n", " \t\r\n "] {
            check_empty_limit_paste(pasted, true).await;
        }
    }

    #[tokio::test]
    async fn bracketed_whitespace_preserves_numeric_selection() {
        for pasted in ["   ", "\r", "\t", "\r\n", "\n\n", " \t\r\n "] {
            check_empty_limit_paste(pasted, false).await;
        }
    }

    #[tokio::test]
    async fn each_numeric_field_keeps_selection_until_replacement_or_delete() {
        for clipboard in [true, false] {
            for field in FIELD_MAX_TOTAL_TOKENS..=FIELD_ALERT_THRESHOLD_RATIO {
                let (stub, mut app) = add_budget("standard", field).await;
                type_text(&mut app, "12").await;
                step_once(&mut app, ctrl('a')).await;
                if clipboard {
                    app.clipboard_reader = |_| crate::clipboard::ClipboardContent::Text(" ".into());
                    step_once(&mut app, ctrl('v')).await;
                    // Separate the two pastes as real keystrokes. A second
                    // immediate press alone is suppressed as key repeat.
                    let mut release = ctrl('v');
                    release.kind = crossterm::event::KeyEventKind::Release;
                    step_once(&mut app, release).await;
                } else {
                    assert!(crate::overlay::try_paste_text_overlay(&mut app, " "));
                }
                let value = focused_text(&mut app.overlay).unwrap().clone();
                assert_eq!(value, "12", "field={field}");
                assert_eq!(app.field_edit.view(&value), (2, Some((0, 2))));
                paste_three(&mut app, clipboard).await;
                assert_eq!(focused_text(&mut app.overlay).unwrap(), "3");
                step_once(&mut app, ctrl('a')).await;
                step_once(&mut app, plain(KeyCode::Backspace)).await;
                assert!(focused_text(&mut app.overlay).unwrap().is_empty());
                cancel(&mut app, &stub).await;
            }
            let (stub, mut app) = add_budget("standard", FIELD_SCOPE_ID).await;
            type_text(&mut app, "old").await;
            step_once(&mut app, ctrl('a')).await;
            if clipboard {
                app.clipboard_reader = |_| crate::clipboard::ClipboardContent::Text(" ".into());
                step_once(&mut app, ctrl('v')).await;
            } else {
                assert!(crate::overlay::try_paste_text_overlay(&mut app, " "));
            }
            assert_eq!(scope_text(&app), " ");
            cancel(&mut app, &stub).await;
        }
    }

    async fn check_empty_limit_paste(pasted: &str, clipboard: bool) {
        for selected in [false, true] {
            let (stub, mut app) = add_budget("standard", FIELD_MAX_TOTAL_TOKENS).await;
            type_text(&mut app, "12").await;
            step_once(&mut app, if selected { ctrl('a') } else { plain(Left) }).await;
            let (view, reversed): (_, &[usize]) = if selected {
                ((2, Some((0, 2))), &[0, 1])
            } else {
                ((1, None), &[1])
            };
            assert_eq!(app.field_edit.view(limits(&app).1), view);
            assert_drawn(&mut app, "MaxTokens", "12", reversed);

            if clipboard {
                app.clipboard_reader = match pasted {
                    "\n" => |_| crate::clipboard::ClipboardContent::Text("\n".into()),
                    "" => |_| crate::clipboard::ClipboardContent::Text(String::new()),
                    "   " => |_| crate::clipboard::ClipboardContent::Text("   ".into()),
                    "\r" => |_| crate::clipboard::ClipboardContent::Text("\r".into()),
                    "\t" => |_| crate::clipboard::ClipboardContent::Text("\t".into()),
                    "\r\n" => |_| crate::clipboard::ClipboardContent::Text("\r\n".into()),
                    "\n\n" => |_| crate::clipboard::ClipboardContent::Text("\n\n".into()),
                    " \t\r\n " => |_| crate::clipboard::ClipboardContent::Text(" \t\r\n ".into()),
                    _ => unreachable!(),
                };
                step_once(&mut app, ctrl('v')).await;
            } else {
                assert!(crate::overlay::try_paste_text_overlay(&mut app, pasted));
            }
            assert_drawn(&mut app, "MaxTokens", "12", reversed);
            assert_eq!(limits(&app), (FIELD_MAX_TOTAL_TOKENS, "12", ""));
            assert_eq!(app.field_edit.view(limits(&app).1), view);

            type_text(&mut app, "3").await;
            let expected = if selected { "3" } else { "132" };
            assert_eq!(limits(&app), (FIELD_MAX_TOTAL_TOKENS, expected, ""));
            if selected {
                assert_drawn(&mut app, "MaxTokens", "3█", &[]);
            } else {
                assert_drawn(&mut app, "MaxTokens", "132", &[2]);
            }
            cancel(&mut app, &stub).await;
        }
    }

    #[tokio::test]
    async fn both_paste_routes_replace_or_insert_in_max_tokens() {
        for clipboard in [true, false] {
            for replace in [true, false] {
                let (stub, mut app) = add_budget("standard", FIELD_MAX_TOTAL_TOKENS).await;
                type_text(&mut app, "12").await;
                step_once(&mut app, if replace { ctrl('a') } else { plain(Left) }).await;
                assert_eq!(
                    app.field_edit.view(limits(&app).1),
                    if replace {
                        (2, Some((0, 2)))
                    } else {
                        (1, None)
                    }
                );
                paste_three(&mut app, clipboard).await;
                let (value, cursor, drawn, marked): (_, _, _, &[usize]) = if replace {
                    ("3", 1, "3█", &[])
                } else {
                    ("132", 2, "132", &[2])
                };
                assert_eq!(
                    limits(&app),
                    (FIELD_MAX_TOTAL_TOKENS, value, ""),
                    "clipboard={clipboard}, replace={replace}"
                );
                assert_eq!(app.field_edit.view(value), (cursor, None));
                assert_drawn(&mut app, "MaxTokens", drawn, marked);
                cancel(&mut app, &stub).await;
            }
        }
    }

    #[tokio::test]
    async fn both_paste_routes_edit_purpose_before_the_hint() {
        for clipboard in [false, true] {
            for replace in [false, true] {
                let (stub, mut app) = add_budget("standard", FIELD_PURPOSE).await;
                type_text(&mut app, "ab").await;
                step_once(&mut app, if replace { ctrl('a') } else { plain(Left) }).await;
                paste_three(&mut app, clipboard).await;
                assert!(!app.field_edit.has_selection());
                if replace {
                    assert_eq!(purpose(&app), "3");
                    assert_drawn(&mut app, "Purpose", "3█ (blank = all)", &[]);
                } else {
                    assert_eq!(purpose(&app), "a3b");
                    assert_drawn(&mut app, "Purpose", "a3b (blank = all)", &[2]);
                }
                cancel(&mut app, &stub).await;
            }
        }
    }

    #[tokio::test]
    async fn tab_and_backtab_reset_selection_and_cursor_between_equal_limits() {
        let back = KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT);
        for forward in [false, true] {
            for select in [true, false] {
                let (stub, mut app) = add_budget("standard", FIELD_MAX_TOTAL_TOKENS).await;
                type_text(&mut app, "12").await;
                step_once(&mut app, plain(Tab)).await;
                type_text(&mut app, "12").await;
                if forward {
                    step_once(&mut app, back).await;
                }
                step_once(&mut app, if select { ctrl('a') } else { plain(Left) }).await;
                assert_eq!(
                    app.field_edit.view("12"),
                    if select { (2, Some((0, 2))) } else { (1, None) }
                );
                step_once(&mut app, if forward { plain(Tab) } else { back }).await;
                let (field, label) = if forward {
                    (FIELD_MAX_CONCURRENCY, "MaxConc")
                } else {
                    (FIELD_MAX_TOTAL_TOKENS, "MaxTokens")
                };
                assert_eq!(limits(&app), (field, "12", "12"));
                assert_eq!(app.field_edit.view("12"), (2, None), "{label}");
                assert!(!app.field_edit.has_selection());
                assert_drawn(&mut app, label, "12█", &[]);
                if forward {
                    paste_three(&mut app, false).await;
                    assert_eq!(limits(&app), (field, "12", "123"));
                } else {
                    type_text(&mut app, "3").await;
                    assert_eq!(limits(&app), (field, "123", "12"));
                }
                assert_drawn(&mut app, label, "123█", &[]);
                cancel(&mut app, &stub).await;
            }
        }
    }

    #[tokio::test]
    async fn budget_paste_keeps_invalid_limits_for_validation_and_vim_appends() {
        for mode in ["vim", "standard"] {
            let (stub, mut app) = add_budget(mode, FIELD_MAX_TOTAL_TOKENS).await;
            assert!(crate::overlay::try_paste_text_overlay(&mut app, "1.5"));
            assert_eq!(limits(&app).1, "1.5");
            assert!(parse_optional_u64(limits(&app).1, "max_total_tokens").is_err());
            assert_drawn(&mut app, "MaxTokens", "1.5█", &[]);
            cancel(&mut app, &stub).await;

            let (stub, mut app) = add_budget(mode, FIELD_SCOPE_ID).await;
            type_text(&mut app, "ab").await;
            step_once(&mut app, plain(Left)).await;
            assert!(crate::overlay::try_paste_text_overlay(&mut app, "x\ny"));
            if mode == "vim" {
                assert_eq!(scope_text(&app), "abx y");
                assert_drawn(&mut app, "ScopeId", "abx y█", &[]);
            } else {
                assert_eq!(scope_text(&app), "ax yb");
                assert_drawn(&mut app, "ScopeId", "ax yb", &[4]);
            }
            cancel(&mut app, &stub).await;
        }
    }

    fn scope_text(app: &App) -> &str {
        let OverlayState::BudgetPolicyForm {
            focused_field: FIELD_SCOPE_ID,
            scope_id,
            ..
        } = &app.overlay
        else {
            panic!("expected Scope ID focus");
        };
        assert!(!app.vim_machine_pending && !app.overlay_leader_pending);
        assert!(matches!(app.focused_pane(), Some(Pane::Settings)));
        scope_id
    }

    #[tokio::test]
    async fn budget_scope_id_ignores_chords_after_standard_edits_and_keeps_numeric_filters() {
        let alt = |c| KeyEvent::new(Char(c), KeyModifiers::ALT);
        for mode in ["vim", "standard"] {
            let (stub, mut app) = add_budget(mode, FIELD_SCOPE_KIND).await;
            step_once(&mut app, plain(Tab)).await;
            assert_eq!(scope_text(&app), "");
            step_once(&mut app, alt('z')).await;
            assert_eq!(scope_text(&app), "");
            step_once(&mut app, plain(Char('z'))).await;
            assert_eq!(scope_text(&app), "z");
            step_once(&mut app, ctrl('z')).await;
            assert_eq!(scope_text(&app), "z");
            step_once(&mut app, KeyEvent::new(Char('A'), KeyModifiers::SHIFT)).await;
            assert_eq!(scope_text(&app), "zA");
            if app.standard_editing() {
                step_once(&mut app, ctrl('a')).await;
                for key in [alt('z'), ctrl('z')] {
                    assert_eq!(app.field_edit.selected(scope_text(&app)), Some("zA"));
                    step_once(&mut app, key).await;
                    assert_eq!(app.field_edit.selected(scope_text(&app)), Some("zA"));
                }
                step_once(&mut app, plain(Char('b'))).await;
                assert_eq!(scope_text(&app), "b");
                assert!(!app.field_edit.has_selection());
            }
            for code in [Tab, Tab, Tab, Char('4'), Char('x'), Char('.'), Char('2')] {
                step_once(&mut app, plain(code)).await;
            }
            assert!(matches!(&app.overlay, OverlayState::BudgetPolicyForm {
                focused_field: FIELD_MAX_TOTAL_TOKENS, max_total_tokens, ..
            } if max_total_tokens == "42"));
            for code in [
                Tab,
                Tab,
                Tab,
                Tab,
                Char('0'),
                Char('.'),
                Char('x'),
                Char('5'),
            ] {
                step_once(&mut app, plain(code)).await;
            }
            assert!(matches!(&app.overlay, OverlayState::BudgetPolicyForm {
                focused_field: FIELD_ALERT_THRESHOLD_RATIO, alert_threshold_ratio, ..
            } if alert_threshold_ratio == "0.5"));
            cancel(&mut app, &stub).await;
        }
    }
}
