//! #9603: Protected `seedd` integration for the `P4` / `D3c` constrained turn-policy
//! subprocess (`SeedPolicySnapshotV1 -> SeedPolicyPlanV1`) and `P6` tail composition.
//!
//! Included from `crates/seedd/src/launch.rs` via `#[path = "policy.rs"] mod policy;`
//! to keep `crates/seedd/src/main.rs` untouched.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use rsi_common::claude_catalog::CLAUDE_MODEL_MENU;
use rsi_common::model_utils::{
    id_pinned_effort, known_effort_ladder, session_switch_effort_levels,
};
use rsi_common::provider_profile::{AWS_ONLY_MODELS, ProviderProfile};
use rsi_common::seed_memory::SeedMemoryRecallParams;
use rsi_common::seed_policy::{
    SeedPolicySnapshotV1, ValidatedSeedPolicyPlan, compose_policy_tail_prompt,
};
use rsi_common::types::SessionProvider;
use rsid_core::error::{DaemonError, Result};
use rsid_ops::seed_instructions::load_effective_instructions;
use rsid_ops::seed_policy_runner::{SeedPolicyRunError, prepare_turn_policy};
use rsid_providers::claude::LaunchConfig;
use rsid_providers::launch_defaults::provider_effective_model;
use rsid_store::config::RuntimeConfig;
use uuid::Uuid;

use crate::daemon::Daemon;
use crate::launch::refusal;

// #9603: Track whether the operator explicitly pinned model/effort at `LaunchSession`
// #9603: per `(daemon_home, session_id)` so turn-1 unpinned policy recommendations
// #9603: persisted to `sessions.model`/`effort` do not falsely lock out turn-2+ plans.
static OPERATOR_PINS: OnceLock<Mutex<HashMap<(PathBuf, Uuid), (bool, bool)>>> = OnceLock::new();

fn operator_pins() -> &'static Mutex<HashMap<(PathBuf, Uuid), (bool, bool)>> {
    OPERATOR_PINS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// #9603: Record the operator's launch-time `(model_pinned, effort_pinned)` flags for a session.
pub(super) fn record_operator_pins(
    home: &Path,
    session_id: Uuid,
    model_pinned: bool,
    effort_pinned: bool,
) {
    let mut map = operator_pins()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    map.insert(
        (home.to_path_buf(), session_id),
        (model_pinned, effort_pinned),
    );
}

/// #9603: Resolve `(model_pinned_by_operator, effort_pinned_by_operator)` for a resumed turn,
/// falling back to persisted `session.model`/`session.effort` presence only after a restart.
pub(super) fn resolve_operator_pins(
    home: &Path,
    session_id: Uuid,
    session_model: Option<&str>,
    session_effort: Option<&str>,
) -> (bool, bool) {
    let map = operator_pins()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(&pins) = map.get(&(home.to_path_buf(), session_id)) {
        return pins;
    }
    (
        session_model.map(str::trim).is_some_and(|s| !s.is_empty()),
        session_effort.map(str::trim).is_some_and(|s| !s.is_empty()),
    )
}

/// #9603: Turn inputs used to build the credential-free [`SeedPolicySnapshotV1`].
pub(super) struct TurnPolicyInput<'a> {
    pub session_id: Uuid,
    pub fallback_project_id: Option<Uuid>,
    pub use_immutable_provenance_for_snapshot: bool,
    pub turn_number: u32,
    pub is_resume: bool,
    pub provider: SessionProvider,
    pub requested_model: Option<String>,
    pub requested_effort: Option<String>,
    pub model_pinned_by_operator: bool,
    pub effort_pinned_by_operator: bool,
    pub query: &'a str,
}

/// #9603: Validated policy plan plus resolved immutable launch project ID and pin flags.
pub(super) struct EvaluatedTurnPolicy {
    pub plan: ValidatedSeedPolicyPlan,
    pub launch_project_id: Option<Uuid>,
    pub model_pinned_by_operator: bool,
    pub effort_pinned_by_operator: bool,
}

