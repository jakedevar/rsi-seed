//! Per-provider default models, effort-level maps and error-class names the
//! store reads (moved down from `codex`, `claude`, `openrouter` and `pioneer`,
//! which re-export them so callers keep their paths).

pub use rsi_common::provider_resources::{
    CODEX_USAGE_LIMIT_STOP_REASON, PROVIDER_USAGE_LIMIT_STOP_REASON, is_usage_limit_stop_reason,
};
pub const CODEX_TOOL_HISTORY_ERROR_CLASS: &str = "codex_resume_tool_history_invalid";
/// Closed stop reason for a provider startup that the provider rejected as
/// unauthorized (an invalidated or missing credential, HTTP 401). The credential
/// stays operator-owned; this only names the failure class (#1610).
pub const PROVIDER_AUTH_INVALID_STOP_REASON: &str = "provider_error:provider_auth_invalid";

/// #8754: closed stop reason of a Codex refresh token the CLI could not refresh; an auth-invalid subtype.
pub const PROVIDER_REFRESH_TOKEN_INVALID_STOP_REASON: &str =
    "provider_error:provider_auth_invalid:refresh_token";

/// #8754: whether a stop reason is the dead-refresh-token subtype of the auth-invalid class.
#[must_use]
pub fn is_refresh_token_invalid_stop_reason(reason: &str) -> bool {
    reason.starts_with(PROVIDER_REFRESH_TOKEN_INVALID_STOP_REASON)
}

/// Closed stop reason for a provider startup that failed because the provider
/// CLI is not logged in on the host (#2753): the fix is the host-side login
/// (`claude auth login`, `codex login`), not a credential rotation. Distinct
/// from [`PROVIDER_AUTH_INVALID_STOP_REASON`], a credential the provider
/// rejected.
pub const PROVIDER_LOGIN_REQUIRED_STOP_REASON: &str = "provider_error:provider_login_required";
/// Closed stop reason for a provider startup the provider refused for an
/// account billing fault (Claude `system/api_retry` `billing_error`, #2753).
pub const PROVIDER_BILLING_ERROR_STOP_REASON: &str = "provider_error:provider_billing_error";
/// #8786: stop reason of an Antigravity launch whose model and effort agy refused; a rerun fails the same way.
pub const AGY_INVALID_MODEL_SELECTION_STOP_REASON: &str =
    "provider_error:agy_invalid_model_selection";

/// Whether a Claude error text is the CLI's usage-limit refusal (#6860): `You've
/// hit your weekly limit · resets Nov 16, 5am (America/Los_Angeles)`, the session
/// and five-hour forms, and the older `Claude AI usage limit reached|<epoch>`.
/// Callers gate on an error result: a successful turn that only mentions a limit
/// is never typed by this.
pub fn is_claude_usage_limit_text(text: &str) -> bool {
    let lower = text.to_ascii_lowercase().replace('\u{2019}', "'");
    let lower = lower.trim_start();
    (lower.starts_with("you've hit your") && lower.contains("limit"))
        || lower.contains("claude ai usage limit reached")
}

/// The typed class of a provider authentication or account failure (#2753).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderAuthClass {
    /// The CLI holds no login (or an expired one): the host must log in.
    LoginRequired,
    /// The provider rejected a credential (HTTP 401, revoked token, org or
    /// account policy).
    AuthInvalid,
    /// The account has a billing fault.
    Billing,
}

impl ProviderAuthClass {
    /// The closed stop reason this class carries.
    #[must_use]
    pub const fn stop_reason(self) -> &'static str {
        match self {
            Self::LoginRequired => PROVIDER_LOGIN_REQUIRED_STOP_REASON,
            Self::AuthInvalid => PROVIDER_AUTH_INVALID_STOP_REASON,
            Self::Billing => PROVIDER_BILLING_ERROR_STOP_REASON,
        }
    }
}

/// Whether a provider's terminal diagnostic text says the CLI holds no login:
/// Claude `Not logged in · Please run /login`, the documented `Login expired ·
/// Please run /login`, and the Codex `Missing bearer or basic authentication`
/// a logged-out `codex exec` ends on (#2753).
pub fn is_provider_login_required_text(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "not logged in",
        "please run /login",
        "login expired",
        "missing bearer or basic authentication",
        "provider_login_required",
    ]
    .iter()
    .any(|term| lower.contains(term))
}

