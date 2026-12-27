//! Model choice at turn boundaries, the model picker and session history.

use rsi_common::claude_catalog::CLAUDE_MODEL_MENU;
use rsi_common::model_control::BudgetScopeKind;
use rsi_common::model_utils::{
    DiscoveredModels, ModelAvailability, default_effort_level, id_pinned_effort,
    known_effort_ladder, session_switch_effort_levels,
};
use rsi_common::provider_profile::{AWS_ONLY_MODELS, ProviderProfile};
use rsi_common::rpc::RpcRequest;
use rsi_common::types::SessionProvider;
use rsid_core::error::{DaemonError, Result};
use rsid_providers::claude::LaunchConfig;
use rsid_providers::harness_loop;
use rsid_providers::launch_admission::LaunchAdmissionFacts;
use rsid_providers::launch_defaults::{
    admission_model_tier, launch_provider_label, provider_effective_model,
};
use rsid_store::config::RuntimeConfig;
use rsid_store_dag::prelude::MetricsStore;
use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

use crate::daemon::Daemon;
use crate::launch::refusal;

pub const METHODS: &[&str] = &["DiscoverModels", "GetModelSegments"];

/// Match the scopes of these two foreground, parentless launches in the
/// store's budget_scopes. Their new tree has no prior id, owner or retry.
/// A selector on effort matters even without a ceiling: NULL would skip it.
async fn effort_required(
    daemon: &Daemon,
    config: &LaunchConfig,
    facts: &LaunchAdmissionFacts<'_>,
) -> Result<bool> {
    let tier = admission_model_tier(facts.provider, config.model.as_deref());
    let provider = launch_provider_label(facts.provider).to_ascii_lowercase();
    let project = facts.resolved_project_id.map(|id| id.to_string());
    let session = facts.session_id.to_string();
    let policies = daemon
        .read(|store| store.list_model_budget_policies())
        .await?;
    Ok(policies.iter().any(|policy| {
        let id = policy.scope_id.as_deref();
        (policy.effort.is_some() || policy.ceiling_effort.is_some())
            && policy
                .purpose
                .is_none_or(|p| p == config.model_invocation_purpose)
            && policy.model_tier.is_none_or(|t| t == tier)
            && match policy.scope_kind {
                BudgetScopeKind::Global => true,
                BudgetScopeKind::Provider => id == Some(provider.as_str()),
                BudgetScopeKind::Subsystem => id == Some("foreground"),
                BudgetScopeKind::Project => id.is_some() && id == project.as_deref(),
                BudgetScopeKind::Session => id == Some(session.as_str()),
                _ => false,
            }
    }))
}

/// The model admission runs for a requested id: trimmed, blank as unnamed, then
/// the provider's default rule. #9679: a turn-policy plan is checked against it.
pub(crate) fn admission_model(
    provider: SessionProvider,
    requested: Option<&str>,
) -> Option<String> {
    provider_effective_model(provider, requested.map(str::trim).filter(|s| !s.is_empty()))
}

/// Resolve the pair on the very configuration admission and the adapter
/// consume. A provider default with no known id stays unnamed.
pub(crate) async fn resolve_turn_choice(
    daemon: &Daemon,
    config: &mut LaunchConfig,
    facts: &LaunchAdmissionFacts<'_>,
) -> Result<()> {
    let provider = facts.provider;
    config.model = admission_model(provider, config.model.as_deref());
    let model = config.model.as_deref();
    let label = model.unwrap_or("the default model");
    let pinned = model.and_then(|id| id_pinned_effort(provider, id));
    let requested = config
        .effort
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase());
    if let (Some(pin), Some(level)) = (pinned, requested.as_deref())
        && pin != level
    {
        return Err(refusal(
            "model_effort_conflict",
            format!("model `{label}` pins effort `{pin}`, conflicting with `{level}`"),
        ));
    }
    let supports = |level: &str| {
        session_switch_effort_levels(provider).is_some_and(|levels| levels.contains(&level))
            && model
                .and_then(known_effort_ladder)
                .is_none_or(|levels| levels.contains(&level))
    };
    let effort = match pinned.or(requested.as_deref()) {
        Some(level) if !supports(level) => {
            return Err(refusal(
                "unsupported_effort",
                format!("{provider:?} model `{label}` does not support effort `{level}`"),
            ));
        }
        Some(level) => Some(level),
        // Send the model default explicitly so a CLI login cannot override it.
        None => model
            .and_then(default_effort_level)
            .filter(|level| supports(level)),
    };
    if effort.is_none() && effort_required(daemon, config, facts).await? {
        return Err(refusal(
            "effort_required",
            format!("choose an explicit effort for {provider:?} model `{label}` under this budget"),
        ));
    }
    config.effort = effort.map(str::to_owned);
    Ok(())
}

