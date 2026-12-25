//! OpenRouter Codex custom-provider and model-discovery primitives.

use futures::StreamExt;
use reqwest::{Client, StatusCode, Url};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::time::Duration;
use tokio::process::Command;

pub const OPENROUTER_API_BASE_URL: &str = "https://openrouter.ai/api/v1";
pub const OPENROUTER_PROVIDER_ID: &str = "openrouter";
pub const OPENROUTER_PROVIDER_NAME: &str = "OpenRouter";
pub const OPENROUTER_ENV: &str = "OPEN_ROUTER";
pub const OPENROUTER_MODELS_URL: &str = "https://openrouter.ai/api/v1/models";
pub const OPENROUTER_PICKER_MAX_MODELS: usize = 100;
/// Routers and meta models (#7276) the picker lists first, apart from
/// [`OPENROUTER_PICKER_MAX_MODELS`]; a bound so a catalog full of them cannot
/// take over the picker.
pub const OPENROUTER_PICKER_MAX_ROUTERS: usize = 32;
/// Label prefix of a router in the picker, so they read as one group.
pub const OPENROUTER_ROUTER_LABEL_PREFIX: &str = "Router: ";

/// Model id sent on the OpenRouter wire. Explicit `openrouter/` is a routing
/// prefix in front of a `vendor/model` pair; every non-empty `vendor/model`
/// pair remains on OpenRouter. OpenRouter's own routers are themselves
/// `openrouter/<name>` (`openrouter/auto`, #7276) and keep that whole id.
pub fn harness_model_id(model: &str) -> Option<&str> {
    let vendor_model = |id: &str| {
        id.split_once('/')
            .is_some_and(|(vendor, name)| !vendor.is_empty() && !name.is_empty())
    };
    match model.strip_prefix("openrouter/") {
        Some(rest) if vendor_model(rest) => Some(rest),
        _ => vendor_model(model).then_some(model),
    }
}
static CATALOG_TOOL_SUPPORT: std::sync::OnceLock<std::sync::RwLock<HashMap<String, bool>>> =
    std::sync::OnceLock::new();
#[cfg(any(test, feature = "test-seam"))]
static TEST_CATALOG_TOOL_SUPPORT: std::sync::OnceLock<std::sync::RwLock<HashMap<String, bool>>> =
    std::sync::OnceLock::new();

/// `None` means discovery has not observed this model; unknown models may try
/// the Harness route and receive their normal upstream error.
pub fn catalog_tool_support(model: &str) -> Option<bool> {
    #[cfg(any(test, feature = "test-seam"))]
    if let Some(supported) = TEST_CATALOG_TOOL_SUPPORT
        .get()
        .and_then(|cache| cache.read().ok()?.get(model).copied())
    {
        return Some(supported);
    }
    CATALOG_TOOL_SUPPORT.get()?.read().ok()?.get(model).copied()
}

#[cfg(any(test, feature = "test-seam"))]
pub fn record_test_catalog_tool_support(model: &str, supported: bool) {
    TEST_CATALOG_TOOL_SUPPORT
        .get_or_init(|| std::sync::RwLock::new(HashMap::new()))
        .write()
        .unwrap()
        .insert(model.to_owned(), supported);
}
static CATALOG_CONTEXT_LENGTH: std::sync::OnceLock<std::sync::RwLock<HashMap<String, u64>>> =
    std::sync::OnceLock::new();
#[cfg(any(test, feature = "test-seam"))]
static TEST_CATALOG_CONTEXT_LENGTH: std::sync::OnceLock<std::sync::RwLock<HashMap<String, u64>>> =
    std::sync::OnceLock::new();

/// The `context_length` OpenRouter's last model catalog reported for exactly
/// `model` (an optional `openrouter/` routing prefix is ignored), in tokens
/// (#6150). `None` means no catalog fetch has observed the model, so the
/// caller falls back to its static table.
pub fn catalog_context_length(model: &str) -> Option<u64> {
    let model = model.trim();
    let model = harness_model_id(model).unwrap_or(model);
    #[cfg(any(test, feature = "test-seam"))]
    if let Some(tokens) = TEST_CATALOG_CONTEXT_LENGTH
        .get()
        .and_then(|cache| cache.read().ok()?.get(model).copied())
    {
        return Some(tokens);
    }
    CATALOG_CONTEXT_LENGTH
        .get()?
        .read()
        .ok()?
        .get(model)
        .copied()
}