/// Whether a provider's terminal diagnostic text reports a rejected credential
/// (HTTP 401 / invalidated token) rather than a missing login.
fn is_provider_auth_invalid_text(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    ["unauthorized (401)", "status 401", "401 unauthorized"]
        .iter()
        .any(|term| lower.contains(term))
        || lower.contains("invalidated oauth token")
        || lower.contains("provider_auth_invalid")
        || is_codex_refresh_token_invalid_text(&lower)
}

/// #8754: whether a Codex diagnostic reports a credential the CLI could not refresh; a bare 401 is not.
#[must_use]
pub fn is_codex_refresh_token_invalid_text(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "refresh token has expired",
        "refresh token was already used",
        "refresh token was revoked",
        "access token could not be refreshed. please log out",
        "authentication session could not be refreshed",
    ]
    .iter()
    .any(|term| lower.contains(term))
}

/// Classify authentication text: a missing login wins over the 401 it often
/// rides on (a logged-out Codex reports `status 401 ... Missing bearer`).
pub fn classify_provider_auth_text(text: &str) -> Option<ProviderAuthClass> {
    if is_provider_login_required_text(text) {
        Some(ProviderAuthClass::LoginRequired)
    } else if is_provider_auth_invalid_text(text) {
        Some(ProviderAuthClass::AuthInvalid)
    } else {
        None
    }
}

/// Classify the `error` of a Claude `system/api_retry` event (#2753).
pub fn classify_api_retry_error(error: &str) -> Option<ProviderAuthClass> {
    match error.trim().to_ascii_lowercase().as_str() {
        "authentication_failed" => Some(ProviderAuthClass::LoginRequired),
        "oauth_org_not_allowed" | "account_on_hold" => Some(ProviderAuthClass::AuthInvalid),
        "billing_error" => Some(ProviderAuthClass::Billing),
        _ => None,
    }
}

/// Whether a provider's terminal diagnostic text reports an authentication
/// failure (a rejected credential or a missing login) rather than a task or
/// quota error.
pub fn is_provider_auth_failure_text(text: &str) -> bool {
    is_provider_login_required_text(text) || is_provider_auth_invalid_text(text)
}

/// Closed stop reason of a launch whose API call was answered by a network
/// challenge page (a Cloudflare `Attention Required!` 403) instead of the
/// provider: no credential was judged, the host's route is blocked (#1014).
pub const PROVIDER_NETWORK_BLOCK_STOP_REASON: &str = "provider_error:provider_network_block";
/// Closed stop reason of a launch the provider refused with HTTP 429 (#1014).
pub const PROVIDER_RATE_LIMITED_STOP_REASON: &str = "provider_error:provider_rate_limited";

/// The typed class of a Claude CLI `API Error: <status> ...` result (#1014).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaudeApiErrorClass {
    /// 401/403 `Failed to authenticate`: the credential was rejected.
    Auth,
    /// A Cloudflare challenge page answered the call.
    NetworkBlock,
    /// 402: credit or billing.
    Credit,
    /// 429.
    RateLimit,
}

impl ClaudeApiErrorClass {
    /// The closed stop reason this class carries.
    #[must_use]
    pub const fn stop_reason(self) -> &'static str {
        match self {
            Self::Auth => PROVIDER_AUTH_INVALID_STOP_REASON,
            Self::NetworkBlock => PROVIDER_NETWORK_BLOCK_STOP_REASON,
            Self::Credit => PROVIDER_BILLING_ERROR_STOP_REASON,
            Self::RateLimit => PROVIDER_RATE_LIMITED_STOP_REASON,
        }
    }
}

/// Classify the text of a Claude error result such as `Failed to authenticate.
/// API Error: 403 Attention Required! | Cloudflare` (#1014). A Cloudflare page
/// wins over the 403 it rides on; callers gate on an error result.
pub fn classify_claude_api_error_text(text: &str) -> Option<ClaudeApiErrorClass> {
    let lower = text.to_ascii_lowercase();
    if lower.contains("attention required") || lower.contains("cloudflare") {
        return Some(ClaudeApiErrorClass::NetworkBlock);
    }
    let status = lower
        .split_once("api error:")
        .map(|(_, rest)| rest.trim_start())
        .and_then(|rest| rest.get(..3));
    match status {
        Some("401" | "403") => Some(ClaudeApiErrorClass::Auth),
        Some("402") => Some(ClaudeApiErrorClass::Credit),
        Some("429") => Some(ClaudeApiErrorClass::RateLimit),
        _ if lower.contains("failed to authenticate") => Some(ClaudeApiErrorClass::Auth),
        _ => None,
    }
}

