//! Read-only provider admission and tool-policy checks shared with the daemon's
//! spawn backstops. No provider process or model request is started here.
use std::sync::Arc;

use crate::claude::LaunchConfig;
use crate::codex::CodexClient;
use crate::config::RuntimeConfig;
use crate::error::{DaemonError, Result};
use crate::launch_defaults::provider_effective_model;
use crate::store::Store;
use rsi_common::harness_manager_v2::ManagerLaunchChoiceV2;
use rsi_common::provider_login::PROVIDER_LOGIN_REQUIRED_CODE;
use rsi_common::types::SessionProvider;
use rsid_ops::provider_login::{LoginProvider, ProviderLoginService};
use rsid_store::store_support::provider_defaults::{
    MODEL_UNAVAILABLE_CODE, OPENROUTER_DEFAULT_MODEL,
};

pub fn cached_topology_pin_refusal(
    store: &Store,
    config: &Arc<RuntimeConfig>,
    login: &ProviderLoginService,
    pin: &ManagerLaunchChoiceV2,
) -> Option<(&'static str, String)> {
    cached_pin_refusal(store, config, login, pin, true, false)
}

pub fn cached_dispatch_pin_refusal(
    store: &Store,
    config: &Arc<RuntimeConfig>,
    login: &ProviderLoginService,
    pin: &ManagerLaunchChoiceV2,
) -> Option<(&'static str, String)> {
    cached_pin_refusal(store, config, login, pin, true, true)
}

pub fn cached_dispatch_preview_pin_refusal(
    store: &Store,
    config: &Arc<RuntimeConfig>,
    login: &ProviderLoginService,
    pin: &ManagerLaunchChoiceV2,
) -> Option<(&'static str, String)> {
    cached_pin_refusal(
        store,
        config,
        login,
        pin,
        pin.provider != SessionProvider::OpenRouter,
        true,
    )
}

fn cached_pin_refusal(
    store: &Store,
    config: &Arc<RuntimeConfig>,
    login: &ProviderLoginService,
    pin: &ManagerLaunchChoiceV2,
    check_spend: bool,
    check_auth_episode: bool,
) -> Option<(&'static str, String)> {
    let provider = pin.provider;
    let model = pin.model.trim();
    let now = chrono::Utc::now();
    if check_auth_episode
        && let Ok(stats) = store.provider_launch_stats(now)
        && let Some(mut episode) = stats
            .get(&format!("{provider:?}"))
            .and_then(|stats| stats.auth_episode(now))
    {
        if let Some(login_provider) = LoginProvider::for_launch(provider, Some(model)) {
            episode.apply_login(&login.login(login_provider), now);
        }
        if episode.refuses() {
            return Some((
                rsi_common::agent_provider_status::PROVIDER_AUTH_INVALID_DETAIL,
                format!(
                    "{provider:?} authentication episode started at {}; last failure at {}; waiting for recovery",
                    episode.started_at, episode.last_failure_at
                ),
            ));
        }
    }
    if let Some(reason) = config.launch_model_refusal(provider, Some(&pin.model)) {
        return Some((
            rsi_common::provider_profile::launch_refusal_code(&reason),
            reason,
        ));
    }
    if !model.is_empty() {
        match store.model_unavailable(&format!("{provider:?}"), model, chrono::Utc::now()) {
            Ok(Some(_)) => return Some(model_unavailable(pin)),
            Ok(None)
                if matches!(
                    provider,
                    SessionProvider::Codex | SessionProvider::CodexAppServer
                ) =>
            {
                if CodexClient::cached_live_catalog_view(config)
                    .is_some_and(|catalog| catalog.live_contains(model) == Some(false))
                {
                    return Some(model_unavailable(pin));
                }
            }
            _ => {}
        }
    }
    if check_spend
        && crate::openrouter_spend::launch_bills_openrouter(provider, None, Some(model))
        && let Some(refusal) = crate::openrouter_spend::cached_launch_refusal(
            config,
            crate::provider_status::ProviderStatusService::global(),
            chrono::Utc::now(),
        )
    {
        return Some((refusal.code, refusal.detail));
    }
    LoginProvider::for_launch(provider, Some(&pin.model))
        .and_then(|provider| login.cached_launch_refusal(provider))
        .map(|reason| (PROVIDER_LOGIN_REQUIRED_CODE, reason))
}

fn model_unavailable(pin: &ManagerLaunchChoiceV2) -> (&'static str, String) {
    (
        MODEL_UNAVAILABLE_CODE,
        format!(
            "{:?} has refused or withdrawn {}; restore availability for this model",
            pin.provider, pin.model
        ),
    )
}