#[cfg(any(test, feature = "test-seam"))]
pub fn record_test_catalog_context_length(model: &str, tokens: u64) {
    TEST_CATALOG_CONTEXT_LENGTH
        .get_or_init(|| std::sync::RwLock::new(HashMap::new()))
        .write()
        .unwrap()
        .insert(model.to_owned(), tokens);
}
const CATALOG_MAX_BYTES: usize = 8 * 1024 * 1024;
const CATALOG_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const CATALOG_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, thiserror::Error)]
pub enum OpenRouterError {
    #[error(
        "OpenRouter credential is not configured; set it in the RSI key vault (SetProviderCredential) or export {OPENROUTER_ENV}"
    )]
    MissingCredential,
    #[error("OpenRouter catalog HTTP client could not be configured")]
    ClientConfiguration,
    #[error("OpenRouter catalog request timed out")]
    RequestTimeout,
    #[error("OpenRouter catalog request could not connect")]
    RequestConnect,
    #[error("OpenRouter catalog request failed")]
    RequestFailed,
    #[error("OpenRouter catalog request returned HTTP {0}")]
    HttpStatus(StatusCode),
    #[error("OpenRouter catalog exceeded the {CATALOG_MAX_BYTES}-byte limit")]
    CatalogTooLarge,
    #[error("OpenRouter catalog response is malformed")]
    MalformedCatalog,
    #[error("OpenRouter catalog has no usable text and tool-capable models")]
    EmptyCatalog,
}

/// Resolves the credential through the key vault (vault entry, then — unless
/// cleared — `OPEN_ROUTER` / `OPENROUTER_API_KEY` under `vault.env_compat`)
/// without retaining it in configuration or logs.
///
/// # Errors
///
/// Returns [`OpenRouterError::MissingCredential`] when the slot does not resolve.
pub fn openrouter_credential() -> Result<crate::vault::Resolved, OpenRouterError> {
    openrouter_credential_from(&crate::vault::global())
}

///
/// # Errors
///
/// Returns [`OpenRouterError::MissingCredential`] when the slot does not resolve.
pub fn openrouter_credential_from(
    vault: &crate::vault::VaultHandle,
) -> Result<crate::vault::Resolved, OpenRouterError> {
    vault
        .resolve(crate::vault::Slot::Openrouter)
        .ok()
        .flatten()
        .ok_or(OpenRouterError::MissingCredential)
}

#[must_use]
pub fn openrouter_provider_available(codex_cli_available: bool) -> bool {
    openrouter_provider_available_with(&crate::vault::global(), codex_cli_available)
}

/// Availability = credential resolvable AND (route = harness OR Codex present).
#[must_use]
pub fn openrouter_provider_available_with(
    vault: &crate::vault::VaultHandle,
    codex_cli_available: bool,
) -> bool {
    openrouter_provider_available_for_route(vault, codex_cli_available, false)
}

pub fn openrouter_provider_available_for_route(
    vault: &crate::vault::VaultHandle,
    codex_cli_available: bool,
    harness_route: bool,
) -> bool {
    crate::vault::provider_available(
        vault,
        crate::vault::Slot::Openrouter,
        codex_cli_available || harness_route,
    )
}

/// Fetches OpenRouter's text, tool-capable catalog in server popularity order.
/// The local projection is capped so a large vendor catalog cannot consume the
/// picker region.
pub async fn discover_openrouter_models() -> Result<Vec<(String, String)>, OpenRouterError> {
    discover_openrouter_models_with(&crate::vault::global(), OPENROUTER_MODELS_URL).await
}

/// #7269: whether `model` has a price after at most one catalog discovery. The
/// documented table or an earlier discovery answers without a request; otherwise
/// one catalog fetch publishes the discovered prices as a side effect of its parse,
/// so a daemon that restarted since the picker last ran can still price a model
/// only the catalog lists. A failed fetch leaves the model unpriced.
pub async fn ensure_model_price(model: &str) -> bool {
    ensure_model_price_with(&crate::vault::global(), OPENROUTER_MODELS_URL, model).await
}

async fn ensure_model_price_with(
    vault: &crate::vault::VaultHandle,
    models_url: &str,
    model: &str,
) -> bool {
    if rsid_store::model_control::price_for_model(model).is_some() {
        return true;
    }
    if let Err(error) = discover_openrouter_models_with(vault, models_url).await {
        tracing::warn!(%error, model, "OpenRouter catalog discovery for a model price failed");
    }
    rsid_store::model_control::price_for_model(model).is_some()
}

async fn discover_openrouter_models_with(
    vault: &crate::vault::VaultHandle,
    models_url: &str,
) -> Result<Vec<(String, String)>, OpenRouterError> {
    let credential = openrouter_credential_from(vault)?;
    OpenRouterCatalogClient::new(models_url)?
        .fetch_picker_models(credential.secret.expose())
        .await
}

struct OpenRouterCatalogClient {
    http: Client,
    models_url: Url,
}

impl OpenRouterCatalogClient {
    fn new(models_url: &str) -> Result<Self, OpenRouterError> {
        let http = rsi_common::http_client::Client::builder()
            .connect_timeout(CATALOG_CONNECT_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| OpenRouterError::ClientConfiguration)?;
        let mut models_url =
            Url::parse(models_url).map_err(|_| OpenRouterError::ClientConfiguration)?;
        models_url
            .query_pairs_mut()
            .append_pair("output_modalities", "text")
            .append_pair("sort", "most-popular");
        Ok(Self { http, models_url })
    }