/// The closed stop reason of a Claude error result: the auth class (a missing
/// login, a rejected credential) first, then the `API Error: <status>` class
/// (#1014; a 403 Cloudflare page, 401, 402, 429).
pub fn typed_claude_error_stop_reason(text: &str) -> Option<&'static str> {
    classify_provider_auth_text(text)
        .map(ProviderAuthClass::stop_reason)
        .or_else(|| classify_claude_api_error_text(text).map(ClaudeApiErrorClass::stop_reason))
}

/// Stable code of a launch refused because the provider withdrew the model
/// (#2735): the typed `model_unavailable` class.
pub const MODEL_UNAVAILABLE_CODE: &str = "model_unavailable";

/// Prefix of the closed stop reason a session carries when the provider refused
/// its model as unsupported or unavailable; the model name follows (possibly
/// empty when the provider text named none, then `sessions.model` is the
/// model). Retry and capacity consumers match on it exactly.
pub const MODEL_UNAVAILABLE_STOP_REASON_PREFIX: &str = "provider_error:model_unavailable:";

/// The older, bare Claude Code stop reason for `unrecognized_model` (#1484).
/// The model is the session's own `model`.
pub const CLAUDE_MODEL_UNRECOGNIZED_STOP_REASON: &str = "provider_model_unrecognized";

/// Closed stop reason of a Claude CLI run that stopped at its `--max-budget-usd`
/// cap (#2762): the result's `subtype` is `error_max_budget_usd` and its
/// `terminal_reason` `budget_exhausted` (both read from Claude Code 2.1.301's
/// result schema; the session is not retried, a retry would spend again).
pub const CLAUDE_BUDGET_EXCEEDED_STOP_REASON: &str = "provider_budget_exceeded";

/// Closed stop reason of a Harness session the OpenRouter spend ceiling ended
/// at a model call (#3154). Not retried automatically: a retry would spend
/// again past the line the operator set.
pub const OPENROUTER_SPEND_CAP_STOP_REASON: &str =
    rsi_common::openrouter_spend::SPEND_CAP_REACHED_CODE;

/// How long a model stays unavailable after its last refusal when no later
/// launch of it got past startup: after this one probe launch is admitted
/// again, so a restored model heals without an operator.
pub const MODEL_UNAVAILABLE_TTL_SECS: i64 = 6 * 60 * 60;

/// Longest model name a stop reason carries.
const MODEL_UNAVAILABLE_MAX_MODEL_CHARS: usize = 128;

/// Detect a provider refusal that names the selected model as unsupported or
/// unavailable (the Codex 400 `The '<model>' model is not supported when using
/// Codex with a ChatGPT account`, an OpenAI `model_not_found`). Returns the
/// model the text names, empty when it names none. Auth, quota and capacity
/// text never match.
pub fn model_unavailable_in_text(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    if is_provider_auth_failure_text(&lower) {
        return None;
    }
    let supported = "model is not supported when using";
    if let Some(at) = lower.find(supported) {
        return Some(quoted_token_before(&text[..at]).unwrap_or_default());
    }
    for marker in [
        "model_not_found",
        "does not exist or you do not have access",
    ] {
        if lower.contains(marker) {
            let named = lower
                .find("the model ")
                .and_then(|at| quoted_token_after(&text[at + "the model ".len()..]));
            return Some(named.unwrap_or_default());
        }
    }
    None
}

fn is_quote(c: char) -> bool {
    matches!(c, '\'' | '"' | '`')
}

/// The quoted token that ends `text` (ignoring trailing spaces), if any.
fn quoted_token_before(text: &str) -> Option<String> {
    let text = text.trim_end();
    let close = text.chars().last().filter(|c| is_quote(*c))?;
    let body = &text[..text.len() - close.len_utf8()];
    let open = body.rfind(close)?;
    clean_model_token(&body[open + close.len_utf8()..])
}