/// Read-only launch inputs. Adapters must forward the launching session's
/// policy, private canary and provider probes rather than using ambient defaults.
pub trait ProviderSpawnProbe {
    fn runtime_config(&self) -> &crate::config::RuntimeConfig;
    fn session_tool_policy(&self) -> Option<&rsi_common::harness_tool_policy::HarnessToolPolicy>;
    fn codex_custody_refusal(&self, config: &LaunchConfig) -> Option<String>;
    fn bedrock_credential_available(&self) -> bool;
    fn bedrock_region_available(&self) -> bool;
    fn openrouter_credential_available(&self) -> bool;
}

pub struct ProviderToolPolicy<'a> {
    provider: SessionProvider,
    runtime: &'a crate::config::RuntimeConfig,
    stored: Option<&'a rsi_common::harness_tool_policy::HarnessToolPolicy>,
}
impl<'a> ProviderToolPolicy<'a> {
    pub fn new(
        provider: SessionProvider,
        runtime: &'a crate::config::RuntimeConfig,
        stored: Option<&'a rsi_common::harness_tool_policy::HarnessToolPolicy>,
    ) -> Self {
        Self {
            provider,
            runtime,
            stored,
        }
    }
}

/// Shared pre-leaf checks. The spawn chokepoint keeps this backstop in its
/// original order for every launch purpose; successors also call it before
/// taking their durable effect claim.
pub fn provider_spawn_preflight<L: ProviderSpawnProbe>(
    provider: SessionProvider,
    config: &LaunchConfig,
    inner: &L,
) -> Result<()> {
    // #692: the operator launch-model allowlist also gates this provider-level
    // chokepoint, which continuations, rotations and successors reach without
    // passing through `launch_session`. Callers preflight earlier, before any
    // admission or custody effect; this is the structural backstop. An empty
    // list is a no-op.
    if let Some(reason) = inner.runtime_config().launch_model_refusal(
        provider,
        provider_effective_model(provider, config.model.as_deref()).as_deref(),
    ) {
        return Err(DaemonError::PolicyDenied(reason));
    }
    // #3177: a bench launch must be provably Harness-only before anything
    // starts: no Codex process, no fallback to one, whatever the settings say.
    if config.bench().is_some() {
        bench_route_preflight(provider, config, inner)?;
    }
    // #3154: the OpenRouter spend ceiling also gates this chokepoint, which
    // continuations, rotations and successors reach without passing through
    // `freeze_launch_identity`. It judges the last probe of the account usage
    // and fails closed when that is stale; a cap that is off admits.
    if crate::openrouter_spend::launch_bills_openrouter(
        provider,
        config.openai_base_url.as_deref(),
        config.model.as_deref(),
    ) {
        crate::openrouter_spend::check_launch_cached(
            inner.runtime_config(),
            crate::provider_status::ProviderStatusService::global(),
            chrono::Utc::now(),
        )?;
    }
    Ok(())
}