    async fn fetch_picker_models(
        &self,
        credential: &str,
    ) -> Result<Vec<(String, String)>, OpenRouterError> {
        let response = self
            .http
            .get(self.models_url.clone())
            .timeout(CATALOG_REQUEST_TIMEOUT)
            .bearer_auth(credential)
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
            .map_err(classify_request_error)?;
        if !response.status().is_success() {
            return Err(OpenRouterError::HttpStatus(response.status()));
        }
        if response
            .content_length()
            .is_some_and(|length| length > CATALOG_MAX_BYTES as u64)
        {
            return Err(OpenRouterError::CatalogTooLarge);
        }
        let mut bytes = Vec::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(classify_request_error)?;
            if bytes.len().saturating_add(chunk.len()) > CATALOG_MAX_BYTES {
                return Err(OpenRouterError::CatalogTooLarge);
            }
            bytes.extend_from_slice(&chunk);
        }
        parse_picker_models(&bytes)
    }
}

fn classify_request_error(error: reqwest::Error) -> OpenRouterError {
    if error.is_timeout() {
        OpenRouterError::RequestTimeout
    } else if error.is_connect() {
        OpenRouterError::RequestConnect
    } else {
        OpenRouterError::RequestFailed
    }
}

fn parse_catalog_tool_support(data: &[Value]) -> HashMap<String, bool> {
    data.iter()
        .filter_map(|entry| {
            let object = entry.as_object()?;
            let id = object.get("id")?.as_str()?.trim();
            let parameters = object.get("supported_parameters")?.as_array()?;
            (!id.is_empty()).then(|| {
                (
                    id.to_owned(),
                    parameters
                        .iter()
                        .any(|parameter| parameter.as_str() == Some("tools")),
                )
            })
        })
        .collect()
}

/// Each model's positive whole-number `context_length`. A missing, zero or
/// non-numeric value leaves the model out, never given a guessed window.
fn parse_catalog_context_lengths(data: &[Value]) -> HashMap<String, u64> {
    data.iter()
        .filter_map(|entry| {
            let object = entry.as_object()?;
            let id = object.get("id")?.as_str()?.trim();
            let tokens = object.get("context_length")?.as_u64()?;
            (!id.is_empty() && tokens > 0).then(|| (id.to_owned(), tokens))
        })
        .collect()
}

fn publish_catalog_context_lengths(data: &[Value]) {
    let lengths = parse_catalog_context_lengths(data);
    if let Ok(mut cached) = CATALOG_CONTEXT_LENGTH
        .get_or_init(|| std::sync::RwLock::new(HashMap::new()))
        .write()
    {
        *cached = lengths;
    }
}

/// Every model of a catalog `data` array that lists a usable prompt and
/// completion price, as USD per million tokens. A model with a dynamic
/// (`"-1"`) or missing price is left out, never given a guessed one.
fn catalog_prices(data: &[Value]) -> Vec<(String, rsid_store::model_control::ModelPrice)> {
    use rsi_common::openrouter_spend::per_token_to_per_mtok;
    data.iter()
        .filter_map(|entry| {
            let object = entry.as_object()?;
            let id = object.get("id")?.as_str()?.trim();
            let pricing = object.get("pricing")?.as_object()?;
            let input_per_mtok = per_token_to_per_mtok(pricing.get("prompt")?)?;
            let output_per_mtok = per_token_to_per_mtok(pricing.get("completion")?)?;
            (!id.is_empty()).then(|| {
                (
                    id.to_owned(),
                    rsid_store::model_control::ModelPrice {
                        cache_write_per_mtok: None,
                        cache_write_1h_per_mtok: None,
                        input_per_mtok,
                        output_per_mtok,
                        cache_read_per_mtok: pricing
                            .get("input_cache_read")
                            .and_then(per_token_to_per_mtok),
                    },
                )
            })
        })
        .collect()
}

/// Whether a catalog entry's price is variable: OpenRouter lists a router
/// (`typesafe/jev-router`, `openrouter/auto`) with `"-1"`, the price of
/// whichever model it picks (#7276).
fn entry_has_variable_price(object: &serde_json::Map<String, Value>) -> bool {
    let Some(pricing) = object.get("pricing").and_then(Value::as_object) else {
        return false;
    };
    ["prompt", "completion"].iter().any(|key| {
        let rate = match pricing.get(*key) {
            Some(Value::String(text)) => text.trim().parse::<f64>().ok(),
            Some(Value::Number(number)) => number.as_f64(),
            _ => None,
        };
        rate.is_some_and(|rate| rate < 0.0)
    })
}

/// A router or meta model the picker lists apart from its cap (#7276): a
/// variable price, or OpenRouter's own `openrouter/<name>` meta models
/// (`openrouter/free` is priced 0/0).
fn entry_is_router(id: &str, object: &serde_json::Map<String, Value>) -> bool {
    id.starts_with("openrouter/") || entry_has_variable_price(object)
}

/// Publish everything a catalog fetch knows about prices: the discovered
/// prices (#3154), the variable-price ids and the ceiling of the priced models
/// (#7276, `rsid_store::model_control::variable_price`).
fn publish_catalog_price_tables(data: &[Value]) -> usize {
    let prices = catalog_prices(data);
    let count = prices.len();
    let ceiling =
        rsid_store::model_control::variable_price::price_ceiling(prices.iter().map(|(_, p)| p));
    rsid_store::model_control::publish_discovered_prices(prices, chrono::Utc::now());
    let variable = data.iter().filter_map(|entry| {
        let object = entry.as_object()?;
        let id = object.get("id")?.as_str()?.trim();
        (!id.is_empty() && entry_has_variable_price(object)).then(|| id.to_owned())
    });
    rsid_store::model_control::publish_variable_price_catalog(
        variable.collect::<Vec<_>>(),
        ceiling,
    );
    count
}

