//! Saved custom-provider bindings survive same-ID resumes and successor chains.
//! Only the reference and nonsecret route are durable; keys are resolved anew.

use crate::claude::LaunchConfig;
use crate::error::{DaemonError, Result};
use crate::store::Store;
use crate::store::operator_settings::SessionCustomProviderBinding as Binding;
use crate::vault::VaultHandle;
use rsi_common::provider_resources::{endpoint_origin, nonsecret_endpoint};
use rsi_common::types::SessionProvider;
use uuid::Uuid;

/// Resolve before launch admission. Explicit inline overrides retain their
/// fresh-launch behavior. A launch-only key cannot be reconstructed later:
/// refuse that continuation rather than substituting an ambient credential.
pub fn resolve(
    store: &Store,
    vault: &VaultHandle,
    config: &mut LaunchConfig,
    session_id: Option<Uuid>,
    explicit: Option<Uuid>,
) -> Result<Option<Binding>> {
    if let Some(url) = config
        .openai_base_url
        .as_deref()
        .filter(|url| !url.is_empty())
    {
        nonsecret_endpoint(url).map_err(|code| DaemonError::InvalidParam(code.into()))?;
    }
    if let Some(id) = explicit {
        let (url, secret) =
            rsid_ops::operator_config::custom_providers::resolve_for_request(store, vault, id)?;
        let saved_key = secret.as_ref().map(|secret| secret.expose());
        if config.openai_base_url.as_deref().is_none_or(str::is_empty) {
            config.openai_base_url = Some(url.clone());
        }
        config.disable_deferred_tool_loading = config.openai_base_url.as_deref()
            == Some(url.as_str())
            && rsid_ops::operator_config::custom_providers::disables_deferred_tool_loading(
                store, id,
            )?;
        if config.openai_api_key.as_deref().is_none_or(str::is_empty) {
            config.openai_api_key = saved_key.map(str::to_owned);
        }
        config.provider = crate::harness_api::provider::provider_for_explicit_endpoint(
            config.provider,
            config.openai_base_url.as_deref(),
        )?;
        let provider = config.provider.unwrap_or(SessionProvider::Claude);
        let (base_url, requires_endpoint_credential) =
            nonsecret_endpoint(config.openai_base_url.as_deref().unwrap_or(&url))
                .map_err(|code| DaemonError::InvalidParam(code.into()))?;
        return Ok(Some(Binding {
            custom_provider_id: Some(id),
            uses_saved_endpoint: config.openai_base_url.as_deref() == Some(url.as_str()),
            base_url: if config.openai_base_url.as_deref() == Some(url.as_str()) {
                base_url
            } else {
                endpoint_origin(&base_url).map_err(|code| DaemonError::InvalidParam(code.into()))?
            },
            provider,
            uses_saved_credential: config.openai_api_key.as_deref() == saved_key,
            requires_credential: config.openai_api_key.is_some(),
            requires_endpoint_credential,
        }));
    }
    let mut binding = session_id
        .map(|id| store.resolve_session_custom_provider_binding(id))
        .transpose()?
        .flatten();
    if binding.is_none() {
        binding = config
            .continued_from
            .map(|id| store.resolve_session_custom_provider_binding(id))
            .transpose()?
            .flatten();
    }
    let Some(binding) = binding else {
        return config
            .openai_base_url
            .as_ref()
            .filter(|url| !url.is_empty())
            .map(|url| {
                let (base_url, requires_endpoint_credential) = nonsecret_endpoint(url)
                    .map_err(|code| DaemonError::InvalidParam(code.into()))?;
                Ok(Binding {
                    custom_provider_id: None,
                    base_url: endpoint_origin(&base_url)
                        .map_err(|code| DaemonError::InvalidParam(code.into()))?,
                    provider: config.provider.unwrap_or_default(),
                    uses_saved_endpoint: false,
                    uses_saved_credential: config.openai_api_key.is_none(),
                    requires_credential: config.openai_api_key.is_some(),
                    requires_endpoint_credential,
                })
            })
            .transpose();
    };
    if config
        .provider
        .is_some_and(|provider| provider != binding.provider)
    {
        return Err(DaemonError::InvalidParam(
            "custom_provider_runtime_changed: launch a new session with the desired provider"
                .into(),
        ));
    }
    config.provider = Some(binding.provider);
    nonsecret_endpoint(&binding.base_url).map_err(|code| DaemonError::InvalidParam(code.into()))?;
    if !binding.uses_saved_endpoint || binding.custom_provider_id.is_none() {
        return Err(DaemonError::InvalidParam("custom_provider_endpoint_unavailable: save the launch endpoint in Provider Setup and launch a new session".into()));
    }
    if !binding.uses_saved_credential || binding.requires_endpoint_credential {
        return Err(DaemonError::InvalidParam("custom_provider_credential_unavailable: save the launch credential in Provider Setup and launch a new session".into()));
    }
    let custom_provider_id = binding
        .custom_provider_id
        .expect("saved endpoint checked above");
    let (saved_url, secret) = rsid_ops::operator_config::custom_providers::resolve_for_request(
        store,
        vault,
        custom_provider_id,
    )?;
    let (saved_url, credential) =
        nonsecret_endpoint(&saved_url).map_err(|code| DaemonError::InvalidParam(code.into()))?;
    if credential {
        return Err(DaemonError::InvalidParam(
            "custom_provider_credential_unavailable: endpoint credential cannot be restored".into(),
        ));
    }
    if saved_url != binding.base_url {
        return Err(DaemonError::InvalidParam("custom_provider_endpoint_changed: launch a new session to use the edited provider endpoint".into()));
    }
    if binding.requires_credential && secret.is_none() {
        return Err(DaemonError::InvalidParam("custom_provider_credential_unavailable: restore the saved credential in Provider Setup".into()));
    }
    config.disable_deferred_tool_loading =
        rsid_ops::operator_config::custom_providers::disables_deferred_tool_loading(
            store,
            custom_provider_id,
        )?;
    config.openai_base_url = Some(binding.base_url.clone());
    config.openai_api_key = secret.map(|secret| secret.expose().to_owned());
    Ok(None) // descendants resolve the ancestor; no copied binding or secret
}