/// Read-only successor admission before the one-use effect claim. Keep the
/// dispatch backstops at their existing locations: other launch purposes must
/// retain the same refusal order (including execution-capability refusals).
pub fn successor_provider_preflight<L: ProviderSpawnProbe>(
    provider: SessionProvider,
    config: &LaunchConfig,
    inner: &L,
) -> Result<()> {
    provider_spawn_preflight(provider, config, inner)?;
    crate::vault::admit_provider_spawn(provider, config)?;
    let guarded = ProviderToolPolicy::new(
        provider,
        inner.runtime_config(),
        inner.session_tool_policy(),
    );
    let cli = |codex: bool| -> Result<()> {
        ProviderToolPolicy::refuse_container(config)?;
        let resolved = guarded.cli_config(config)?;
        if codex && let Some(reason) = inner.codex_custody_refusal(&resolved) {
            return Err(DaemonError::PolicyDenied(reason));
        }
        Ok(())
    };
    let harness = || -> Result<()> {
        if let Some(reason) = rsi_common::harness_tool_policy::provider_policy_refusal(
            SessionProvider::Harness,
            inner.session_tool_policy(),
        ) {
            return Err(ProviderToolPolicy::refusal(&reason));
        }
        Ok(())
    };
    match provider {
        SessionProvider::Claude => cli(false),
        SessionProvider::Codex | SessionProvider::Pioneer => cli(true),
        // This is the asynchronous app-server route, never the synchronous
        // Codex fallback. Its own policy admission remains in launch.rs.
        SessionProvider::CodexAppServer => Ok(()),
        SessionProvider::Local | SessionProvider::Antigravity => {
            ProviderToolPolicy::refuse_container(config)?;
            guarded.refuse_if_policy()
        }
        SessionProvider::Harness => harness(),
        SessionProvider::Bedrock => {
            bedrock_vendor_preflight(config)?;
            let model = config
                .model
                .as_deref()
                .unwrap_or(crate::bedrock::BEDROCK_DEFAULT_MODEL);
            if inner.runtime_config().bedrock_route_for(model)
                == crate::config::OpenRouterRoute::Harness
            {
                let cause = if model.trim().is_empty() {
                    Some("unsupported_model")
                } else if !inner.bedrock_region_available() {
                    Some("missing_region")
                } else if !inner.bedrock_credential_available() {
                    Some("missing_credential")
                } else {
                    None
                };
                if let Some(cause) = cause {
                    if !inner.runtime_config().bedrock_fallback_enabled() {
                        return Err(DaemonError::InvalidParam(format!(
                            "Bedrock harness route preflight: {cause}"
                        )));
                    }
                } else {
                    return harness();
                }
            }
            cli(true)
        }
        SessionProvider::OpenRouter => {
            let model = config.model.as_deref().unwrap_or(OPENROUTER_DEFAULT_MODEL);
            if inner.runtime_config().openrouter_route_resolution(model).0
                != crate::config::OpenRouterRoute::CodexCli
            {
                match openrouter_harness_preflight(model, inner.openrouter_credential_available()) {
                    Ok(()) => return harness(),
                    Err(cause) if !inner.runtime_config().openrouter_fallback_enabled() => {
                        return Err(DaemonError::OpenRouterRoutePreflight { cause });
                    }
                    Err(_) => {}
                }
            }
            cli(true)
        }
        other => Err(DaemonError::InvalidParam(format!(
            "unsupported provider for spawn: {other:?}"
        ))),
    }
}

pub fn bedrock_vendor_preflight(config: &LaunchConfig) -> Result<()> {
    if config
        .model
        .as_deref()
        .and_then(crate::bedrock::bedrock_vendor)
        == Some(crate::bedrock::BedrockVendor::Anthropic)
    {
        return Err(DaemonError::InvalidParam(
            "Bedrock Claude models run through Claude Code or the Harness; relaunch the session instead of resuming it on the Bedrock provider".into(),
        ));
    }
    Ok(())
}

/// #3177: refuse a bench launch unless its route is the Harness with no
/// fallback possible. `Harness` is the direct API loop. `OpenRouter` must
/// resolve to the Harness route (an operator `codex_cli` route is refused), the
/// Codex fallback setting must be off (a failed preflight on a continuation or
/// rotation could otherwise reach the Codex CLI), and the Harness preflight must
/// pass. Every other provider runs a CLI or a non-Harness client. The refusal is
/// `PolicyDenied("bench_route_required:<reason>")`, raised before any launch,
/// so no process of any kind has started.
fn bench_route_preflight<L: ProviderSpawnProbe>(
    provider: SessionProvider,
    config: &LaunchConfig,
    inner: &L,
) -> Result<()> {
    let refuse = |reason: String| {
        DaemonError::PolicyDenied(format!(
            "{}:{reason}",
            rsi_common::bench_profile::BENCH_ROUTE_REQUIRED
        ))
    };
    match provider {
        SessionProvider::Harness => Ok(()),
        SessionProvider::OpenRouter => {
            let model = config.model.as_deref().unwrap_or(OPENROUTER_DEFAULT_MODEL);
            let runtime = inner.runtime_config();
            if runtime.openrouter_route_resolution(model).0
                != crate::config::OpenRouterRoute::Harness
            {
                return Err(refuse("route_not_harness".into()));
            }
            if runtime.openrouter_fallback_enabled() {
                return Err(refuse("fallback_enabled".into()));
            }
            openrouter_harness_preflight(model, inner.openrouter_credential_available())
                .map_err(|cause| refuse(format!("preflight_{cause}")))
        }
        other => Err(refuse(format!(
            "provider_{}",
            rsi_common::harness_tool_policy::provider_label(other)
        ))),
    }
}

pub fn openrouter_harness_preflight(
    model: &str,
    credential_available: bool,
) -> std::result::Result<(), &'static str> {
    let normalized = crate::openrouter::harness_model_id(model).ok_or("unsupported_model")?;
    if !credential_available {
        return Err("missing_credential");
    }
    if crate::openrouter::catalog_tool_support(normalized) == Some(false) {
        return Err("no_tool_support");
    }
    // #7276: a variable-price router is launched only with a pre-call ceiling;
    // without one it is refused by name, never run as if it were free.
    if let Some(cause) = crate::openrouter::variable_price_bound_refusal(normalized) {
        return Err(cause);
    }
    Ok(())
}