/// Why an OpenRouter Harness launch of a variable-price `model` has no
/// pre-call bound: it is a router the catalog listed, but no ceiling is known.
/// The preflight refuses it by this typed cause rather than treat it as free.
pub const VARIABLE_PRICE_CEILING_UNKNOWN: &str = "variable_price_ceiling_unknown";

/// [`VARIABLE_PRICE_CEILING_UNKNOWN`] when `model` is a variable-price router
/// with no known ceiling, else `None`.
#[must_use]
pub fn variable_price_bound_refusal(model: &str) -> Option<&'static str> {
    let model = harness_model_id(model).unwrap_or(model);
    (rsid_store::model_control::is_variable_price_model(model)
        && rsid_store::model_control::call_bound_price(model).is_none())
    .then_some(VARIABLE_PRICE_CEILING_UNKNOWN)
}

/// Parse a whole `/api/v1/models` body and publish its prices (#3154). Returns
/// how many models carried a usable price.
///
/// # Errors
/// [`OpenRouterError::MalformedCatalog`] when the body is not a catalog.
pub fn publish_catalog_prices(bytes: &[u8]) -> Result<usize, OpenRouterError> {
    if bytes.len() > CATALOG_MAX_BYTES {
        return Err(OpenRouterError::CatalogTooLarge);
    }
    let document =
        serde_json::from_slice::<Value>(bytes).map_err(|_| OpenRouterError::MalformedCatalog)?;
    let data = document
        .get("data")
        .and_then(Value::as_array)
        .ok_or(OpenRouterError::MalformedCatalog)?;
    publish_catalog_context_lengths(data);
    Ok(publish_catalog_price_tables(data))
}

fn parse_picker_models(bytes: &[u8]) -> Result<Vec<(String, String)>, OpenRouterError> {
    if bytes.len() > CATALOG_MAX_BYTES {
        return Err(OpenRouterError::CatalogTooLarge);
    }
    let document =
        serde_json::from_slice::<Value>(bytes).map_err(|_| OpenRouterError::MalformedCatalog)?;
    let data = document
        .get("data")
        .and_then(Value::as_array)
        .ok_or(OpenRouterError::MalformedCatalog)?;

    // #3154: the same fetch keeps each model's `pricing` with its fetch time,
    // so a per-run estimate never uses a hand-typed price; #7276: and the
    // variable-price routers with their pre-call ceiling.
    publish_catalog_price_tables(data);
    publish_catalog_context_lengths(data);
    let metadata = parse_catalog_tool_support(data);
    if let Ok(mut cached) = CATALOG_TOOL_SUPPORT
        .get_or_init(|| std::sync::RwLock::new(HashMap::new()))
        .write()
    {
        *cached = metadata;
    }

    // Every valid, tool-capable entry once, in catalog order, with whether it
    // is a router. #7276: routers sit at the end of OpenRouter's catalog, so
    // they are listed first as their own group and never count against the
    // cap of ordinary models.
    let mut seen = HashSet::new();
    let entries = data
        .iter()
        .filter_map(|entry| {
            let object = entry.as_object()?;
            let id = object.get("id")?.as_str()?.trim();
            let name = object.get("name")?.as_str()?.trim();
            let supports_tools = object
                .get("supported_parameters")?
                .as_array()?
                .iter()
                .any(|parameter| parameter.as_str() == Some("tools"));
            (supports_tools && !id.is_empty() && !name.is_empty() && seen.insert(id.to_owned()))
                .then(|| (id.to_owned(), name.to_owned(), entry_is_router(id, object)))
        })
        .collect::<Vec<_>>();
    let routers = entries
        .iter()
        .filter(|(_, _, router)| *router)
        .take(OPENROUTER_PICKER_MAX_ROUTERS)
        .map(|(id, name, _)| {
            (
                id.clone(),
                format!("{OPENROUTER_ROUTER_LABEL_PREFIX}{name}"),
            )
        });
    let ordinary = entries
        .iter()
        .filter(|(_, _, router)| !*router)
        .take(OPENROUTER_PICKER_MAX_MODELS)
        .map(|(id, name, _)| (id.clone(), name.clone()));
    let models = routers.chain(ordinary).collect::<Vec<_>>();
    (!models.is_empty())
        .then_some(models)
        .ok_or(OpenRouterError::EmptyCatalog)
}

/// Codex custom-provider overrides. The credential is passed in environment,
/// never in argv: Codex reads it through `env_key`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OpenRouterCodexConfigOverrides {
    values: Vec<String>,
}