/// The quoted token that starts `text`, if any.
fn quoted_token_after(text: &str) -> Option<String> {
    let open = text.chars().next().filter(|c| is_quote(*c))?;
    let body = &text[open.len_utf8()..];
    let close = body.find(open)?;
    clean_model_token(&body[..close])
}

fn clean_model_token(token: &str) -> Option<String> {
    let token = token.trim().trim_matches('\\');
    let valid = !token.is_empty()
        && token.chars().count() <= MODEL_UNAVAILABLE_MAX_MODEL_CHARS
        && token.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':' | '/' | '[' | ']')
        });
    valid.then(|| token.to_string())
}

/// The closed stop reason for a refused model.
pub fn model_unavailable_stop_reason(model: &str) -> String {
    let model = clean_model_token(model).unwrap_or_default();
    format!("{MODEL_UNAVAILABLE_STOP_REASON_PREFIX}{model}")
}

/// Whether a stop reason is the typed `model_unavailable` class; the inner
/// option is the model the reason names (`None` when it names none, then the
/// session's own model applies).
pub fn model_unavailable_stop_reason_model(reason: &str) -> Option<Option<String>> {
    if reason == CLAUDE_MODEL_UNRECOGNIZED_STOP_REASON {
        return Some(None);
    }
    let model = reason.strip_prefix(MODEL_UNAVAILABLE_STOP_REASON_PREFIX)?;
    Some(Some(model.trim().to_string()).filter(|model| !model.is_empty()))
}

/// Stop-reason prefix of a Harness turn whose one request kept failing with a
/// server-side error (5xx, overloaded, cut stream) through the loop's retries
/// and bounded outage window (#6333); the safe detail code follows, as in
/// `provider_error:request_persistently_failing:stream_server_error`. The
/// failure may be the provider's or that request's content: either way the
/// session is retry-eligible (the heal resumes it, the manager's watch can
/// relaunch it), unlike the closed `provider_error:*` identities for auth,
/// quota and policy. The transcript's `provider_error` event carries the
/// request diagnostics.
pub const PERSISTENT_REQUEST_FAILURE_STOP_REASON_PREFIX: &str =
    "provider_error:request_persistently_failing:";

/// Stop-reason prefix of a Harness turn a non-server-side provider failure
/// ended (#6334): `provider_error:harness:<class>:<detail>` with the harness's
/// closed `error_class` and `detail_code`. Only `rate_limited` is retry-eligible
/// ([`HARNESS_RATE_LIMITED_STOP_REASON_PREFIX`]); credit, auth, context and
/// rejected-request endings are permanent for the request and stay fatal.
pub const HARNESS_PROVIDER_STOP_REASON_PREFIX: &str = "provider_error:harness:";

/// The retry-eligible slice of [`HARNESS_PROVIDER_STOP_REASON_PREFIX`]: a 429
/// the loop's retry budget could not outwait; a later resume sees a fresh window.
pub const HARNESS_RATE_LIMITED_STOP_REASON_PREFIX: &str = "provider_error:harness:rate_limited:";

/// Whether a session `stop_reason` reports a transient provider capacity
/// failure (model "at capacity", HTTP 503, overloaded, service unavailable)
/// rather than an auth, invalid-model, quota or task error (#1930). Matches
/// the bounded `provider_error:<provider>:<detail>` text and never the closed
/// identities (`codex_usage_limit`, `provider_auth_invalid`, ...).
pub fn is_provider_capacity_stop_reason(reason: &str) -> bool {
    if reason.starts_with(PERSISTENT_REQUEST_FAILURE_STOP_REASON_PREFIX)
        || reason.starts_with(HARNESS_RATE_LIMITED_STOP_REASON_PREFIX)
    {
        return true;
    }
    let lower = reason.to_ascii_lowercase();
    let Some(detail) = lower.strip_prefix("provider_error:") else {
        return false;
    };
    if is_provider_auth_failure_text(detail)
        || [
            "usage_limit",
            "usage limit",
            "quota",
            "credit",
            "invalid model",
            "invalid_model",
            "model not found",
            "does not exist",
            "unsupported model",
        ]
        .iter()
        .any(|term| detail.contains(term))
    {
        return false;
    }
    [
        "at capacity",
        "(503)",
        " 503",
        "503 ",
        "service unavailable",
        "overloaded",
    ]
    .iter()
    .any(|term| detail.contains(term))
}