#[derive(Default, Deserialize)]
struct DiscoverModelsParams {
    provider: Option<SessionProvider>,
    include_capabilities: Option<bool>,
}

#[derive(Deserialize)]
struct SessionParams {
    session_id: Uuid,
}

fn params<T: serde::de::DeserializeOwned>(value: &Value) -> Result<T> {
    // A serde struct can also decode a positional array. Both calls take named fields.
    if !value.is_object() {
        return Err(DaemonError::InvalidParam(
            "Expected a parameter object".into(),
        ));
    }
    serde_json::from_value(value.clone())
        .map_err(|error| DaemonError::InvalidParam(format!("Invalid params: {error}")))
}

/// Use only bundled data. Live discovery can run a CLI and refresh credentials.
fn discover_models(runtime: &RuntimeConfig, provider: SessionProvider) -> DiscoveredModels {
    let catalog = match provider {
        SessionProvider::Claude => {
            let menu = match runtime.provider_profile() {
                ProviderProfile::All => CLAUDE_MODEL_MENU,
                ProviderProfile::AwsOnly => AWS_ONLY_MODELS,
            };
            menu.iter()
                .map(|&(id, name)| (id.to_owned(), name.to_owned()))
                .collect()
        }
        SessionProvider::Codex => rsid_providers::codex::codex_fallback_models(),
        SessionProvider::Antigravity => rsid_providers::agy::fallback_models(),
        // #9667: the approved ids only; no other id launches.
        SessionProvider::Harness => harness_loop::approved_models(),
        _ => return DiscoveredModels::default(),
    };
    let mut answer = DiscoveredModels {
        source: Some("bundled".into()),
        ..Default::default()
    };
    for (id, name) in catalog {
        // Match provider_spawn_preflight, including the exact refusal text.
        let effective = provider_effective_model(provider, Some(&id));
        let refusal = runtime
            .launch_model_refusal(provider, effective.as_deref())
            .or_else(|| {
                (provider == SessionProvider::Harness)
                    .then(|| harness_loop::offer_refusal(runtime, effective.as_deref()?))
                    .flatten()
                    .map(|refused| refused.to_string())
            });
        if let Some(reason) = refusal {
            answer.unavailable.push(ModelAvailability {
                model: id,
                available: false,
                reason,
            });
        } else {
            answer.models.push((id, name));
        }
    }
    answer
}

pub async fn handle(daemon: &Daemon, request: &RpcRequest) -> Result<Value> {
    match request.method.as_str() {
        "DiscoverModels" => {
            let params = if request.params.is_null() {
                DiscoverModelsParams::default()
            } else {
                params(&request.params)?
            };
            let provider = params.provider.unwrap_or(SessionProvider::Claude);
            let answer = {
                // One configuration for the whole menu, even across a batch update.
                let _guard = daemon.config_update.lock().await;
                discover_models(&daemon.runtime, provider)
            };
            if params.include_capabilities.unwrap_or_default() {
                Ok(serde_json::to_value(answer)?)
            } else {
                Ok(serde_json::to_value(answer.models)?)
            }
        }
        "GetModelSegments" => {
            let SessionParams { session_id } = params(&request.params)?;
            // A launch alone does not yet write a segment. Return only stored rows.
            let segments = daemon
                .read(move |store| store.load_model_segments(session_id))
                .await?;
            Ok(serde_json::to_value(segments)?)
        }
        _ => unreachable!("dispatch checked model_control::METHODS"),
    }
}