impl OpenRouterCodexConfigOverrides {
    #[must_use]
    pub fn new(_credential: &str) -> Self {
        Self {
            values: vec![
                config_string("model_provider", OPENROUTER_PROVIDER_ID),
                config_string("model_providers.openrouter.name", OPENROUTER_PROVIDER_NAME),
                config_string(
                    "model_providers.openrouter.base_url",
                    OPENROUTER_API_BASE_URL,
                ),
                config_string("model_providers.openrouter.env_key", OPENROUTER_ENV),
                config_string("model_providers.openrouter.wire_api", "responses"),
                "model_providers.openrouter.supports_websockets=false".to_string(),
                // Codex otherwise advertises hosted web search to every custom
                // provider. OpenRouter can reject that server tool and fail
                // the whole turn before the CLI exposes a tool result.
                config_string("web_search", "disabled"),
            ],
        }
    }

    pub fn append_to(&self, command: &mut Command) {
        for value in &self.values {
            command.args(["-c", value]);
        }
    }

    #[must_use]
    pub fn values(&self) -> &[String] {
        &self.values
    }
}

fn config_string(key: &str, value: &str) -> String {
    format!("{key}={value:?}")
}

impl fmt::Display for OpenRouterCodexConfigOverrides {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("OpenRouter Codex custom-provider overrides")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // #8548: Hold this across picker discovery and assertions because each fixture replaces the tool-support map.
    static PICKER_CATALOG: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[test]
    fn harness_route_keeps_all_vendor_models_on_openrouter_and_strips_explicit_prefix() {
        for model in [
            "z-ai/glm-5.3-flashx",
            "qwen/qwen3.8-flash",
            "minimax/minimax-m3",
            "deepseek/deepseek-v4.1-flash",
            "qwen/qwen3-coder-next",
        ] {
            assert_eq!(harness_model_id(model), Some(model));
            assert_eq!(
                harness_model_id(&format!("openrouter/{model}")),
                Some(model)
            );
        }
        assert_eq!(harness_model_id("qwen3:14b"), None);
        // #7276: OpenRouter's own routers keep their whole `openrouter/` id.
        for router in [
            "openrouter/auto",
            "openrouter/pareto-code",
            "typesafe/jev-router",
        ] {
            assert_eq!(harness_model_id(router), Some(router));
        }
        assert_eq!(
            harness_model_id("openrouter/typesafe/jev-router"),
            Some("typesafe/jev-router")
        );
        assert_eq!(harness_model_id("openrouter/"), None);
    }

    /// #6150: a catalog fetch keeps each model's positive `context_length`.
    #[test]
    fn catalog_context_lengths_are_parsed_and_keyed_by_exact_id() {
        let entries = vec![
            serde_json::json!({"id": "a/with-window", "context_length": 1_048_576}),
            serde_json::json!({"id": "a/zero", "context_length": 0}),
            serde_json::json!({"id": "a/missing"}),
            serde_json::json!({"id": "a/text", "context_length": "big"}),
        ];
        let lengths = parse_catalog_context_lengths(&entries);
        assert_eq!(lengths.get("a/with-window"), Some(&1_048_576));
        assert_eq!(lengths.len(), 1);
        record_test_catalog_context_length("a/prefixed-6150", 4096);
        assert_eq!(
            catalog_context_length("openrouter/a/prefixed-6150"),
            Some(4096)
        );
        assert_eq!(catalog_context_length("a/not-observed-6150"), None);
    }

    #[test]
    fn catalog_metadata_distinguishes_no_tool_support_from_unknown_models() {
        let entries = vec![
            serde_json::json!({"id":"vendor/tool-model", "supported_parameters":["tools"]}),
            serde_json::json!({"id":"vendor/no-tool-model", "supported_parameters":["temperature"]}),
        ];
        let metadata = parse_catalog_tool_support(&entries);
        assert_eq!(metadata.get("vendor/tool-model"), Some(&true));
        assert_eq!(metadata.get("vendor/no-tool-model"), Some(&false));
        assert_eq!(metadata.get("vendor/unknown"), None);
    }

