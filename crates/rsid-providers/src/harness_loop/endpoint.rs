use super::catalog::{Dialect, Format, Profile, Route, TokenField};
use super::{
    ApiProvider, Arc, FreshCliLauncher, ModelCallControl, OpenRouterRoute, Result, RouteRefusal,
    RuntimeConfig, SessionProvider,
};
use crate::harness_api::{api_key::ApiCredential, providers::openai_api::OpenAiApiProvider};
use rsid_store::model_control::registry::RuntimeExecutionRoute;
use rsid_store::store_support::compatible_table::{MaxTokensField, ProviderQuirks};

#[cfg(any(test, feature = "test-seam", feature = "harness-fixture"))]
pub(super) const URL_ENV: &str = "SEED_HARNESS_FIXTURE_URL";

#[cfg(any(test, feature = "test-seam", feature = "harness-fixture"))]
pub(super) fn loopback(value: &str) -> Option<String> {
    let url = reqwest::Url::parse(value).ok()?;
    let host = url
        .host_str()?
        .trim_matches(['[', ']'])
        .parse::<std::net::IpAddr>()
        .ok()?;
    (url.scheme() == "http" && host.is_loopback()).then(|| value.to_owned())
}

#[cfg(any(test, not(any(feature = "test-seam", feature = "harness-fixture"))))]
pub(super) fn admit(route: &Route, vault: &crate::vault::VaultHandle) -> Result<ApiCredential> {
    let Some(slot) = route.slot else {
        return Ok(ApiCredential::None);
    };
    vault
        .admission_with_background_refresh(slot)
        .map_err(crate::vault::CredentialRefusal::into_daemon_error)?;
    Ok(ApiCredential::for_slot_only_in(vault, slot))
}

impl Route {
    pub(super) fn keyed(&self) -> bool {
        !self.unavailable
            && self
                .slot
                .is_none_or(|slot| crate::vault::global().resolvable(slot))
    }

    #[cfg(not(any(test, feature = "test-seam", feature = "harness-fixture")))]
    fn credential(&self) -> Result<ApiCredential> {
        admit(self, &crate::vault::global())
    }

    #[cfg(any(test, feature = "test-seam", feature = "harness-fixture"))]
    fn credential(&self) -> Result<ApiCredential> {
        if self.slot.is_some() || loopback(&self.endpoint).is_none() {
            return Err(crate::error::DaemonError::InvalidParam(
                "no Harness fixture server".into(),
            ));
        }
        Ok(ApiCredential::explicit(Some("inert-harness-fixture-key")))
    }

    pub(super) fn preflight(
        &self,
        model: &str,
        route: OpenRouterRoute,
        keyed: bool,
    ) -> std::result::Result<(), RouteRefusal> {
        match self.dialect {
            Dialect::ChatCompletions => {
                if route != OpenRouterRoute::Harness {
                    return Err(RouteRefusal::new(
                        "harness_route_disabled",
                        format!("the operator routes `{model}` to another engine"),
                    ));
                }
                crate::spawn_preflight::openrouter_harness_preflight(model, keyed).map_err(
                    |cause| match cause {
                        "missing_credential" => RouteRefusal::new(
                            "harness_credential_missing",
                            format!("no {} API key is configured", self.display_name),
                        ),
                        _ => RouteRefusal::new(
                            "harness_route_unsupported",
                            format!("`{model}`: {cause}"),
                        ),
                    },
                )
            }
        }
    }

    pub(super) fn operator_refusal(&self, runtime: &RuntimeConfig) -> Option<RouteRefusal> {
        match self.dialect {
            Dialect::ChatCompletions => {
                let provider = SessionProvider::OpenRouter;
                if runtime.provider_switched_off(provider) {
                    return Some(RouteRefusal::new(
                        "harness_operator_refused",
                        rsi_common::provider_launch_switch::refusal(provider),
                    ));
                }
                crate::openrouter_spend::cached_launch_refusal(
                    runtime,
                    crate::provider_status::ProviderStatusService::global(),
                    chrono::Utc::now(),
                )
                .map(|r| RouteRefusal::new(r.code, r.detail))
            }
        }
    }

    pub(super) fn provider(&self, p: &Profile) -> Result<Arc<dyn ApiProvider>> {
        match self.dialect {
            Dialect::ChatCompletions => Ok(Arc::new(OpenAiApiProvider::catalog_route(
                self.endpoint.clone(),
                self.credential()?,
                ProviderQuirks {
                    native_tools: matches!(p.tool_format, Format::NativeFunction),
                    max_tokens_field: match p.token_field {
                        TokenField::MaxTokens => MaxTokensField::MaxTokens,
                        TokenField::MaxCompletionTokens => MaxTokensField::MaxCompletionTokens,
                    },
                    default_max_output_tokens: Some(p.output_tokens),
                    ..Default::default()
                },
                p.recovery_output_tokens,
            )?)),
        }
    }

    pub(super) fn execution(&self) -> RuntimeExecutionRoute {
        match self.dialect {
            Dialect::ChatCompletions => RuntimeExecutionRoute::SessionHarnessOpenRouterHttp,
        }
    }

    pub(super) fn guard(
        &self,
        launcher: &FreshCliLauncher,
        control: Arc<dyn ModelCallControl>,
    ) -> Arc<dyn ModelCallControl> {
        match self.dialect {
            Dialect::ChatCompletions => {
                Arc::new(crate::openrouter_spend::SpendGuardedControl::cached(
                    control,
                    crate::openrouter_spend::SpendEnforcer::production(
                        Arc::clone(&launcher.runtime_config),
                        Arc::clone(&launcher.store),
                    ),
                ))
            }
        }
    }
}
