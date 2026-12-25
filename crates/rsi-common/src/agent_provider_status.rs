//! `AgentGetProviderStatus` (#1044): a secret-free, bounded read of whether a
//! provider can take work (configured, reachable, remaining credit, recent
//! 402/429 and launch failures). The daemon makes any remote call with its own
//! credentials; nothing in these types can carry a key.

use crate::provider_credentials::CredentialCheckClass;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// `refusal_detail` of a launch refused by an open auth-failure episode.
pub const PROVIDER_AUTH_INVALID_DETAIL: &str = "auth_invalid";

/// Error code for an unknown `provider` filter.
pub const PROVIDER_STATUS_UNKNOWN_PROVIDER: &str = "provider_status_unknown_provider";
/// Error code for a `models` list on anything but `provider:"openrouter"`.
pub const PROVIDER_STATUS_MODELS_NEED_OPENROUTER: &str = "provider_status_models_need_openrouter";
/// Error code for a `models` list that is too long or names an invalid id.
pub const PROVIDER_STATUS_MODELS_INVALID: &str = "provider_status_models_invalid";
pub const PROVIDER_STATUS_MODEL_NEEDS_BEDROCK: &str = "provider_status_model_needs_bedrock";
pub const PROVIDER_STATUS_MODEL_INVALID: &str = "provider_status_model_invalid";
/// Error code for `run_budget_usd` / `run_sessions` on anything but
/// `provider:"openrouter"`, or `run_sessions` without a `run_budget_usd`.
pub const PROVIDER_STATUS_RUN_BUDGET_NEEDS_OPENROUTER: &str =
    "provider_status_run_budget_needs_openrouter";
/// Error code for a `run_budget_usd` that is not a positive finite number, or a
/// `run_sessions` list that is too long.
pub const PROVIDER_STATUS_RUN_BUDGET_INVALID: &str = "provider_status_run_budget_invalid";

/// Closed set of provider names the verb reports. Session providers use their
/// snake_case name; `anthropic` and `openai` are the Harness API credential
/// slots (no session provider of their own).
pub const PROVIDER_STATUS_NAMES: [&str; 11] = [
    "claude",
    "codex",
    "pioneer",
    "openrouter",
    "bedrock",
    "local",
    "antigravity",
    "codex_app_server",
    "harness",
    "anthropic",
    "openai",
];

/// Window for the launch and failure counters.
pub const PROVIDER_STATUS_FAILURE_WINDOW_SECS: i64 = 24 * 60 * 60;
/// Lookback for the last 402/429 timestamps.
pub const PROVIDER_STATUS_LAST_ERROR_LOOKBACK_SECS: i64 = 7 * 24 * 60 * 60;
/// How long after an episode's last auth failure one probe launch is admitted
/// when no login-state reading ends it first (hub #2957; the same one-hour
/// shape as the #2735 model probe, but shorter because a re-login is cheap).
pub const PROVIDER_AUTH_PROBE_INTERVAL_SECS: i64 = 60 * 60;
/// The least time after an auth failure before a logged-in reading re-opens
/// admission, so a login the CLI reports as fine while the provider still
/// rejects its token costs at most one failed launch per this interval.
pub const PROVIDER_AUTH_LOGIN_RECHECK_MIN_SECS: i64 = 5 * 60;
/// Response cache TTL for the remote (network) portion.
pub const PROVIDER_STATUS_CACHE_TTL_SECS: u64 = 60;

/// Strict request; omit `provider` for every provider.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentGetProviderStatusRequestV1 {
    #[serde(default)]
    pub provider: Option<String>,
    /// OpenRouter model ids whose current prices (from the daemon's own model
    /// discovery, per million tokens, with the fetch time) the `openrouter`
    /// entry returns in `model_prices` (#3154). Needs `provider:"openrouter"`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
    /// A benchmark run's USD budget (#3154). The `openrouter` entry returns
    /// `run_budget`: whether the run may launch its next task, judged from the
    /// spend of `run_sessions` against this budget and the cap's remainder.
    /// Needs `provider:"openrouter"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_budget_usd: Option<f64>,
    /// The sessions the run launched so far; their invocation spend is the
    /// run's spend. Empty for a run about to start.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub run_sessions: Vec<uuid::Uuid>,
    /// A portfolio seat (#4049) may name the covered project it reads the
    /// host-wide report for; a project outside its grant is refused
    /// `global_project_not_in_grant`. Ignored for a manager or Epic lead,
    /// whose read is not project-scoped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<uuid::Uuid>,
    // #8770: a Bedrock model id; the bedrock entry then carries model_availability.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

impl AgentGetProviderStatusRequestV1 {
    fn validate_model(&self) -> Result<(), &'static str> {
        let Some(model) = self.model.as_deref() else {
            return Ok(());
        };
        if self.provider.as_deref() != Some("bedrock") {
            return Err(PROVIDER_STATUS_MODEL_NEEDS_BEDROCK);
        }
        let well_formed = !model.is_empty()
            && model.len() <= crate::openrouter_spend::MODEL_ID_MAX_LEN
            && model.bytes().all(|byte| byte.is_ascii_graphic());
        if well_formed {
            return Ok(());
        }
        Err(PROVIDER_STATUS_MODEL_INVALID)
    }

    /// # Errors
    /// [`PROVIDER_STATUS_UNKNOWN_PROVIDER`] when `provider` is not a known name.
    pub fn validate(&self) -> Result<(), &'static str> {
        match self.provider.as_deref() {
            Some(name) if !PROVIDER_STATUS_NAMES.contains(&name) => {
                return Err(PROVIDER_STATUS_UNKNOWN_PROVIDER);
            }
            _ => {}
        }
        self.validate_model()?;
        if self.run_budget_usd.is_some() || !self.run_sessions.is_empty() {
            if self.provider.as_deref() != Some("openrouter") || self.run_budget_usd.is_none() {
                return Err(PROVIDER_STATUS_RUN_BUDGET_NEEDS_OPENROUTER);
            }
            if self
                .run_budget_usd
                .is_some_and(|budget| !budget.is_finite() || budget <= 0.0)
                || self.run_sessions.len() > crate::openrouter_spend::RUN_SESSIONS_MAX
            {
                return Err(PROVIDER_STATUS_RUN_BUDGET_INVALID);
            }
        }
        if self.models.is_empty() {
            return Ok(());
        }
        if self.provider.as_deref() != Some("openrouter") {
            return Err(PROVIDER_STATUS_MODELS_NEED_OPENROUTER);
        }
        if self.models.len() > crate::openrouter_spend::MODEL_PRICES_MAX
            || self.models.iter().any(|model| {
                model.trim().is_empty() || model.len() > crate::openrouter_spend::MODEL_ID_MAX_LEN
            })
        {
            return Err(PROVIDER_STATUS_MODELS_INVALID);
        }
        Ok(())
    }
}

/// Remaining credit as the provider API reports it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProviderCreditV1 {
    /// Per-key spend limit (`null` when the key is unlimited).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_limit: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_usage: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_limit_remaining: Option<f64>,
    /// Account-level purchased credits and usage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_credits: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_usage: Option<f64>,
    /// `total_credits - total_usage` when both are known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_remaining: Option<f64>,
    pub checked_at: DateTime<Utc>,
}

/// Secret-free summary of the vault's last credential check.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderCredentialCheckV1 {
    pub class: CredentialCheckClass,
    pub detail_code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
    pub checked_at: DateTime<Utc>,
}

/// Stable code of a model the provider refused as unsupported or unavailable
/// (#2735).
pub const PROVIDER_MODEL_UNAVAILABLE_CODE: &str = "model_unavailable";

/// A model the provider refused as unsupported or unavailable (#2735). New
/// launches of it are refused up front with the same code until a later launch
/// of the model gets past startup or the probe window runs out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderModelUnavailableV1 {
    pub model: String,
    /// Always [`PROVIDER_MODEL_UNAVAILABLE_CODE`].
    pub code: String,
    /// The first refusal of the current episode.
    pub first_seen: DateTime<Utc>,
    pub last_seen: DateTime<Utc>,
    /// The refused session that opened the episode.
    pub evidence_session_id: String,
    /// The closed stop reason that session carries.
    pub evidence_stop_reason: String,
}