    /// #3154: the catalog fetch keeps each model's `pricing` (per token, as
    /// OpenRouter reports it) as per-million-token prices with the fetch time,
    /// and `price_for_model` uses the discovered price over the hand-typed
    /// table, falling back to it when discovery has none.
    #[test]
    fn catalog_prices_are_discovered_parsed_and_used_by_price_for_model() {
        let before = chrono::Utc::now();
        let body = serde_json::to_vec(&serde_json::json!({ "data": [
            {"id": "test-3154/disc-1", "name": "Disc", "supported_parameters": ["tools"],
             "pricing": {"prompt": "0.00000014", "completion": "0.00000042",
                         "input_cache_read": "0.0000000042"}},
            // Overrides a hand-typed PRICES row: the discovered price wins.
            {"id": "qwen/qwen3-coder-next", "name": "Qwen", "supported_parameters": ["tools"],
             "pricing": {"prompt": "0.0000005", "completion": "0.000002"}},
            // A dynamic or unparsable price is no price.
            {"id": "test-3154/dyn", "name": "Dyn", "supported_parameters": ["tools"],
             "pricing": {"prompt": "-1", "completion": "-1"}},
            {"id": "test-3154/free-form", "name": "Free", "supported_parameters": ["tools"],
             "pricing": {"prompt": "free", "completion": "0"}},
            {"id": "test-3154/no-pricing", "name": "None", "supported_parameters": ["tools"]}
        ]}))
        .unwrap();
        let _catalog = PICKER_CATALOG.blocking_lock();
        parse_picker_models(&body).unwrap();

        let found = rsid_store::model_control::discovered_price("test-3154/disc-1").unwrap();
        assert!((found.price.input_per_mtok - 0.14).abs() < 1e-9);
        assert!((found.price.output_per_mtok - 0.42).abs() < 1e-9);
        assert!((found.price.cache_read_per_mtok.unwrap() - 0.0042).abs() < 1e-9);
        assert!(found.fetched_at >= before && found.fetched_at <= chrono::Utc::now());
        for unpriced in [
            "test-3154/dyn",
            "test-3154/free-form",
            "test-3154/no-pricing",
        ] {
            assert!(
                rsid_store::model_control::discovered_price(unpriced).is_none(),
                "{unpriced}"
            );
            assert!(
                rsid_store::model_control::price_for_model(unpriced).is_none(),
                "{unpriced}"
            );
        }
        let used = rsid_store::model_control::price_for_model("test-3154/disc-1").unwrap();
        assert!((used.input_per_mtok - 0.14).abs() < 1e-9);
        // The hand-typed row (0.12 / 0.80) is overridden by the discovered one.
        let overridden =
            rsid_store::model_control::price_for_model("qwen/qwen3-coder-next").unwrap();
        assert!((overridden.input_per_mtok - 0.5).abs() < 1e-9);
        assert!((overridden.output_per_mtok - 2.0).abs() < 1e-9);
        // A model discovery never listed keeps its documented list price.
        let fallback = rsid_store::model_control::price_for_model("deepseek/deepseek-v4.1-flash")
            .expect("the documented price stays the fallback");
        assert!((fallback.input_per_mtok - 0.14).abs() < 1e-9);
    }

    #[test]
    fn a_whole_catalog_body_publishes_its_prices_and_refuses_a_malformed_one() {
        let body = br#"{"data":[{"id":"test-3154/whole-1","pricing":{"prompt":"0.000001","completion":"0.000003"}}]}"#;
        assert_eq!(publish_catalog_prices(body).unwrap(), 1);
        let found = rsid_store::model_control::discovered_price("test-3154/whole-1").unwrap();
        assert!((found.price.input_per_mtok - 1.0).abs() < 1e-9);
        assert!((found.price.output_per_mtok - 3.0).abs() < 1e-9);
        assert_eq!(found.price.cache_read_per_mtok, None);
        assert!(matches!(
            publish_catalog_prices(b"not json"),
            Err(OpenRouterError::MalformedCatalog)
        ));
        assert!(matches!(
            publish_catalog_prices(br#"{"nope":[]}"#),
            Err(OpenRouterError::MalformedCatalog)
        ));
    }

    #[test]
    fn config_uses_operator_env_without_exposing_credential() {
        let overrides = OpenRouterCodexConfigOverrides::new("secret");
        assert!(
            overrides
                .values()
                .iter()
                .any(|value| value == "model_providers.openrouter.env_key=\"OPEN_ROUTER\"")
        );
        assert!(
            !overrides
                .values()
                .iter()
                .any(|value| value.contains("secret"))
        );
    }

    #[test]
    fn codex_overrides_disable_hosted_web_search_by_default() {
        let overrides = OpenRouterCodexConfigOverrides::new("unused");
        let mut command = Command::new("codex");
        overrides.append_to(&mut command);
        let args = command
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<String>>();
        assert!(
            args.windows(2)
                .any(|pair| { pair[0] == "-c" && pair[1] == "web_search=\"disabled\"" })
        );
    }

    #[test]
    fn picker_projection_filters_invalid_entries_deduplicates_and_caps() {
        let entries = (0..OPENROUTER_PICKER_MAX_MODELS + 2)
            .map(|index| {
                serde_json::json!({
                    "id": format!("vendor/model-{index}"),
                    "name": format!("Model {index}"),
                    "supported_parameters": ["tools"],
                })
            })
            .chain(std::iter::once(serde_json::json!({
                "id": "vendor/model-0",
                "name": "Duplicate",
                "supported_parameters": ["tools"],
            })))
            .chain(std::iter::once(serde_json::json!({
                "id": "vendor/no-tools",
                "name": "No tools",
                "supported_parameters": ["temperature"],
            })))
            .collect::<Vec<_>>();
        let bytes = serde_json::to_vec(&serde_json::json!({ "data": entries })).unwrap();

        let _catalog = PICKER_CATALOG.blocking_lock();
        let models = parse_picker_models(&bytes).unwrap();

        assert_eq!(models.len(), OPENROUTER_PICKER_MAX_MODELS);
        assert_eq!(
            models[0],
            ("vendor/model-0".to_string(), "Model 0".to_string())
        );
    }

    /// #7269: a model only the catalog prices gets its price from one discovery
    /// (a mock server, no live network); a priced model makes no request; a
    /// model the catalog does not price, or a failed fetch, stays unpriced.
    #[allow(clippy::unwrap_used, clippy::expect_used)]
    #[tokio::test]
    async fn ensure_model_price_discovers_once_and_reports_an_unpriced_model() {
        use wiremock::matchers::{method, path};
        let root = tempfile::tempdir().unwrap();
        let vault = crate::vault::VaultHandleBuilder::new(std::sync::Arc::new(
            crate::vault::VaultSettings::default(),
        ))
        .dir(root.path().join("vault"))
        .env(|_| None)
        .open()
        .unwrap();
        vault
            .set(crate::vault::Slot::Openrouter, "sk-test-7269-openrouter")
            .unwrap();
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(method("GET"))
            .and(path("/api/v1/models"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"data": [
                    {"id": "test-7269/catalog-only", "name": "Catalog",
                     "supported_parameters": ["tools"],
                     "pricing": {"prompt": "0.000000036", "completion": "0.0000005"}},
                    {"id": "test-7269/no-price", "name": "NoPrice",
                     "supported_parameters": ["tools"]},
                ]}),
            ))
            // One request for the catalog-only model, one for the unpriced one;
            // the documented model makes none.
            .expect(2)
            .mount(&server)
            .await;
        let url = format!("{}/api/v1/models", server.uri());