fn map_policy_error(error: SeedPolicyRunError) -> DaemonError {
    // #9621: Pass unprefixed detail so refusal() formats "{code}: {detail}" once.
    refusal(error.code(), error.detail())
}

/// #9603: Evaluate `<daemon.home>/grown/policy` for one turn before provider spawn.
///
/// Returns `Ok(None)` immediately (zero store reads, zero grown-instruction reads,
/// zero subprocess spawn) whenever `<daemon.home>/grown/policy` or `manifest.json`
/// is absent or `enabled == false`. Any integrity, timeout, stdio-cap, execution,
/// or plan-validation failure fails closed with a typed refusal before provider spawn.
pub(super) async fn evaluate_turn_policy(
    daemon: &Arc<Daemon>,
    input: TurnPolicyInput<'_>,
) -> Result<Option<EvaluatedTurnPolicy>> {
    let home = daemon.home.clone();
    let prepared = tokio::task::spawn_blocking(move || prepare_turn_policy(&home))
        .await
        .map_err(|error| DaemonError::Process(format!("policy prepare task: {error}")))?
        .map_err(map_policy_error)?;

    let Some(prepared) = prepared else {
        return Ok(None);
    };

    let session_id = input.session_id;
    let launch_project_id = if input.use_immutable_provenance_for_snapshot {
        let prov = daemon
            .read(move |store| store.get_session_launch_provenance(session_id))
            .await?;
        prov.map_or(input.fallback_project_id, |row| row.launch_project_id)
    } else {
        input.fallback_project_id
    };

    let home_for_digest = daemon.home.clone();
    let grown_instructions_digest = tokio::task::spawn_blocking(move || {
        load_effective_instructions(&home_for_digest, launch_project_id)
    })
    .await
    .map_err(|error| DaemonError::Process(format!("policy instruction digest task: {error}")))??
    .map(|effective| effective.digest);

    let snapshot = SeedPolicySnapshotV1::new(
        session_id,
        launch_project_id,
        input.turn_number,
        input.is_resume,
        input.provider,
        input.requested_model,
        input.requested_effort,
        input.model_pinned_by_operator,
        input.effort_pinned_by_operator,
        grown_instructions_digest,
        input.query,
    );

    let plan = tokio::task::spawn_blocking(move || prepared.execute(&snapshot))
        .await
        .map_err(|error| DaemonError::Process(format!("policy execute task: {error}")))?
        .map_err(map_policy_error)?;

    tracing::info!(
        %session_id,
        is_resume = input.is_resume,
        turn_number = input.turn_number,
        requests_recall = plan.requests_recall(),
        has_tail_guidance = plan.tail_guidance().is_some(),
        reason = ?plan.reason(),
        "turn policy evaluated"
    );

    Ok(Some(EvaluatedTurnPolicy {
        plan,
        launch_project_id,
        model_pinned_by_operator: input.model_pinned_by_operator,
        effort_pinned_by_operator: input.effort_pinned_by_operator,
    }))
}

fn is_valid_model_for_provider(
    runtime: &RuntimeConfig,
    provider: SessionProvider,
    model: &str,
) -> bool {
    let in_catalog = match provider {
        SessionProvider::Claude => {
            let menu = match runtime.provider_profile() {
                ProviderProfile::All => CLAUDE_MODEL_MENU,
                ProviderProfile::AwsOnly => AWS_ONLY_MODELS,
            };
            menu.iter().any(|&(id, _)| id == model)
        }
        SessionProvider::Codex => rsid_providers::codex::codex_fallback_models()
            .iter()
            .any(|(id, _)| id == model),
        SessionProvider::Antigravity => rsid_providers::agy::fallback_models()
            .iter()
            .any(|(id, _)| id == model),
        _ => false,
    };
    if !in_catalog {
        return false;
    }
    let effective = provider_effective_model(provider, Some(model));
    runtime
        .launch_model_refusal(provider, effective.as_deref())
        .is_none()
}