/// Where an auth-failure episode stands (hub #2957).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderAuthEpisodeStateV1 {
    /// The CLI reads logged out: log in on the host. Admission stays refused.
    ReloginNeeded,
    /// Refused; nothing shows the credential works again. A logged-in reading
    /// taken after the last failure, or `next_probe_at`, re-opens admission.
    AwaitingProbe,
    /// A logged-in reading taken after the last failure ended the refusal;
    /// admission is open. A later success closes the episode.
    ClearedByLogin,
    /// The probe interval passed with no success: admission is open for one
    /// probe launch (a new auth failure refuses again for another interval).
    ProbeAdmitted,
}

/// An open auth-failure episode of one provider (hub #1610 / #2957).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderAuthEpisodeV1 {
    /// The first auth failure after the latest launch that got past startup.
    pub started_at: DateTime<Utc>,
    pub last_failure_at: DateTime<Utc>,
    pub state: ProviderAuthEpisodeStateV1,
    /// When admission re-opens for a probe launch; absent when it needs a
    /// re-login or admission is already open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_probe_at: Option<DateTime<Utc>>,
    /// #8754: a dead Codex refresh token; a `logged_in` reading never re-opens admission while set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token_invalid_at: Option<DateTime<Utc>>,
}

impl ProviderAuthEpisodeV1 {
    /// The episode as the launch history alone shows it at `now`: refused until
    /// [`PROVIDER_AUTH_PROBE_INTERVAL_SECS`] after the last failure, then open.
    #[must_use]
    pub fn from_failures(
        started_at: DateTime<Utc>,
        last_failure_at: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Self {
        let probe_at =
            last_failure_at + chrono::Duration::seconds(PROVIDER_AUTH_PROBE_INTERVAL_SECS);
        let waiting = now < probe_at;
        Self {
            started_at,
            last_failure_at,
            state: if waiting {
                ProviderAuthEpisodeStateV1::AwaitingProbe
            } else {
                ProviderAuthEpisodeStateV1::ProbeAdmitted
            },
            next_probe_at: waiting.then_some(probe_at),
            refresh_token_invalid_at: None,
        }
    }

    /// Whether the episode refuses launches.
    #[must_use]
    pub fn refuses(&self) -> bool {
        matches!(
            self.state,
            ProviderAuthEpisodeStateV1::ReloginNeeded | ProviderAuthEpisodeStateV1::AwaitingProbe
        )
    }

    /// #8754: a dead refresh token ignores the `logged_in` reading the CLI still holds; logged out still re-logins.
    pub fn apply_login(
        &mut self,
        login: &crate::provider_login::ProviderLoginV1,
        now: DateTime<Utc>,
    ) {
        use crate::provider_login::ProviderLoginState;
        if login.state == ProviderLoginState::LoggedOut {
            self.state = ProviderAuthEpisodeStateV1::ReloginNeeded;
            self.next_probe_at = None;
            return;
        }
        let checked_after_failure = login.checked_at.is_some_and(|at| at > self.last_failure_at);
        if login.state != ProviderLoginState::LoggedIn || !checked_after_failure {
            return;
        }
        if self.refresh_token_invalid_at.is_some() {
            return;
        }
        let reopen_at =
            self.last_failure_at + chrono::Duration::seconds(PROVIDER_AUTH_LOGIN_RECHECK_MIN_SECS);
        if now < reopen_at {
            self.state = ProviderAuthEpisodeStateV1::AwaitingProbe;
            self.next_probe_at = Some(reopen_at);
            return;
        }
        self.state = ProviderAuthEpisodeStateV1::ClearedByLogin;
        self.next_probe_at = None;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderFactStateV1 {
    Known,
    Refused,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderModelFactV1 {
    pub state: ProviderFactStateV1,
    pub code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked_at: Option<DateTime<Utc>>,
}

impl ProviderModelFactV1 {
    #[must_use]
    pub fn new(state: ProviderFactStateV1, code: &str) -> Self {
        Self {
            state,
            code: safe_fact_code(code),
            checked_at: None,
        }
    }

    #[must_use]
    pub fn unknown(code: &str) -> Self {
        Self::new(ProviderFactStateV1::Unknown, code)
    }

    #[must_use]
    pub fn at(mut self, checked_at: DateTime<Utc>) -> Self {
        self.checked_at = Some(checked_at);
        self
    }
}

fn safe_fact_code(code: &str) -> String {
    let safe = if matches!(
        code,
        "model_id_not_bedrock"
            | "bedrock_openai_model_id"
            | "bedrock_anthropic_model_id"
            | "model_unavailable"
            | "no_probe_recorded"
            | "identity_not_resolved"
            | "not_checked"
            | "probe_covers_other_model"
            | "model_access_denied"
            | "probe_invoked_ok"
            | "probe_inconclusive"
            | "grant_unreadable"
            | "no_launch_grant"
            | "launch_grant_project_out_of_scope"
            | "launch_grant_revoked"
            | "launch_grant_empty"
            | "grant_covers_model"
            | "grant_excludes_model"
            | "provider_switched_off"
            | "no_check_endpoint"
            | "timeout"
            | "connect_error"
            | "request_failed"
            | "region_missing"
            | "offline_unchecked"
            | "http_401"
            | "http_402"
            | "rate_limited"
            | "server_error"
            | "limit_exhausted"
            | "ok"
            | "malformed_body"
            | "credit_exhausted_body"
            | "unknown_key_body"
            | "unclassified_status"
            | "live_credit_exhausted"
            | "probe_credential_changed"
            | "probe_expired"
            | "probe_region_changed"
            | "launch_grant_paused"
            | "launch_grant_not_executing"
    ) {
        code
    } else {
        "unrecognized"
    };
    safe.to_string()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderModelAvailabilityV1 {
    /// #9267: echoed only when the daemon recognises it as a provider model id.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_model: Option<String>,
    pub identity: ProviderModelFactV1,
    pub access: ProviderModelFactV1,
    pub probe: ProviderModelFactV1,
    pub grant: ProviderModelFactV1,
}

/// One provider's status.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderStatusEntryV1 {
    pub provider: String,
    /// Whether the daemon holds a usable credential; `null` when the daemon
    /// holds none for this provider (the CLI or a local server authenticates).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub configured: Option<bool>,
    /// The credential slot behind this provider, when there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_slot: Option<String>,
    /// `false` when the last remote check timed out or could not connect;
    /// `null` when the daemon makes no remote call for this provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reachable: Option<bool>,
    /// `open`, or `refused` when a launch would be refused up front.
    pub launch_admission: String,
    /// Stable detail code when `launch_admission` is `refused`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal_detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credit: Option<ProviderCreditV1>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_check: Option<ProviderCredentialCheckV1>,
    /// Last credit-exhausted (402-class) failure inside the lookback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_402_at: Option<DateTime<Utc>>,
    /// Last rate-limited (429-class) failure inside the lookback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_429_at: Option<DateTime<Utc>>,
    /// Last auth-rejected (401-class) startup inside the lookback (#1610).
    /// `launch_admission` is `refused` with detail `auth_invalid` from the
    /// first such failure until a later launch of this provider gets past
    /// startup; the credential itself stays operator-owned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_auth_failure_at: Option<DateTime<Utc>>,
    /// The open auth-failure episode (hub #2957), present from its first
    /// failure until a later launch gets past startup. It names its start, its
    /// last failure, whether the provider needs a re-login or is waiting on a
    /// probe, and when the next probe launch is admitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_episode: Option<ProviderAuthEpisodeV1>,
    pub launches_24h: u32,
    pub failed_launches_24h: u32,
    /// `failed_launches_24h / launches_24h`, `null` with no launches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_rate_24h: Option<f64>,
    /// Models the provider refused as unsupported or unavailable (#2735);
    /// `launch_admission` stays `open` for the provider's other models.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models_unavailable: Vec<ProviderModelUnavailableV1>,
    /// CLI login state (#2753) on the `claude`, `codex` and `codex_app_server`
    /// entries: `logged_out` refuses launches up front with
    /// `provider_login_required`; `unknown` never does. Absent on every other
    /// provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login: Option<crate::provider_login::ProviderLoginV1>,
    /// CLI contract canary (#2755) on the `claude`, `codex` and
    /// `codex_app_server` entries: `degraded` means the installed CLI no longer
    /// honours something RSI relies on. Only a degraded Codex custody hook
    /// refuses launches (`codex` entry, `launch_admission: refused`). Absent on
    /// every other provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contract: Option<crate::provider_contract::ProviderContractV1>,
    /// The operator's OpenRouter spend cap (#3154), on the `openrouter` entry:
    /// cap, baseline, spend since arming, remainder and state, so a lead or the
    /// benchmark runner can check it before every run. Absent on every other
    /// provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spend_cap: Option<crate::openrouter_spend::OpenRouterSpendCapV1>,
    /// Prices (per million tokens) of the models the request named, from the
    /// daemon's own OpenRouter model discovery (#3154). A model the catalog
    /// does not list is absent here and named in `model_prices_unknown`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub model_prices: Vec<crate::openrouter_spend::OpenRouterModelPriceV1>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub model_prices_unknown: Vec<String>,
    /// The per-run budget verdict for the request's `run_budget_usd` (#3154),
    /// on the `openrouter` entry: `admitted`, the typed refusal and the run's
    /// spend. Absent when the request named no run budget.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_budget: Option<crate::openrouter_spend::RunBudgetReportV1>,
    /// Backend routes a `harness` launch could resolve to (#1046): the vault
    /// slots with a credential, the Harness OpenRouter HTTP route included, and
    /// a reachable local model. Empty on every other provider. When it is
    /// empty, the `harness` entry reports `launch_admission: refused` with
    /// `refusal_detail: harness_no_backend`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resolvable_routes: Vec<String>,
    // #8770: the requested model as four separate facts, on the bedrock entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_availability: Option<ProviderModelAvailabilityV1>,
}

impl ProviderStatusEntryV1 {
    fn model_identity(&self, model: &str) -> (Option<String>, ProviderModelFactV1) {
        use crate::bedrock_model::{BedrockVendor, bedrock_vendor};
        let code = match bedrock_vendor(model) {
            None => {
                return (
                    None,
                    ProviderModelFactV1::new(ProviderFactStateV1::Refused, "model_id_not_bedrock"),
                );
            }
            Some(BedrockVendor::OpenAi) => "bedrock_openai_model_id",
            Some(BedrockVendor::Anthropic) => "bedrock_anthropic_model_id",
        };
        let withdrawn = self
            .models_unavailable
            .iter()
            .find(|record| record.model == model);
        let Some(record) = withdrawn else {
            return (
                Some(model.to_string()),
                ProviderModelFactV1::new(ProviderFactStateV1::Known, code),
            );
        };
        (
            Some(model.to_string()),
            ProviderModelFactV1::new(ProviderFactStateV1::Refused, &record.code)
                .at(record.last_seen),
        )
    }

    fn model_probe(&self) -> ProviderModelFactV1 {
        let Some(check) = self.credential_check.as_ref() else {
            return ProviderModelFactV1::unknown("no_probe_recorded");
        };
        let completed = check.http_status.is_some()
            && !matches!(check.detail_code.as_str(), "rate_limited" | "server_error");
        let state = if completed {
            ProviderFactStateV1::Known
        } else {
            ProviderFactStateV1::Unknown
        };
        ProviderModelFactV1::new(state, &check.detail_code).at(check.checked_at)
    }

    fn model_access(
        &self,
        model: &str,
        probed_model: &str,
        identity: &ProviderModelFactV1,
    ) -> ProviderModelFactV1 {
        if identity.state != ProviderFactStateV1::Known {
            return ProviderModelFactV1::unknown("identity_not_resolved");
        }
        let Some(check) = self.credential_check.as_ref() else {
            return ProviderModelFactV1::unknown("not_checked");
        };
        // #8770: the probe invokes the default model only.
        if model != probed_model {
            return ProviderModelFactV1::unknown("probe_covers_other_model");
        }
        let (state, code) = match check.detail_code.as_str() {
            "model_access_denied" => (ProviderFactStateV1::Refused, "model_access_denied"),
            "ok" => (ProviderFactStateV1::Known, "probe_invoked_ok"),
            _ => (ProviderFactStateV1::Unknown, "probe_inconclusive"),
        };
        ProviderModelFactV1::new(state, code).at(check.checked_at)
    }

    /// Fold the CLI login reading into an open auth episode and move
    /// `launch_admission` with it (hub #2957): a cleared episode re-opens a
    /// launch the episode alone refused, a re-login-needed one refuses.
    fn apply_login_to_auth_episode(
        &mut self,
        login: &crate::provider_login::ProviderLoginV1,
        now: DateTime<Utc>,
    ) {
        let Some(episode) = self.auth_episode.as_mut() else {
            return;
        };
        episode.apply_login(login, now);
        let auth_refused = self.refusal_detail.as_deref() == Some(PROVIDER_AUTH_INVALID_DETAIL);
        if episode.refuses() && self.launch_admission == "open" {
            self.launch_admission = "refused".to_string();
            self.refusal_detail = Some(PROVIDER_AUTH_INVALID_DETAIL.to_string());
        } else if !episode.refuses() && auth_refused {
            self.launch_admission = "open".to_string();
            self.refusal_detail = None;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentGetProviderStatusResultV1 {
    pub generated_at: DateTime<Utc>,
    pub cache_ttl_secs: u64,
    /// At most `PROVIDER_STATUS_NAMES.len()` entries.
    pub providers: Vec<ProviderStatusEntryV1>,
    /// #4069: hub plus registered satellites, using the last health poll;
    /// no peer RPC is made while serving this read. Older servers omit it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plan_windows: Vec<ProviderHostPlanWindowsV1>,
    /// Issue #1407: the operator provider profile in force. Under `aws_only`
    /// every provider but `claude` and `bedrock` (Claude on a Bedrock Claude
    /// model) reports `launch_admission: refused` with
    /// `refusal_detail: provider_profile_refused`.
    #[serde(default)]
    pub provider_profile: crate::provider_profile::ProviderProfile,
}

/// Bounds on the secret-free plan-window projection, per host.
pub const PROVIDER_PLAN_MAX_SNAPSHOTS: usize = PROVIDER_STATUS_NAMES.len();
pub const PROVIDER_PLAN_MAX_WINDOWS: usize = 8;
pub const PROVIDER_PLAN_STALE_SECS: i64 = 300;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderPlanWindowsStateV1 {
    Available,
    Stale,
    /// The host has not reported any observations (or cannot be reached).
    Unavailable,
    /// An older satellite's health does not implement plan-window reporting.
    Unsupported,
}

/// Account-level observations belong to their host; they are never summed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderHostPlanWindowsV1 {
    pub host: String,
    /// Absent for the hub; stable identity even if satellite labels collide.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_id: Option<uuid::Uuid>,
    /// When the hub received satellite health; absent for its own readings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub received_at: Option<DateTime<Utc>>,
    pub state: ProviderPlanWindowsStateV1,
    pub snapshots: Vec<crate::rpc::ProviderRateLimitSnapshot>,
}

fn plan_text_valid(text: &str) -> bool {
    !text.is_empty() && text.len() <= 64 && text.bytes().all(|byte| byte.is_ascii_graphic())
}

/// Bound provider-owned text and row counts before publishing health.
#[must_use]
pub fn bounded_plan_windows(
    mut snapshots: Vec<crate::rpc::ProviderRateLimitSnapshot>,
) -> Vec<crate::rpc::ProviderRateLimitSnapshot> {
    snapshots.truncate(PROVIDER_PLAN_MAX_SNAPSHOTS);
    for snapshot in &mut snapshots {
        for text in [
            &mut snapshot.status,
            &mut snapshot.rate_limit_type,
            &mut snapshot.overage_status,
            &mut snapshot.stale_reason,
        ] {
            if text.as_deref().is_some_and(|text| !plan_text_valid(text)) {
                *text = None;
            }
        }
        snapshot.windows.retain(|window| {
            plan_text_valid(&window.window_key)
                && window.utilization.is_finite()
                && window.utilization >= 0.0
        });
        snapshot.windows.truncate(PROVIDER_PLAN_MAX_WINDOWS);
    }
    snapshots
}

/// Validate incoming satellite health with the same bounds as its publisher.
#[must_use]
pub fn plan_windows_valid(snapshots: &[crate::rpc::ProviderRateLimitSnapshot]) -> bool {
    snapshots.len() <= PROVIDER_PLAN_MAX_SNAPSHOTS
        && snapshots.iter().all(|snapshot| {
            [
                &snapshot.status,
                &snapshot.rate_limit_type,
                &snapshot.overage_status,
                &snapshot.stale_reason,
            ]
            .into_iter()
            .flatten()
            .all(|text| plan_text_valid(text))
                && snapshot.windows.len() <= PROVIDER_PLAN_MAX_WINDOWS
                && snapshot.windows.iter().all(|window| {
                    plan_text_valid(&window.window_key)
                        && window.utilization.is_finite()
                        && window.utilization >= 0.0
                })
        })
}

impl ProviderHostPlanWindowsV1 {
    /// Apply the request's provider filter and derive freshness from the
    /// remaining observations. Transport/compatibility states stay explicit.
    pub fn apply_filter(&mut self, provider: Option<&str>, now: DateTime<Utc>) {
        self.snapshots.retain(|snapshot| {
            provider.is_none_or(|provider| {
                let wanted = match provider {
                    "codex_app_server" => Some(crate::types::SessionProvider::Codex),
                    _ => crate::types::SessionProvider::parse_name(provider),
                };
                wanted == Some(snapshot.provider)
            })
        });
        if matches!(self.state, ProviderPlanWindowsStateV1::Available) {
            self.state = if self.snapshots.is_empty() {
                ProviderPlanWindowsStateV1::Unavailable
            } else if self.snapshots.iter().any(|snapshot| {
                snapshot.is_stale()
                    || (now - snapshot.observed_at).num_seconds() > PROVIDER_PLAN_STALE_SECS
            }) {
                ProviderPlanWindowsStateV1::Stale
            } else {
                ProviderPlanWindowsStateV1::Available
            };
        }
    }
}

/// The status-entry name of a canonical `SessionProvider` spelling.
fn provider_status_name(session_provider: &str) -> Option<&'static str> {
    Some(match session_provider {
        "Claude" => "claude",
        "Codex" => "codex",
        "Pioneer" => "pioneer",
        "OpenRouter" => "openrouter",
        "Bedrock" => "bedrock",
        "Local" => "local",
        "Antigravity" => "antigravity",
        "CodexAppServer" => "codex_app_server",
        "Harness" => "harness",
        _ => return None,
    })
}

impl AgentGetProviderStatusResultV1 {
    // #8770: reads recorded facts only (the probe model is the vault's); no provider call.
    pub fn apply_model_availability(
        &mut self,
        model: &str,
        probed_model: &str,
        grant: ProviderModelFactV1,
    ) {
        let Some(entry) = self
            .providers
            .iter_mut()
            .find(|entry| entry.provider == "bedrock")
        else {
            return;
        };
        let (resolved_model, identity) = entry.model_identity(model);
        let access = entry.model_access(model, probed_model, &identity);
        entry.model_availability = Some(ProviderModelAvailabilityV1 {
            // #9267: only an id the daemon recognises is echoed back; `identity` names why others were refused.
            model: resolved_model.clone().unwrap_or_default(),
            resolved_model,
            probe: entry.model_probe(),
            identity,
            access,
            grant,
        });
    }

    /// Attach the CLI contract canary state (#2755) to the entries that have
    /// one, each `(checked provider name, contract)`. The `codex` entry reports
    /// `launch_admission: refused` with the custody reason as `refusal_detail`
    /// when `refuse_untrusted_custody_hook` is on and the canary found the
    /// custody hook untrusted, unless something already refuses it.
    pub fn apply_provider_contract(
        &mut self,
        contracts: impl IntoIterator<Item = (String, crate::provider_contract::ProviderContractV1)>,
        refuse_untrusted_custody_hook: bool,
    ) {
        let contracts: Vec<_> = contracts.into_iter().collect();
        for entry in &mut self.providers {
            let Some(checked) =
                crate::provider_contract::contract_provider_for_status_name(&entry.provider)
            else {
                continue;
            };
            let Some((_, contract)) = contracts.iter().find(|(name, _)| name == checked) else {
                continue;
            };
            if entry.provider == "codex"
                && refuse_untrusted_custody_hook
                && contract.custody_failed()
                && entry.launch_admission == "open"
            {
                entry.launch_admission = "refused".to_string();
                entry.refusal_detail = contract.reason.clone();
            }
            entry.contract = Some(contract.clone());
        }
    }

    /// Attach the CLI login state (#2753) to the entries that have one, each
    /// `(probed provider name, login)`. A logged-out provider reports
    /// `launch_admission: refused` with `refusal_detail: login_required`
    /// unless something already refuses it; `unknown` changes nothing.
    pub fn apply_provider_login(
        &mut self,
        logins: impl IntoIterator<Item = (String, crate::provider_login::ProviderLoginV1)>,
    ) {
        let logins: Vec<_> = logins.into_iter().collect();
        let now = self.generated_at;
        for entry in &mut self.providers {
            let Some(probed) =
                crate::provider_login::login_provider_for_status_name(&entry.provider)
            else {
                continue;
            };
            let Some((_, login)) = logins.iter().find(|(name, _)| name == probed) else {
                continue;
            };
            entry.apply_login_to_auth_episode(login, now);
            if login.state == crate::provider_login::ProviderLoginState::LoggedOut
                && entry.launch_admission == "open"
            {
                entry.launch_admission = "refused".to_string();
                entry.refusal_detail =
                    Some(crate::provider_login::PROVIDER_LOGIN_REQUIRED_CODE.to_string());
            }
            entry.login = Some(login.clone());
        }
    }

    /// Attach the unavailable models, each `(canonical SessionProvider
    /// spelling, record)`, to the provider they belong to.
    pub fn apply_models_unavailable(
        &mut self,
        models: impl IntoIterator<Item = (String, ProviderModelUnavailableV1)>,
    ) {
        for (provider, record) in models {
            let Some(name) = provider_status_name(&provider) else {
                continue;
            };
            if let Some(entry) = self
                .providers
                .iter_mut()
                .find(|entry| entry.provider == name)
            {
                entry.models_unavailable.push(record);
            }
        }
    }

    /// Attach the OpenRouter spend ceiling (#3154) and the discovered prices of
    /// the models the request named to the `openrouter` entry, if the report
    /// has one. An armed cap that cannot be judged (stale probe) or that is
    /// reached reads `launch_admission: refused` with the typed code as
    /// `refusal_detail`, unless something already refuses it, so a lead that
    /// only reads `launch_admission` stops too.
    pub fn apply_openrouter_spend(
        &mut self,
        cap: crate::openrouter_spend::OpenRouterSpendCapV1,
        prices: Vec<crate::openrouter_spend::OpenRouterModelPriceV1>,
        unknown: Vec<String>,
        run_budget: Option<crate::openrouter_spend::RunBudgetReportV1>,
    ) {
        let Some(entry) = self
            .providers
            .iter_mut()
            .find(|entry| entry.provider == "openrouter")
        else {
            return;
        };
        if entry.launch_admission == "open"
            && let Err(refusal) = crate::openrouter_spend::launch_verdict(&cap)
        {
            entry.launch_admission = "refused".to_string();
            entry.refusal_detail = Some(refusal.code.to_string());
        }
        entry.spend_cap = Some(cap);
        entry.model_prices = prices;
        entry.model_prices_unknown = unknown;
        entry.run_budget = run_budget;
    }

    /// #8701: every provider the operator switched off reads `launch_admission: refused`, detail `provider_switched_off`.
    pub fn apply_provider_switches(&mut self, off: &[crate::types::SessionProvider]) {
        for provider in off {
            let Some(name) = provider_status_name(&format!("{provider:?}")) else {
                continue;
            };
            for entry in self
                .providers
                .iter_mut()
                .filter(|entry| entry.provider == name)
            {
                entry.launch_admission = "refused".to_string();
                entry.refusal_detail =
                    Some(crate::provider_launch_switch::PROVIDER_SWITCHED_OFF.to_string());
            }
        }
    }

    /// Record `profile` and mark every provider it refuses as refused up
    /// front. `all` changes nothing.
    pub fn apply_provider_profile(&mut self, profile: crate::provider_profile::ProviderProfile) {
        self.provider_profile = profile;
        if profile == crate::provider_profile::ProviderProfile::All {
            return;
        }
        for entry in &mut self.providers {
            if !matches!(entry.provider.as_str(), "claude" | "bedrock") {
                entry.launch_admission = "refused".to_string();
                entry.refusal_detail =
                    Some(crate::provider_profile::PROVIDER_PROFILE_REFUSED.to_string());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aws_only_marks_every_provider_but_claude_and_bedrock_refused() {
        let entry = |provider: &str| ProviderStatusEntryV1 {
            provider: provider.to_string(),
            configured: None,
            credential_slot: None,
            reachable: None,
            launch_admission: "open".to_string(),
            refusal_detail: None,
            credit: None,
            credential_check: None,
            last_402_at: None,
            last_429_at: None,
            last_auth_failure_at: None,
            auth_episode: None,
            launches_24h: 0,
            failed_launches_24h: 0,
            failure_rate_24h: None,
            models_unavailable: Vec::new(),
            login: None,
            contract: None,
            spend_cap: None,
            model_prices: Vec::new(),
            model_prices_unknown: Vec::new(),
            run_budget: None,
            resolvable_routes: Vec::new(),
            model_availability: None,
        };
        let mut report = AgentGetProviderStatusResultV1 {
            generated_at: Utc::now(),
            cache_ttl_secs: 60,
            providers: PROVIDER_STATUS_NAMES
                .iter()
                .map(|name| entry(name))
                .collect(),
            plan_windows: Vec::new(),
            provider_profile: crate::provider_profile::ProviderProfile::All,
        };
        let unchanged = report.clone();
        report.apply_provider_profile(crate::provider_profile::ProviderProfile::All);
        assert_eq!(report, unchanged, "`all` changes nothing");

        report.apply_provider_profile(crate::provider_profile::ProviderProfile::AwsOnly);
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["provider_profile"], "aws_only");
        for status in &report.providers {
            if matches!(status.provider.as_str(), "claude" | "bedrock") {
                assert_eq!(status.launch_admission, "open", "{}", status.provider);
            } else {
                assert_eq!(status.launch_admission, "refused", "{}", status.provider);
                assert_eq!(
                    status.refusal_detail.as_deref(),
                    Some(crate::provider_profile::PROVIDER_PROFILE_REFUSED)
                );
            }
        }

        let mut switched = unchanged.clone();
        switched.apply_provider_switches(&[]);
        assert_eq!(switched, unchanged, "every provider on changes nothing");
        switched.apply_provider_switches(&[crate::types::SessionProvider::Codex]);
        for status in &switched.providers {
            if status.provider == "codex" {
                assert_eq!(status.launch_admission, "refused");
                assert_eq!(
                    status.refusal_detail.as_deref(),
                    Some(crate::provider_launch_switch::PROVIDER_SWITCHED_OFF)
                );
            } else {
                assert_eq!(status.launch_admission, "open", "{}", status.provider);
            }
        }
    }

    #[test]
    fn unavailable_models_attach_to_their_provider_and_leave_it_open() {
        let entry = |provider: &str| ProviderStatusEntryV1 {
            provider: provider.to_string(),
            configured: None,
            credential_slot: None,
            reachable: None,
            launch_admission: "open".to_string(),
            refusal_detail: None,
            credit: None,
            credential_check: None,
            last_402_at: None,
            last_429_at: None,
            last_auth_failure_at: None,
            auth_episode: None,
            launches_24h: 0,
            failed_launches_24h: 0,
            failure_rate_24h: None,
            models_unavailable: Vec::new(),
            login: None,
            contract: None,
            spend_cap: None,
            model_prices: Vec::new(),
            model_prices_unknown: Vec::new(),
            run_budget: None,
            resolvable_routes: Vec::new(),
            model_availability: None,
        };
        let mut report = AgentGetProviderStatusResultV1 {
            generated_at: Utc::now(),
            cache_ttl_secs: 60,
            providers: vec![entry("claude"), entry("codex")],
            plan_windows: Vec::new(),
            provider_profile: crate::provider_profile::ProviderProfile::All,
        };
        let at = Utc::now();
        report.apply_models_unavailable([(
            "Codex".to_string(),
            ProviderModelUnavailableV1 {
                model: "gpt-6.1-sol".into(),
                code: PROVIDER_MODEL_UNAVAILABLE_CODE.into(),
                first_seen: at,
                last_seen: at,
                evidence_session_id: "s".into(),
                evidence_stop_reason: "provider_error:model_unavailable:gpt-6.1-sol".into(),
            },
        )]);
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(
            json["providers"][1]["models_unavailable"][0]["model"],
            "gpt-6.1-sol"
        );
        assert_eq!(
            json["providers"][1]["models_unavailable"][0]["code"],
            "model_unavailable"
        );
        assert_eq!(json["providers"][1]["launch_admission"], "open");
        assert!(json["providers"][0].get("models_unavailable").is_none());
    }

    #[test]
    fn login_attaches_to_cli_entries_and_only_logged_out_refuses() {
        use crate::provider_login::{
            PROVIDER_LOGIN_REQUIRED_CODE, ProviderLoginMethod, ProviderLoginState, ProviderLoginV1,
        };
        let entry = |provider: &str| ProviderStatusEntryV1 {
            provider: provider.to_string(),
            configured: None,
            credential_slot: None,
            reachable: None,
            launch_admission: "open".to_string(),
            refusal_detail: None,
            credit: None,
            credential_check: None,
            last_402_at: None,
            last_429_at: None,
            last_auth_failure_at: None,
            auth_episode: None,
            launches_24h: 0,
            failed_launches_24h: 0,
            failure_rate_24h: None,
            models_unavailable: Vec::new(),
            login: None,
            contract: None,
            spend_cap: None,
            model_prices: Vec::new(),
            model_prices_unknown: Vec::new(),
            run_budget: None,
            resolvable_routes: Vec::new(),
            model_availability: None,
        };
        let mut report = AgentGetProviderStatusResultV1 {
            generated_at: Utc::now(),
            cache_ttl_secs: 60,
            providers: vec![
                entry("claude"),
                entry("codex"),
                entry("codex_app_server"),
                entry("openrouter"),
            ],
            plan_windows: Vec::new(),
            provider_profile: crate::provider_profile::ProviderProfile::All,
        };
        let at = Utc::now();
        let login = |state| ProviderLoginV1 {
            state,
            method: ProviderLoginMethod::None,
            checked_at: Some(at),
            hosts: Vec::new(),
        };
        report.apply_provider_login([
            ("claude".to_string(), login(ProviderLoginState::Unknown)),
            ("codex".to_string(), login(ProviderLoginState::LoggedOut)),
        ]);
        let json = serde_json::to_value(&report).unwrap();
        // `unknown` is reported and fails open.
        assert_eq!(json["providers"][0]["login"]["state"], "unknown");
        assert_eq!(json["providers"][0]["launch_admission"], "open");
        // `logged_out` refuses, and the app-server shares the Codex login.
        for index in [1, 2] {
            assert_eq!(json["providers"][index]["login"]["state"], "logged_out");
            assert_eq!(json["providers"][index]["launch_admission"], "refused");
            assert_eq!(
                json["providers"][index]["refusal_detail"],
                PROVIDER_LOGIN_REQUIRED_CODE
            );
        }
        assert!(json["providers"][3].get("login").is_none());
        assert_eq!(json["providers"][3]["launch_admission"], "open");
    }

    #[test]
    fn contract_attaches_to_cli_entries_and_only_a_custody_failure_refuses_codex() {
        use crate::provider_contract::{
            ProviderContractState, ProviderContractV1, REASON_CODEX_HANDSHAKE_FAILED,
            REASON_CODEX_HOOK_UNTRUSTED,
        };
        let entry = |provider: &str| ProviderStatusEntryV1 {
            provider: provider.to_string(),
            configured: None,
            credential_slot: None,
            reachable: None,
            launch_admission: "open".to_string(),
            refusal_detail: None,
            credit: None,
            credential_check: None,
            last_402_at: None,
            last_429_at: None,
            last_auth_failure_at: None,
            auth_episode: None,
            launches_24h: 0,
            failed_launches_24h: 0,
            failure_rate_24h: None,
            models_unavailable: Vec::new(),
            login: None,
            contract: None,
            spend_cap: None,
            model_prices: Vec::new(),
            model_prices_unknown: Vec::new(),
            run_budget: None,
            resolvable_routes: Vec::new(),
            model_availability: None,
        };
        let report = || AgentGetProviderStatusResultV1 {
            generated_at: Utc::now(),
            cache_ttl_secs: 60,
            providers: vec![
                entry("claude"),
                entry("codex"),
                entry("codex_app_server"),
                entry("openrouter"),
            ],
            plan_windows: Vec::new(),
            provider_profile: crate::provider_profile::ProviderProfile::All,
        };
        let degraded = |reason: &str| ProviderContractV1 {
            contract_state: ProviderContractState::Degraded,
            reason: Some(reason.to_string()),
            cli_version: Some("codex-cli 9.9.9".into()),
            detail: None,
            checked_at: Some(Utc::now()),
            catalog: None,
        };
        let mut custody = report();
        custody.apply_provider_contract(
            [
                ("claude".to_string(), ProviderContractV1::default()),
                ("codex".to_string(), degraded(REASON_CODEX_HOOK_UNTRUSTED)),
            ],
            true,
        );
        let json = serde_json::to_value(&custody).unwrap();
        assert_eq!(
            json["providers"][0]["contract"]["contract_state"],
            "unchecked"
        );
        assert_eq!(json["providers"][0]["launch_admission"], "open");
        assert_eq!(
            json["providers"][1]["contract"]["contract_state"],
            "degraded"
        );
        assert_eq!(json["providers"][1]["launch_admission"], "refused");
        assert_eq!(
            json["providers"][1]["refusal_detail"],
            REASON_CODEX_HOOK_UNTRUSTED
        );
        // The app-server has no custody hook: it reports the state, never refuses.
        assert_eq!(
            json["providers"][2]["contract"]["contract_state"],
            "degraded"
        );
        assert_eq!(json["providers"][2]["launch_admission"], "open");
        assert!(json["providers"][3].get("contract").is_none());

        // The refusal setting off, or a non-custody reason, leaves admission open.
        for (reason, refuse) in [
            (REASON_CODEX_HOOK_UNTRUSTED, false),
            (REASON_CODEX_HANDSHAKE_FAILED, true),
        ] {
            let mut open = report();
            open.apply_provider_contract([("codex".to_string(), degraded(reason))], refuse);
            let json = serde_json::to_value(&open).unwrap();
            assert_eq!(json["providers"][1]["contract"]["reason"], reason);
            assert_eq!(json["providers"][1]["launch_admission"], "open");
        }
    }

    #[test]
    fn request_rejects_unknown_fields_and_names() {
        assert!(
            serde_json::from_value::<AgentGetProviderStatusRequestV1>(
                serde_json::json!({"caller": "x"})
            )
            .is_err()
        );
        let ok: AgentGetProviderStatusRequestV1 =
            serde_json::from_value(serde_json::json!({"provider": "openrouter"})).unwrap();
        assert_eq!(ok.validate(), Ok(()));
        let bad = AgentGetProviderStatusRequestV1 {
            provider: Some("nope".into()),
            ..Default::default()
        };
        assert_eq!(bad.validate(), Err(PROVIDER_STATUS_UNKNOWN_PROVIDER));
        // #3154: a price read names models and needs the openrouter provider.
        let priced =
            |provider: Option<&str>, models: Vec<String>| AgentGetProviderStatusRequestV1 {
                provider: provider.map(str::to_string),
                models,
                ..Default::default()
            };
        let one = vec!["deepseek/deepseek-v4.1-flash".to_string()];
        assert_eq!(priced(Some("openrouter"), one.clone()).validate(), Ok(()));
        assert_eq!(
            priced(None, one.clone()).validate(),
            Err(PROVIDER_STATUS_MODELS_NEED_OPENROUTER)
        );
        assert_eq!(
            priced(Some("claude"), one).validate(),
            Err(PROVIDER_STATUS_MODELS_NEED_OPENROUTER)
        );
        assert_eq!(
            priced(Some("openrouter"), vec![String::new()]).validate(),
            Err(PROVIDER_STATUS_MODELS_INVALID)
        );
        assert_eq!(
            priced(Some("openrouter"), vec!["m".to_string(); 33]).validate(),
            Err(PROVIDER_STATUS_MODELS_INVALID)
        );
        assert_eq!(
            AgentGetProviderStatusRequestV1::default().validate(),
            Ok(())
        );
        // #3154: a run budget needs the openrouter provider and a positive,
        // finite figure; sessions need a budget.
        let run = |provider: Option<&str>, budget: Option<f64>, sessions: usize| {
            AgentGetProviderStatusRequestV1 {
                provider: provider.map(str::to_string),
                run_budget_usd: budget,
                run_sessions: vec![uuid::Uuid::nil(); sessions],
                ..Default::default()
            }
        };
        assert_eq!(run(Some("openrouter"), Some(2.5), 3).validate(), Ok(()));
        assert_eq!(
            run(None, Some(2.5), 0).validate(),
            Err(PROVIDER_STATUS_RUN_BUDGET_NEEDS_OPENROUTER)
        );
        assert_eq!(
            run(Some("openrouter"), None, 1).validate(),
            Err(PROVIDER_STATUS_RUN_BUDGET_NEEDS_OPENROUTER)
        );
        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert_eq!(
                run(Some("openrouter"), Some(bad), 0).validate(),
                Err(PROVIDER_STATUS_RUN_BUDGET_INVALID)
            );
        }
        assert_eq!(
            run(Some("openrouter"), Some(1.0), 257).validate(),
            Err(PROVIDER_STATUS_RUN_BUDGET_INVALID)
        );
    }
    fn auth_entry(episode: Option<ProviderAuthEpisodeV1>) -> ProviderStatusEntryV1 {
        let refused = episode.as_ref().is_some_and(ProviderAuthEpisodeV1::refuses);
        ProviderStatusEntryV1 {
            provider: "codex".to_string(),
            configured: None,
            credential_slot: None,
            reachable: None,
            launch_admission: if refused { "refused" } else { "open" }.to_string(),
            refusal_detail: refused.then(|| PROVIDER_AUTH_INVALID_DETAIL.to_string()),
            credit: None,
            credential_check: None,
            last_402_at: None,
            last_429_at: None,
            last_auth_failure_at: episode.as_ref().map(|e| e.last_failure_at),
            auth_episode: episode,
            launches_24h: 0,
            failed_launches_24h: 0,
            failure_rate_24h: None,
            models_unavailable: Vec::new(),
            login: None,
            contract: None,
            spend_cap: None,
            model_prices: Vec::new(),
            model_prices_unknown: Vec::new(),
            run_budget: None,
            resolvable_routes: Vec::new(),
            model_availability: None,
        }
    }

    /// #1046: `resolvable_routes` is additive, so an entry from an older
    /// daemon (no field) still decodes and an empty list is never emitted,
    /// which keeps older readers of a newer daemon's report decoding.
    #[test]
    fn resolvable_routes_is_additive_on_the_wire() {
        let mut entry = auth_entry(None);
        let empty = serde_json::to_value(&entry).unwrap();
        assert!(empty.get("resolvable_routes").is_none());
        let decoded: ProviderStatusEntryV1 = serde_json::from_value(empty).unwrap();
        assert!(decoded.resolvable_routes.is_empty());

        entry.resolvable_routes = vec!["openrouter".to_string()];
        let value = serde_json::to_value(&entry).unwrap();
        assert_eq!(
            value["resolvable_routes"],
            serde_json::json!(["openrouter"])
        );
        let decoded: ProviderStatusEntryV1 = serde_json::from_value(value).unwrap();
        assert_eq!(decoded.resolvable_routes, vec!["openrouter".to_string()]);
    }

    fn codex_login(
        state: crate::provider_login::ProviderLoginState,
        checked_at: Option<DateTime<Utc>>,
    ) -> crate::provider_login::ProviderLoginV1 {
        crate::provider_login::ProviderLoginV1 {
            state,
            checked_at,
            ..Default::default()
        }
    }

    #[test]
    fn auth_episode_from_failures_refuses_until_the_probe_interval_passes() {
        let now = Utc::now();
        let last = now - chrono::Duration::minutes(10);
        let early = ProviderAuthEpisodeV1::from_failures(last, last, now);
        assert_eq!(early.state, ProviderAuthEpisodeStateV1::AwaitingProbe);
        assert_eq!(
            early.next_probe_at,
            Some(last + chrono::Duration::seconds(PROVIDER_AUTH_PROBE_INTERVAL_SECS))
        );
        let old = now - chrono::Duration::seconds(PROVIDER_AUTH_PROBE_INTERVAL_SECS + 1);
        let late = ProviderAuthEpisodeV1::from_failures(old, old, now);
        assert_eq!(late.state, ProviderAuthEpisodeStateV1::ProbeAdmitted);
        assert_eq!((late.refuses(), late.next_probe_at), (false, None));
    }

    #[test]
    fn a_logged_in_check_after_the_last_failure_reopens_admission() {
        use crate::provider_login::ProviderLoginState::LoggedIn;
        let now = Utc::now();
        let failed = now - chrono::Duration::minutes(30);
        let episode = ProviderAuthEpisodeV1::from_failures(failed, failed, now);
        let mut entry = auth_entry(Some(episode));
        assert_eq!(entry.launch_admission, "refused");
        let mut report = AgentGetProviderStatusResultV1 {
            generated_at: now,
            cache_ttl_secs: 60,
            providers: vec![entry.clone()],
            plan_windows: Vec::new(),
            provider_profile: crate::provider_profile::ProviderProfile::All,
        };
        let checked = now - chrono::Duration::minutes(1);
        report.apply_provider_login([("codex".to_string(), codex_login(LoggedIn, Some(checked)))]);
        entry = report.providers.remove(0);
        assert_eq!(entry.launch_admission, "open");
        assert_eq!(entry.refusal_detail, None);
        let episode = entry.auth_episode.unwrap();
        assert_eq!(episode.state, ProviderAuthEpisodeStateV1::ClearedByLogin);
        assert_eq!(episode.last_failure_at, failed);
    }

    #[test]
    fn a_login_check_older_than_the_failure_or_a_logged_out_one_keeps_it_refused() {
        use crate::provider_login::ProviderLoginState::{LoggedIn, LoggedOut, Unknown};
        let now = Utc::now();
        let failed = now - chrono::Duration::minutes(30);
        for (login, state) in [
            // Checked before the failure: no evidence the credential changed.
            (
                codex_login(LoggedIn, Some(failed - chrono::Duration::minutes(1))),
                ProviderAuthEpisodeStateV1::AwaitingProbe,
            ),
            (
                codex_login(LoggedIn, None),
                ProviderAuthEpisodeStateV1::AwaitingProbe,
            ),
            (
                codex_login(Unknown, Some(now)),
                ProviderAuthEpisodeStateV1::AwaitingProbe,
            ),
            // Logged out: re-login, and no timed probe either.
            (
                codex_login(LoggedOut, Some(now)),
                ProviderAuthEpisodeStateV1::ReloginNeeded,
            ),
        ] {
            let episode = ProviderAuthEpisodeV1::from_failures(failed, failed, now);
            let mut report = AgentGetProviderStatusResultV1 {
                generated_at: now,
                cache_ttl_secs: 60,
                providers: vec![auth_entry(Some(episode))],
                plan_windows: Vec::new(),
                provider_profile: crate::provider_profile::ProviderProfile::All,
            };
            report.apply_provider_login([("codex".to_string(), login)]);
            let entry = &report.providers[0];
            assert_eq!(entry.launch_admission, "refused", "{state:?}");
            assert_eq!(entry.refusal_detail.as_deref(), Some("auth_invalid"));
            let episode = entry.auth_episode.as_ref().unwrap();
            assert_eq!(episode.state, state);
            assert_eq!(
                episode.next_probe_at.is_some(),
                state == ProviderAuthEpisodeStateV1::AwaitingProbe
            );
        }
    }

    #[test]
    fn a_just_failed_launch_waits_the_recheck_gap_before_a_login_check_reopens() {
        use crate::provider_login::ProviderLoginState::LoggedIn;
        let now = Utc::now();
        let failed = now - chrono::Duration::seconds(30);
        let mut episode = ProviderAuthEpisodeV1::from_failures(failed, failed, now);
        episode.apply_login(&codex_login(LoggedIn, Some(now)), now);
        assert!(episode.refuses());
        assert_eq!(
            episode.next_probe_at,
            Some(failed + chrono::Duration::seconds(PROVIDER_AUTH_LOGIN_RECHECK_MIN_SECS))
        );
    }

    /// #8754: a CLI still reading `logged_in` with the refused token never re-opens admission.
    #[test]
    fn a_logged_in_reading_does_not_reopen_a_dead_refresh_token_episode() {
        use crate::provider_login::ProviderLoginState::LoggedIn;
        use chrono::TimeZone;
        let now = Utc.with_ymd_and_hms(2026, 11, 15, 12, 0, 0).unwrap();
        let failed = Utc.with_ymd_and_hms(2026, 11, 15, 11, 30, 0).unwrap();
        let mut episode = ProviderAuthEpisodeV1::from_failures(failed, failed, now);
        episode.refresh_token_invalid_at = Some(failed);
        let mut report = AgentGetProviderStatusResultV1 {
            generated_at: now,
            cache_ttl_secs: 60,
            providers: vec![auth_entry(Some(episode.clone()))],
            plan_windows: Vec::new(),
            provider_profile: crate::provider_profile::ProviderProfile::All,
        };
        report.apply_provider_login([("codex".to_string(), codex_login(LoggedIn, Some(now)))]);
        let entry = &report.providers[0];
        assert_eq!(entry.launch_admission, "refused");
        assert_eq!(entry.refusal_detail.as_deref(), Some("auth_invalid"));
        let episode = entry.auth_episode.as_ref().unwrap();
        assert_eq!(episode.state, ProviderAuthEpisodeStateV1::AwaitingProbe);
        assert_eq!(episode.refresh_token_invalid_at, Some(failed));
        let probe_at = failed + chrono::Duration::seconds(PROVIDER_AUTH_PROBE_INTERVAL_SECS);
        let mut episode = ProviderAuthEpisodeV1::from_failures(failed, failed, probe_at);
        episode.refresh_token_invalid_at = Some(failed);
        episode.apply_login(&codex_login(LoggedIn, Some(probe_at)), probe_at);
        assert_eq!(episode.state, ProviderAuthEpisodeStateV1::ProbeAdmitted);
        assert!(!episode.refuses());
        let plain = serde_json::to_value(ProviderAuthEpisodeV1::from_failures(failed, failed, now))
            .unwrap();
        assert!(
            !plain
                .as_object()
                .unwrap()
                .contains_key("refresh_token_invalid_at")
        );
    }

    #[test]
    fn a_logged_out_login_turns_an_admitted_probe_back_into_a_relogin() {
        use crate::provider_login::ProviderLoginState::LoggedOut;
        let now = Utc::now();
        let failed = now - chrono::Duration::hours(2);
        let episode = ProviderAuthEpisodeV1::from_failures(failed, failed, now);
        assert_eq!(episode.state, ProviderAuthEpisodeStateV1::ProbeAdmitted);
        let mut report = AgentGetProviderStatusResultV1 {
            generated_at: now,
            cache_ttl_secs: 60,
            providers: vec![auth_entry(Some(episode))],
            plan_windows: Vec::new(),
            provider_profile: crate::provider_profile::ProviderProfile::All,
        };
        report.apply_provider_login([("codex".to_string(), codex_login(LoggedOut, Some(now)))]);
        let entry = &report.providers[0];
        assert_eq!(entry.launch_admission, "refused");
        assert_eq!(entry.refusal_detail.as_deref(), Some("auth_invalid"));
        assert_eq!(
            entry.auth_episode.as_ref().unwrap().state,
            ProviderAuthEpisodeStateV1::ReloginNeeded
        );
    }

    const PROBED: &str = "global.openai.gpt-5.6-sol";
    const OTHER: &str = "us.anthropic.claude-opus-5-5-v1:0";

    fn bedrock_report(
        check: Option<(&str, Option<u16>)>,
        unavailable: &[&str],
    ) -> AgentGetProviderStatusResultV1 {
        let mut entry = serde_json::json!({
            "provider": "bedrock",
            "launch_admission": "open",
            "launches_24h": 0,
            "failed_launches_24h": 0,
            "models_unavailable": unavailable.iter().map(|model| serde_json::json!({
                "model": model,
                "code": PROVIDER_MODEL_UNAVAILABLE_CODE,
                "first_seen": "2026-12-15T00:00:00Z",
                "last_seen": "2026-12-15T00:00:00Z",
                "evidence_session_id": "s",
                "evidence_stop_reason": "r",
            })).collect::<Vec<_>>(),
        });
        if let Some((detail, status)) = check {
            entry["credential_check"] = serde_json::json!({
                "class": "unknown",
                "detail_code": detail,
                "http_status": status,
                "checked_at": "2026-12-15T01:00:00Z",
            });
        }
        serde_json::from_value(serde_json::json!({
            "generated_at": "2026-12-15T02:00:00Z",
            "cache_ttl_secs": 60,
            "providers": [entry],
        }))
        .unwrap()
    }

    fn availability(
        mut report: AgentGetProviderStatusResultV1,
        model: &str,
        grant: ProviderModelFactV1,
    ) -> ProviderModelAvailabilityV1 {
        report.apply_model_availability(model, PROBED, grant);
        report.providers[0].model_availability.clone().unwrap()
    }

    fn covered() -> ProviderModelFactV1 {
        ProviderModelFactV1::new(ProviderFactStateV1::Known, "grant_covers_model")
    }

    #[test]
    fn model_fact_codes_are_a_fixed_allowlist_9175() {
        for code in ["123456789012", "deadbeef", "future_provider_text"] {
            assert_eq!(ProviderModelFactV1::unknown(code).code, "unrecognized");
        }
        assert_eq!(
            ProviderModelFactV1::unknown("probe_expired").code,
            "probe_expired"
        );
    }

    #[test]
    fn a_wrong_model_id_is_an_identity_refusal_8770() {
        let report = bedrock_report(Some(("ok", Some(200))), &[]);
        let wrong = availability(report, "not-a-bedrock-model", covered());
        assert_eq!(wrong.identity.state, ProviderFactStateV1::Refused);
        assert_eq!(wrong.identity.code, "model_id_not_bedrock");
        assert_eq!(wrong.resolved_model, None);
        assert_eq!(wrong.access.state, ProviderFactStateV1::Unknown);
        assert_eq!(wrong.probe.state, ProviderFactStateV1::Known);
        assert_eq!(wrong.grant.state, ProviderFactStateV1::Known);
    }

    #[test]
    fn an_unrecognised_model_id_is_never_echoed_9267() {
        let report = bedrock_report(Some(("ok", Some(200))), &[]);
        let string = "postgres://admin:hunter2@db:5432/prod 123456789012";
        let wrong = availability(report, string, covered());
        assert_eq!(wrong.model, "");
        assert_eq!(wrong.resolved_model, None);
        assert_eq!(wrong.identity.code, "model_id_not_bedrock");
        let report = bedrock_report(Some(("ok", Some(200))), &[]);
        assert_eq!(availability(report, PROBED, covered()).model, PROBED);
    }

    #[test]
    fn a_probe_denial_on_the_probed_model_is_an_access_refusal_8770() {
        let report = bedrock_report(Some(("model_access_denied", Some(401))), &[]);
        let denied = availability(report, PROBED, covered());
        assert_eq!(denied.resolved_model.as_deref(), Some(PROBED));
        assert_eq!(denied.identity.state, ProviderFactStateV1::Known);
        assert_eq!(denied.access.state, ProviderFactStateV1::Refused);
        assert_eq!(denied.access.code, "model_access_denied");
        assert_eq!(denied.probe.state, ProviderFactStateV1::Known);
        assert_eq!(denied.probe.code, "model_access_denied");
        assert!(denied.probe.checked_at.is_some());
        assert_eq!(denied.grant, covered());
    }

    #[test]
    fn a_denial_of_the_probed_model_says_nothing_of_another_model_8770() {
        let report = bedrock_report(Some(("model_access_denied", Some(401))), &[]);
        let other = availability(report, OTHER, covered());
        assert_eq!(other.identity.state, ProviderFactStateV1::Known);
        assert_eq!(other.access.state, ProviderFactStateV1::Unknown);
        assert_eq!(other.access.code, "probe_covers_other_model");
    }

    #[test]
    fn a_failed_probe_is_unknown_and_never_available_8770() {
        for detail in ["timeout", "connect_error", "region_missing", "rate_limited"] {
            let report = bedrock_report(Some((detail, None)), &[]);
            let failed = availability(report, PROBED, covered());
            assert_eq!(failed.probe.state, ProviderFactStateV1::Unknown, "{detail}");
            assert_eq!(failed.probe.code, detail);
            assert_eq!(
                failed.access.state,
                ProviderFactStateV1::Unknown,
                "{detail}"
            );
            assert_eq!(
                failed.identity.state,
                ProviderFactStateV1::Known,
                "{detail}"
            );
        }
        let never = availability(bedrock_report(None, &[]), PROBED, covered());
        assert_eq!(never.probe.state, ProviderFactStateV1::Unknown);
        assert_eq!(never.probe.code, "no_probe_recorded");
        assert_eq!(never.probe.checked_at, None);
        assert_eq!(never.access.state, ProviderFactStateV1::Unknown);
    }

    #[test]
    fn a_launch_grant_gap_is_a_grant_refusal_alone_8770() {
        let refused =
            ProviderModelFactV1::new(ProviderFactStateV1::Refused, "grant_excludes_model");
        let report = bedrock_report(Some(("ok", Some(200))), &[]);
        let ungranted = availability(report, PROBED, refused.clone());
        assert_eq!(ungranted.grant, refused);
        assert_eq!(ungranted.identity.state, ProviderFactStateV1::Known);
        assert_eq!(ungranted.access.state, ProviderFactStateV1::Known);
        assert_eq!(ungranted.access.code, "probe_invoked_ok");
        assert_eq!(ungranted.probe.state, ProviderFactStateV1::Known);
    }

    #[test]
    fn a_model_the_provider_withdrew_is_an_identity_refusal_8770() {
        let report = bedrock_report(Some(("ok", Some(200))), &[OTHER]);
        let gone = availability(report, OTHER, covered());
        assert_eq!(gone.identity.state, ProviderFactStateV1::Refused);
        assert_eq!(gone.identity.code, PROVIDER_MODEL_UNAVAILABLE_CODE);
        assert_eq!(gone.access.state, ProviderFactStateV1::Unknown);
    }

    #[test]
    fn no_model_leaves_the_answer_as_it_was_8770() {
        let report = bedrock_report(Some(("ok", Some(200))), &[]);
        let value = serde_json::to_value(&report).unwrap();
        assert!(value["providers"][0].get("model_availability").is_none());
        let request: AgentGetProviderStatusRequestV1 =
            serde_json::from_value(serde_json::json!({"provider": "bedrock"})).unwrap();
        assert_eq!(request.validate(), Ok(()));
        assert_eq!(request.model, None);
        assert_eq!(
            serde_json::to_value(&request).unwrap(),
            serde_json::json!({"provider": "bedrock"})
        );
    }

    #[test]
    fn a_model_needs_bedrock_and_a_printable_bounded_id_8770() {
        let ask = |provider: Option<&str>, model: &str| AgentGetProviderStatusRequestV1 {
            provider: provider.map(str::to_string),
            model: Some(model.to_string()),
            ..Default::default()
        };
        assert_eq!(ask(Some("bedrock"), PROBED).validate(), Ok(()));
        assert_eq!(
            ask(None, PROBED).validate(),
            Err(PROVIDER_STATUS_MODEL_NEEDS_BEDROCK)
        );
        assert_eq!(
            ask(Some("openrouter"), PROBED).validate(),
            Err(PROVIDER_STATUS_MODEL_NEEDS_BEDROCK)
        );
        let long = "m".repeat(129);
        for bad in ["", "has space", "line\nbreak", long.as_str()] {
            assert_eq!(
                ask(Some("bedrock"), bad).validate(),
                Err(PROVIDER_STATUS_MODEL_INVALID),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn provider_text_with_a_secret_never_reaches_the_answer_8770() {
        let secret = "AKIAIOSFODNN7EXAMPLE/wJalrXUtnFEMI-K7MDENG";
        let report = bedrock_report(Some((&format!("denied: {secret}"), Some(401))), &[]);
        let leaked = availability(report, PROBED, covered());
        let wire = serde_json::to_string(&leaked).unwrap();
        assert!(!wire.contains(secret), "{wire}");
        assert_eq!(leaked.probe.code, "unrecognized");
        assert_eq!(leaked.access.state, ProviderFactStateV1::Unknown);
    }
}