        let _catalog = PICKER_CATALOG.lock().await;
        assert!(
            ensure_model_price_with(&vault, &url, "deepseek/deepseek-v4.1-flash").await,
            "a documented price needs no discovery"
        );
        assert!(rsid_store::model_control::price_for_model("test-7269/catalog-only").is_none());
        assert!(ensure_model_price_with(&vault, &url, "test-7269/catalog-only").await);
        let price = rsid_store::model_control::price_for_model("test-7269/catalog-only").unwrap();
        assert!((price.input_per_mtok - 0.036).abs() < 1e-9);
        assert!(!ensure_model_price_with(&vault, &url, "test-7269/no-price").await);
        // A fetch that fails leaves the model unpriced rather than panicking.
        let dead = "http://127.0.0.1:1/api/v1/models";
        assert!(!ensure_model_price_with(&vault, dead, "test-7269/unreachable").await);
    }

    #[allow(clippy::unwrap_used, clippy::expect_used)]
    #[tokio::test]
    async fn vault_only_openrouter_is_available_and_discovery_sends_vault_key() {
        use wiremock::matchers::{header, method, path};
        let root = tempfile::tempdir().unwrap();
        let vault = crate::vault::VaultHandleBuilder::new(std::sync::Arc::new(
            crate::vault::VaultSettings::default(),
        ))
        .dir(root.path().join("vault"))
        .env(|_| None)
        .open()
        .unwrap();
        assert!(!openrouter_provider_available_with(&vault, true));
        vault
            .set(
                crate::vault::Slot::Openrouter,
                "sk-test-vault-only-openrouter",
            )
            .unwrap();
        assert!(openrouter_provider_available_with(&vault, true));
        // The default route still requires Codex; the Harness route does not.
        assert!(!openrouter_provider_available_with(&vault, false));
        assert!(openrouter_provider_available_for_route(&vault, false, true));

        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(method("GET"))
            .and(path("/api/v1/models"))
            .and(header(
                "authorization",
                "Bearer sk-test-vault-only-openrouter",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"data": [{
                    "id": "vendor/model", "name": "Model",
                    "supported_parameters": ["tools"],
                }]}),
            ))
            .expect(1)
            .mount(&server)
            .await;
        let _catalog = PICKER_CATALOG.lock().await;
        let models =
            discover_openrouter_models_with(&vault, &format!("{}/api/v1/models", server.uri()))
                .await
                .unwrap();
        assert_eq!(
            models,
            vec![("vendor/model".to_string(), "Model".to_string())]
        );
    }

    /// #7276: the catalog as OpenRouter served it on 11-18: 478 entries with
    /// the routers at the very end (indexes 469-477). The picker lists the
    /// tool-capable routers first, apart from the cap, then the first 100
    /// ordinary models; the variable-price routers get the catalog ceiling as
    /// their pre-call bound and no invented price.
    #[allow(clippy::unwrap_used, clippy::expect_used)]
    #[tokio::test]
    async fn a_478_model_catalog_lists_its_trailing_routers_first_and_bounds_them() {
        use wiremock::matchers::{method, path};
        const ROUTERS: [(&str, &str, bool, &str); 9] = [
            ("openrouter/auto", "Auto Router", true, "-1"),
            ("openrouter/auto-code", "Auto Code Router", true, "-1"),
            ("nvidia/switchyard", "Switchyard", false, "-1"),
            ("openrouter/auto-beta", "Auto Router Beta", true, "-1"),
            ("openrouter/fusion", "Fusion", false, "-1"),
            ("openrouter/pareto-code", "Pareto Code Router", true, "-1"),
            ("openrouter/bodybuilder", "Body Builder", false, "-1"),
            ("typesafe/jev-router", "TypeSafe: Jev Router", true, "-1"),
            ("openrouter/free", "Free Models Router", true, "0"),
        ];
        let ordinary = (0..469).map(|index| {
            // The most expensive model of the catalog sets the ceiling.
            let (prompt, completion) = if index == 300 {
                ("0.00015", "0.0006")
            } else {
                ("0.0000001", "0.0000004")
            };
            let parameters = if index % 8 == 7 {
                serde_json::json!(["temperature"])
            } else {
                serde_json::json!(["tools", "temperature"])
            };
            serde_json::json!({
                "id": format!("test-7276-vendor/model-{index}"),
                "name": format!("Model {index}"),
                "supported_parameters": parameters,
                "pricing": {"prompt": prompt, "completion": completion},
            })
        });
        let routers = ROUTERS.iter().map(|(id, name, tools, price)| {
            let parameters = if *tools {
                serde_json::json!(["tools", "tool_choice"])
            } else {
                serde_json::json!(["temperature"])
            };
            serde_json::json!({
                "id": id, "name": name, "supported_parameters": parameters,
                "pricing": {"prompt": price, "completion": price},
            })
        });
        let catalog = ordinary.chain(routers).collect::<Vec<_>>();
        assert_eq!(catalog.len(), 478);
        assert_eq!(catalog[477]["id"], "openrouter/free");

        let root = tempfile::tempdir().unwrap();
        let vault = crate::vault::VaultHandleBuilder::new(std::sync::Arc::new(
            crate::vault::VaultSettings::default(),
        ))
        .dir(root.path().join("vault"))
        .env(|_| None)
        .open()
        .unwrap();
        vault
            .set(crate::vault::Slot::Openrouter, "sk-test-7276-routers")
            .unwrap();
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(method("GET"))
            .and(path("/api/v1/models"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "data": catalog })),
            )
            .expect(1)
            .mount(&server)
            .await;
        let _catalog = PICKER_CATALOG.lock().await;
        let models =
            discover_openrouter_models_with(&vault, &format!("{}/api/v1/models", server.uri()))
                .await
                .unwrap();

        let tool_routers = ROUTERS
            .iter()
            .filter(|(_, _, tools, _)| *tools)
            .map(|(id, name, _, _)| (id.to_string(), format!("Router: {name}")))
            .collect::<Vec<_>>();
        assert_eq!(models[..tool_routers.len()], tool_routers[..]);
        assert_eq!(
            models.len(),
            tool_routers.len() + OPENROUTER_PICKER_MAX_MODELS
        );
        assert_eq!(
            models[tool_routers.len()],
            (
                "test-7276-vendor/model-0".to_string(),
                "Model 0".to_string()
            )
        );
        assert!(
            models.contains(&(
                "typesafe/jev-router".to_string(),
                "Router: TypeSafe: Jev Router".to_string()
            )),
            "{models:?}"
        );

        // Jev has no price of its own, only the ceiling as its call bound.
        let jev = "typesafe/jev-router";
        assert_eq!(rsid_store::model_control::price_for_model(jev), None);
        assert!(rsid_store::model_control::is_variable_price_model(jev));
        let bound = rsid_store::model_control::call_bound_price(jev).unwrap();
        assert!(bound.input_per_mtok >= 150.0, "{bound:?}");
        assert!(bound.output_per_mtok >= 600.0, "{bound:?}");
        assert_eq!(variable_price_bound_refusal(jev), None);
        assert!(rsid_store::model_control::is_variable_price_model(
            "openrouter/auto"
        ));
        assert!(rsid_store::model_control::call_bound_price("openrouter/auto").is_some());
        // The free router is priced 0/0 and listed as a router, not variable.
        assert_eq!(
            rsid_store::model_control::price_for_model("openrouter/free")
                .unwrap()
                .output_per_mtok,
            0.0
        );
        assert_eq!(catalog_tool_support(jev), Some(true));
    }

    #[allow(clippy::unwrap_used, clippy::expect_used)]
    #[test]
    fn cleared_openrouter_is_unavailable_even_with_env_key() {
        let root = tempfile::tempdir().unwrap();
        let vault = crate::vault::VaultHandleBuilder::new(std::sync::Arc::new(
            crate::vault::VaultSettings::default(),
        ))
        .dir(root.path().join("vault"))
        .env(|name| (name == OPENROUTER_ENV).then(|| "sk-test-env-openrouter".to_string()))
        .open()
        .unwrap();
        assert!(openrouter_provider_available_with(&vault, true));
        vault.clear(crate::vault::Slot::Openrouter).unwrap();
        assert!(!openrouter_provider_available_with(&vault, true));
        assert!(matches!(
            openrouter_credential_from(&vault),
            Err(OpenRouterError::MissingCredential)
        ));
    }

    #[test]
    fn picker_projection_rejects_malformed_or_empty_catalogs() {
        let _catalog = PICKER_CATALOG.blocking_lock();
        assert!(matches!(
            parse_picker_models(br#"{"data":[]}"#),
            Err(OpenRouterError::EmptyCatalog)
        ));
        assert!(matches!(
            parse_picker_models(br#"{"models":[]}"#),
            Err(OpenRouterError::MalformedCatalog)
        ));
    }
}