pub use rsi_common::launch_choice::{claude_effort_level, codex_reasoning_effort};

/// The Claude CLI's live effort ladder for a model id or alias: what its
/// `initialize` reply listed in `supportedEffortLevels`, or `None` when no
/// probe described the model. The daemon owns the probe and its cache
/// (`rsid::claude::model_discovery`), so it installs this source at start
/// ([`install_claude_effort_ladder_source`]); the store cannot depend on it.
pub type ClaudeEffortLadderSource = fn(&str) -> Option<Vec<String>>;

static CLAUDE_EFFORT_LADDER_SOURCE: std::sync::OnceLock<ClaudeEffortLadderSource> =
    std::sync::OnceLock::new();

/// #289: install the daemon's live Claude ladder lookup once per process. A
/// second install is ignored; a process that installs none (a test, a tool)
/// keeps the compiled `low..max` list.
pub fn install_claude_effort_ladder_source(source: ClaudeEffortLadderSource) {
    let _ = CLAUDE_EFFORT_LADDER_SOURCE.set(source);
}

/// The installed live ladder for `model`, or `None` (no source, or the model
/// is undescribed).
pub fn live_claude_effort_ladder(model: &str) -> Option<Vec<String>> {
    let source = CLAUDE_EFFORT_LADDER_SOURCE.get()?;
    source(model)
}

pub use rsi_common::launch_choice::claude_effort_valid;

pub const OPENROUTER_DEFAULT_MODEL: &str = "openai/gpt-5.2";

pub const PIONEER_DEFAULT_MODEL: &str = "claude-sonnet-5";

pub const PIONEER_RETIRED_AUTO_MODEL: &str = "pioneer/auto";

#[must_use]
pub fn pioneer_launch_model(model: Option<&str>) -> &str {
    match model {
        None | Some(PIONEER_RETIRED_AUTO_MODEL) => PIONEER_DEFAULT_MODEL,
        Some(model) => model,
    }
}

pub use rsi_common::launch_choice::uses_adaptive_thinking;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderErrorKind {
    /// #8185: credit or quota exhausted (402-class).
    Credit,
    RateLimit,
    /// #1610: the provider rejected the credential (401-class).
    Auth,
    /// #2753: the provider CLI holds no login, so the host must log in; a 401-class failure that opens no auth episode.
    Login,
}

pub fn classify_stop_reason(reason: &str) -> Option<ProviderErrorKind> {
    let lower = reason.to_ascii_lowercase();
    if !lower.starts_with("provider_error:") {
        return None;
    }
    let has = |terms: &[&str]| terms.iter().any(|term| lower.contains(term));
    if is_provider_login_required_text(&lower) {
        Some(ProviderErrorKind::Login)
    } else if is_provider_auth_failure_text(&lower) {
        Some(ProviderErrorKind::Auth)
    } else if has(&[
        "credit_exhausted",
        "billing_error",
        "402",
        "payment required",
        "insufficient",
        "usage limit",
        "usage_limit",
        "out of credits",
    ]) {
        Some(ProviderErrorKind::Credit)
    } else if has(&["rate_limited", "429", "rate limit", "too many requests"]) {
        Some(ProviderErrorKind::RateLimit)
    } else {
        None
    }
}

#[cfg(test)]
mod model_unavailable_tests {
    use super::*;

    #[test]
    fn the_codex_chatgpt_account_refusal_classifies_as_model_unavailable_naming_the_model() {
        // The shapes the Codex CLI reports: the bare message, and the JSON body
        // it is wrapped in (double quotes arrive escaped).
        for text in [
            "The 'gpt-6.1-sol' model is not supported when using Codex with a ChatGPT account.",
            "{\"type\":\"error\",\"status\":400,\"error\":{\"type\":\"invalid_request_error\",\"message\":\"The 'gpt-6-astra' model is not supported when using Codex with a ChatGPT account.\"}}",
            "The \\\"gpt-6-astra\\\" model is not supported when using Codex with a ChatGPT account.",
        ] {
            let model = model_unavailable_in_text(text).expect(text);
            assert!(
                model == "gpt-6.1-sol" || model == "gpt-6-astra",
                "{text} -> {model}"
            );
        }
        assert_eq!(
            model_unavailable_stop_reason("gpt-6.1-sol"),
            "provider_error:model_unavailable:gpt-6.1-sol"
        );
        assert_eq!(
            model_unavailable_stop_reason_model("provider_error:model_unavailable:gpt-6.1-sol"),
            Some(Some("gpt-6.1-sol".to_string()))
        );
        // A text that names no model still classifies; the session's model applies.
        assert_eq!(
            model_unavailable_in_text("This model is not supported when using Codex"),
            Some(String::new())
        );
        assert_eq!(
            model_unavailable_stop_reason_model("provider_error:model_unavailable:"),
            Some(None)
        );
        assert_eq!(
            model_unavailable_stop_reason_model(CLAUDE_MODEL_UNRECOGNIZED_STOP_REASON),
            Some(None)
        );
    }