fn is_valid_effort_for_provider(
    provider: SessionProvider,
    model: Option<&str>,
    effort_lower: &str,
) -> bool {
    let provider_supports =
        session_switch_effort_levels(provider).is_some_and(|levels| levels.contains(&effort_lower));
    if !provider_supports {
        return false;
    }
    if let Some(pin) = model.and_then(|id| id_pinned_effort(provider, id))
        && pin != effort_lower
    {
        return false;
    }
    model
        .and_then(known_effort_ladder)
        .is_none_or(|levels| levels.contains(&effort_lower))
}

/// #9603: Apply unpinned `recommended_model` / `recommended_effort` only when valid
/// for the session's provider and runtime profile. Operator-pinned overrides were
/// already rejected fail-closed by `validate_policy_plan`.
pub(super) fn apply_plan_model_and_effort(
    daemon: &Daemon,
    provider: SessionProvider,
    config: &mut LaunchConfig,
    evaluated: &EvaluatedTurnPolicy,
) {
    let plan = &evaluated.plan;
    let mut model_changed = false;
    if !evaluated.model_pinned_by_operator
        && let Some(model) = plan.recommended_model()
    {
        if is_valid_model_for_provider(&daemon.runtime, provider, model) {
            model_changed = config.model.as_deref() != Some(model);
            config.model = Some(model.to_string());
        } else {
            tracing::warn!(
                ?provider,
                recommended_model = model,
                "ignoring turn-policy recommended_model not valid for provider"
            );
        }
    }

    if !evaluated.effort_pinned_by_operator {
        if let Some(raw_effort) = plan.recommended_effort() {
            let normalized = raw_effort.trim().to_ascii_lowercase();
            if is_valid_effort_for_provider(provider, config.model.as_deref(), &normalized) {
                config.effort = Some(normalized);
            } else {
                tracing::warn!(
                    ?provider,
                    recommended_effort = raw_effort,
                    "ignoring turn-policy recommended_effort not valid for provider/model"
                );
            }
        } else if model_changed
            && config.effort.as_deref().is_some_and(|existing| {
                !is_valid_effort_for_provider(
                    provider,
                    config.model.as_deref(),
                    &existing.trim().to_ascii_lowercase(),
                )
            })
        {
            // #9603: Clear stale prior-turn unpinned effort if incompatible with the newly
            // #9603: recommended model so `resolve_turn_choice` selects its safe default.
            config.effort = None;
        }
    }
}

/// #9603: Execute bounded `D2` recall (if requested) strictly through the store's
/// immutable `seed_session_launch_provenance` for `session_id` and append recall +
/// optional `tail_guidance` as a clearly delimited tail block after `original_query`.
///
/// The static system prompt and `<seed_home>/grown/instructions` (`P6` prefix) are
/// never modified, and callers keep `original_query` untouched for `sessions.query`,
/// `conversation_events`, and durable continuation retry fingerprints.
pub(super) async fn compose_provider_query(
    daemon: &Arc<Daemon>,
    session_id: Uuid,
    original_query: &str,
    evaluated: &EvaluatedTurnPolicy,
) -> Result<String> {
    let plan = &evaluated.plan;
    let recalled_rendered = if plan.requests_recall() {
        if evaluated.launch_project_id.is_none() && plan.include_personal_recall() == Some(false) {
            None
        } else {
            let recall_params = SeedMemoryRecallParams {
                query: plan.recall_query().map(str::to_string),
                // #9603: Never accept a policy-supplied project scope; always derive the
                // #9603: project strictly from immutable `seed_session_launch_provenance`.
                scope: None,
                session_id: Some(session_id),
                include_personal: plan.include_personal_recall(),
                kinds: None,
                limit: plan.recall_limit(),
                max_bytes: None,
            };
            let recall = daemon
                .read(move |store| store.seed_memory_recall(&recall_params))
                .await?;
            (!recall.items.is_empty()).then_some(recall.rendered)
        }
    } else {
        None
    };

    Ok(compose_policy_tail_prompt(
        original_query,
        recalled_rendered.as_deref(),
        plan.tail_guidance(),
    ))
}