impl<'a> ProviderToolPolicy<'a> {
    fn under_policy(&self) -> bool {
        self.runtime
            .session_is_under_tool_policy(self.provider, self.stored)
    }

    pub fn refusal(refusal: &str) -> DaemonError {
        DaemonError::PolicyDenied(format!(
            "{refusal}: this session's tool policy cannot be enforced on the selected provider \
             route"
        ))
    }

    /// The launch config a Claude or Codex CLI process starts with: the same
    /// config carrying the session's resolved policy, or a refusal when the CLI
    /// cannot express every field of it. A session under no policy keeps
    /// `config` untouched, so its argv is exactly what it was.
    pub fn cli_config<'c>(
        &self,
        config: &'c LaunchConfig,
    ) -> Result<std::borrow::Cow<'c, LaunchConfig>> {
        if !self.under_policy() {
            return Ok(std::borrow::Cow::Borrowed(config));
        }
        let stored = self.stored;
        // The daemon-wide Harness defaults are never stored and no CLI enforces
        // them, so a Harness-loop session they restrict cannot take a CLI route.
        let defaults_restrict =
            rsi_common::harness_tool_policy::provider_runs_harness_loop(self.provider)
                && !self.runtime.harness_tool_policy_defaults().is_default();
        let unsupported = if defaults_restrict || stored.is_none() {
            Some("daemon_defaults")
        } else {
            stored
                .and_then(rsi_common::harness_tool_policy::HarnessToolPolicy::cli_unsupported_field)
        };
        if let Some(what) = unsupported {
            return Err(Self::refusal(&format!(
                "{}:{}:{what}",
                rsi_common::harness_tool_policy::TOOL_POLICY_UNSUPPORTED_FOR_PROVIDER,
                rsi_common::harness_tool_policy::provider_label(self.provider)
            )));
        }
        let mut resolved = config.clone();
        resolved.tool_policy = stored.cloned();
        Ok(std::borrow::Cow::Owned(resolved))
    }

    /// #3176: a container-bound session runs only on the Harness loop, whose
    /// tools reach the container. Every CLI, Local and Antigravity route would
    /// run its tools on the host, so each is refused, including an OpenRouter or
    /// Bedrock fallback to the Codex CLI. There is no fallback to the host.
    pub fn refuse_container(config: &LaunchConfig) -> Result<()> {
        if config.exec_target.is_container() {
            return Err(DaemonError::PolicyDenied(format!(
                "{}:provider_not_harness",
                rsi_common::exec_target::EXEC_TARGET_INVALID
            )));
        }
        Ok(())
    }

    /// A route that enforces no part of a policy (Local, Antigravity).
    pub fn refuse_if_policy(&self) -> Result<()> {
        if self.under_policy() {
            return Err(Self::refusal(&format!(
                "{}:{}",
                rsi_common::harness_tool_policy::TOOL_POLICY_UNSUPPORTED_FOR_PROVIDER,
                rsi_common::harness_tool_policy::provider_label(self.provider)
            )));
        }
        Ok(())
    }
}