/// Fixture for a binding admitted by an earlier invocation. Production persists
/// the route and binding together through SessionLaunchFacts at admission.
#[cfg(any(test, feature = "test-seam"))]
pub fn persist(
    store: &Store,
    session_id: Uuid,
    mut binding: Binding,
    provider: SessionProvider,
) -> Result<()> {
    binding.provider = provider;
    store.set_session_custom_provider_binding(session_id, &binding)
}

pub async fn restore(
    store: &std::sync::Arc<rsid_core::store_lock::Mutex<Store>>,
    config: &mut LaunchConfig,
) -> Result<()> {
    let store = store.lock().await;
    resolve(
        &store,
        &crate::vault::global(),
        config,
        config.rsi_session_id,
        None,
    )?;
    if let Some(session_id) = config.rsi_session_id {
        let runtime = config.provider.unwrap_or_default();
        if let Some(route) = store.session_resource_launch_route(session_id, runtime)? {
            if route.requires_endpoint_credential {
                return Err(DaemonError::InvalidParam("custom_provider_credential_unavailable: endpoint credential cannot be restored".into()));
            }
            route
                .validate_endpoint(runtime, config.openai_base_url.as_deref())
                .map_err(|code| DaemonError::InvalidParam(code.into()))?;
            config.model = route.continuation_model(config.model.as_deref());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::operator_settings::StoredCustomProvider;
    use std::sync::Arc;

    fn launch_config() -> LaunchConfig {
        LaunchConfig {
            completion_gates: None,
            query: "hello".into(),
            title: None,
            agent_role: None,
            epic_spawn_ordinal: None,
            working_dir: None,
            provider: None,
            model: None,
            configured_context_window: None,
            max_turns: None,
            system_prompt: None,
            resume_session_id: None,
            session_kind: None,
            project_id: None,
            rsi_session_id: None,
            rsi_socket: None,
            rsi_session_token: None,
            continued_from: None,
            openai_base_url: None,
            openai_api_key: None,
            disable_deferred_tool_loading: false,
            conversation_history: None,
            workflow_id: None,
            workflow_id_override: None,
            max_retries: None,
            group_id: None,
            parent_id: None,
            effort: None,
            issue_identifier: None,
            issue_url: None,
            issue_tracker_id: None,
            scheduled_job_id: None,
            model_invocation_owner: None,
            model_invocation_dedup_key: None,
            model_invocation_request_fingerprint: None,
            skip_project_model_default: false,
            tool_policy: None,
            model_invocation_purpose:
                rsi_common::model_control::ModelInvocationPurpose::SessionLaunchFresh,
            sandbox: None,
            cargo_target_dir: None,
            execution_scratch: None,
            is_eval: false,
            skip_context_pipeline: false,
            capability_class: None,
            tags: Vec::new(),
            topology_node_id: None,
            topology_iteration: 0,
            structured_handoff: false,
            exec_target: rsi_common::exec_target::ExecTarget::Host,
            bench_profile: None,
            loop_knobs: rsi_common::bench_profile::LoopKnobs::default(),
            inject_harness_preamble: true,
            seed_agent_tools: false,
            session_profile: rsi_common::session_profile::SessionProfileId::Default,
        }
    }

    fn saved(store: &Store, name: &str, flagged: bool) -> Uuid {
        let id = Uuid::new_v4();
        store
            .set_custom_provider_record(&StoredCustomProvider {
                id,
                name: name.into(),
                base_url: format!("https://{name}.example/v1/messages"),
                default_model: String::new(),
                disable_deferred_tool_loading: flagged,
                ordinal: 0,
                deleted_at: None,
            })
            .unwrap();
        id
    }

    #[test]
    fn a_saved_providers_deferred_tool_loading_opt_out_reaches_the_launch_config_7544() {
        let dir = tempfile::tempdir().unwrap();
        let vault =
            crate::vault::VaultHandleBuilder::new(Arc::new(crate::vault::VaultSettings::default()))
                .dir(dir.path().join("vault"))
                .env(|_| None)
                .open()
                .unwrap();
        let store = Store::open_in_memory().unwrap();
        let flagged = saved(&store, "flagged", true);
        let plain = saved(&store, "plain", false);

        let mut config = launch_config();
        resolve(&store, &vault, &mut config, None, Some(plain)).unwrap();
        assert!(!config.disable_deferred_tool_loading);

        let session = Uuid::new_v4();
        let mut config = launch_config();
        let binding = resolve(&store, &vault, &mut config, None, Some(flagged))
            .unwrap()
            .unwrap();
        assert!(config.disable_deferred_tool_loading);
        persist(&store, session, binding, SessionProvider::Harness).unwrap();

        let mut continued = launch_config();
        resolve(&store, &vault, &mut continued, Some(session), None).unwrap();
        assert!(continued.disable_deferred_tool_loading);

        let mut overridden = launch_config();
        overridden.openai_base_url = Some("https://other.example/v1/messages".into());
        resolve(&store, &vault, &mut overridden, None, Some(flagged)).unwrap();
        assert!(!overridden.disable_deferred_tool_loading);
    }
}