    #[test]
    fn auth_quota_and_capacity_text_is_not_model_unavailable() {
        for text in [
            "unexpected status 401 Unauthorized: Incorrect API key",
            "unexpected status 429 Too Many Requests",
            "Selected model is at capacity. Please try a different model.",
            "You've hit your usage limit.",
            "invalid model",
        ] {
            assert_eq!(model_unavailable_in_text(text), None, "{text}");
        }
        for reason in [
            "provider_error:codex_usage_limit",
            "provider_error:provider_auth_invalid",
            "provider_error:unclassified",
            "provider_error:codex:invalid model",
        ] {
            assert_eq!(
                model_unavailable_stop_reason_model(reason),
                None,
                "{reason}"
            );
        }
    }
}

#[cfg(test)]
mod refresh_token_tests {
    use super::*;

    /// #8754: the Codex refresh-token texts are a rejected credential, so a launch ending on one opens an auth episode.
    #[test]
    fn codex_dead_refresh_token_texts_classify_as_a_rejected_credential() {
        for text in [
            "Your access token could not be refreshed because your refresh token has expired. Please log out and sign in again.",
            "Your access token could not be refreshed because your refresh token was already used. Please log out and sign in again.",
            "Your access token could not be refreshed because your refresh token was revoked. Please log out and sign in again.",
            "Your access token could not be refreshed. Please log out and sign in again.",
            "Your authentication session could not be refreshed automatically. Please log out and sign in again.",
        ] {
            assert!(is_codex_refresh_token_invalid_text(text), "{text}");
            assert_eq!(
                classify_provider_auth_text(text),
                Some(ProviderAuthClass::AuthInvalid),
                "{text}"
            );
            assert!(is_provider_auth_failure_text(text), "{text}");
            assert!(!is_provider_capacity_stop_reason(&format!(
                "provider_error:codex:{text}"
            )));
        }
    }

    /// #8754: a bare 401 or the other-account form never names a dead refresh token.
    #[test]
    fn generic_401_and_other_diagnostics_are_not_a_dead_refresh_token() {
        for text in [
            "unexpected status 401 Unauthorized: Incorrect API key",
            "status 401 Improved configuration propagation",
            "Your access token could not be refreshed because you have since logged out or signed in to another account. Please sign in again.",
            "stream error: connection reset by peer",
            "",
        ] {
            assert!(!is_codex_refresh_token_invalid_text(text), "{text}");
        }
        assert_eq!(
            classify_provider_auth_text("stream error: connection reset by peer"),
            None
        );
    }

    #[test]
    fn the_dead_refresh_token_subtype_is_an_auth_invalid_stop_reason() {
        assert!(is_refresh_token_invalid_stop_reason(
            PROVIDER_REFRESH_TOKEN_INVALID_STOP_REASON
        ));
        assert!(is_refresh_token_invalid_stop_reason(
            "provider_error:provider_auth_invalid:refresh_token:expired"
        ));
        assert!(!is_refresh_token_invalid_stop_reason(
            PROVIDER_AUTH_INVALID_STOP_REASON
        ));
        assert!(!is_refresh_token_invalid_stop_reason(
            PROVIDER_LOGIN_REQUIRED_STOP_REASON
        ));
        assert!(
            classify_provider_auth_text(PROVIDER_REFRESH_TOKEN_INVALID_STOP_REASON)
                .is_some_and(|class| class == ProviderAuthClass::AuthInvalid)
        );
    }
}