/// #2755: refuse a Codex CLI launch that installs the sandbox custody hook
/// (a session launch with an installed `seed-rpc` sibling; the same condition as
/// `CodexClient::build_cmd_with_custom_provider`) while the contract canary
/// found the installed codex-cli does not trust that hook and the operator
/// setting `codex_refuse_untrusted_custody_hook` is on. A launch with no
/// session identity installs no hook and is never refused.
pub fn codex_custody_refusal_with(
    service: &crate::provider_contract::ProviderContractService,
    runtime_config: &crate::config::RuntimeConfig,
    config: &LaunchConfig,
) -> Option<String> {
    config.rsi_session_id?;
    service.codex_custody_refusal(runtime_config.codex_refuse_untrusted_custody_hook_enabled())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cached_pin_holds_open_auth_episode_and_reopens_after_success_9073() {
        let store = Store::open_in_memory().unwrap();
        let config = RuntimeConfig::from_config(&crate::config::Config::default());
        let login = ProviderLoginService::for_manager();
        let failed_at = (chrono::Utc::now() - chrono::Duration::minutes(1)).to_rfc3339(); // test-host-dependencies: allow admission compares the fixture to its live clock, with a minute of margin
        store.conn.execute(
            "INSERT INTO sessions (id, provider, query, working_dir, status, created_at, updated_at, stop_reason, session_kind, duration_ms) VALUES ('00000000-0000-4000-8000-000000009073', 'Codex', 'q', '/tmp', 'Failed', ?1, ?1, 'provider_error:provider_auth_invalid', 'Task', 2000)",
            [&failed_at],
        ).unwrap();
        let pin = |provider| ManagerLaunchChoiceV2 {
            provider,
            model: "test-model".to_string(),
            effort: None,
        };
        let codex = pin(SessionProvider::Codex);
        let claude = pin(SessionProvider::Claude);
        let refusal = cached_dispatch_pin_refusal(&store, &config, &login, &codex).unwrap();
        assert_eq!(refusal.0, "auth_invalid");
        assert!(refusal.1.contains("authentication episode started at"));
        assert_eq!(
            cached_dispatch_pin_refusal(&store, &config, &login, &claude),
            None
        );
        let succeeded_at = chrono::Utc::now().to_rfc3339();
        store.conn.execute(
            "INSERT INTO sessions (id, provider, query, working_dir, status, created_at, updated_at, session_kind, duration_ms) VALUES ('00000000-0000-4000-8000-000000009074', 'Codex', 'q', '/tmp', 'Completed', ?1, ?1, 'Task', 2000)",
            [&succeeded_at],
        ).unwrap();
        assert_eq!(
            cached_dispatch_pin_refusal(&store, &config, &login, &codex),
            None
        );
    }

    #[test]
    fn openrouter_preflight_preserves_refusal_order_and_uses_the_credential_probe() {
        // A bad model must keep its original refusal even when credentials
        // are also missing. Neither refusal starts a fallback or any provider.
        assert_eq!(
            openrouter_harness_preflight("qwen3:14b", false),
            Err("unsupported_model")
        );
        let model = format!("vendor/preflight-{}", uuid::Uuid::new_v4());
        assert_eq!(
            openrouter_harness_preflight(&model, false),
            Err("missing_credential")
        );
        assert_eq!(openrouter_harness_preflight(&model, true), Ok(()));
    }

    /// #7276: OpenRouter's own routers (`openrouter/<name>`) are OpenRouter
    /// models, not an explicit routing prefix in front of an invalid id.
    #[test]
    fn openrouter_router_ids_pass_the_harness_preflight() {
        for router in ["openrouter/auto", "typesafe/jev-router"] {
            assert_eq!(openrouter_harness_preflight(router, true), Ok(()));
        }
    }

    #[test]
    fn cached_model_preflight_reads_the_live_operator_allowlist_8084() {
        let store = Store::open_in_memory().unwrap();
        let config = RuntimeConfig::from_config(&crate::config::Config::default());
        let login = ProviderLoginService::for_manager();
        let pin = ManagerLaunchChoiceV2 {
            provider: SessionProvider::Claude,
            model: "claude-sonnet-5-5".to_owned(),
            effort: Some("high".to_owned()),
        };
        *config.launch_model_allowlist.write() = vec![pin.model.clone()];
        assert_eq!(
            cached_topology_pin_refusal(&store, &config, &login, &pin),
            None
        );
        *config.launch_model_allowlist.write() = vec!["claude-opus-5-5".to_owned()];
        assert_eq!(
            cached_topology_pin_refusal(&store, &config, &login, &pin).map(|(code, _)| code),
            Some(rsi_common::launch_allowlist::LAUNCH_MODEL_NOT_ALLOWED)
        );
    }

    #[test]
    fn an_armed_spend_cap_refuses_a_metered_openrouter_pin_and_no_subscription_pin_8701() {
        use rsi_common::openrouter_spend::{SPEND_CAP_PROBE_STALE_CODE, SPEND_CAP_REACHED_CODE};
        let store = Store::open_in_memory().unwrap();
        let config = RuntimeConfig::from_config(&crate::config::Config::default());
        let login = ProviderLoginService::for_manager();
        let pin = |provider, model: &str| ManagerLaunchChoiceV2 {
            provider,
            model: model.to_owned(),
            effort: Some("high".to_owned()),
        };
        let gemini = pin(SessionProvider::OpenRouter, "google/gemini-4-carbon");
        let claude = pin(SessionProvider::Claude, "claude-sonnet-5-5");
        config.arm_openrouter_spend_cap(0.01, 0.0, chrono::Utc::now());
        let code = cached_topology_pin_refusal(&store, &config, &login, &gemini).map(|(c, _)| c);
        assert!(
            matches!(
                code,
                Some(SPEND_CAP_REACHED_CODE | SPEND_CAP_PROBE_STALE_CODE)
            ),
            "{code:?}"
        );
        assert_eq!(
            cached_topology_pin_refusal(&store, &config, &login, &claude),
            None
        );
    }
}
