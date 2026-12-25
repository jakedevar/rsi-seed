//! The live Harness model catalog (#6285): each direct-API backend's own
//! model-list API, cached, refreshed in the background and never awaited by a
//! reader.
//!
//! Operator rule: the Harness menu lists what each provider's model-list API
//! returns; a hardcoded list is allowed only for a provider with no list API.
//! Every backend the Harness drives directly has one, verified against the
//! provider's own documentation on 2026-11-07:
//!
//! * Inception: `GET https://api.inceptionlabs.ai/v1/models`, Bearer key
//!   (<https://docs.inceptionlabs.ai/api-reference/models/list-available-models>).
//!   Each entry carries `context_length`, `supported_features` (`tools`) and
//!   `supported_endpoints` (`chat.completions`), so the menu keeps exactly the
//!   chat-completions models with tool calling.
//! * Anthropic: `GET /v1/models`, paginated (`has_more`, `last_id`,
//!   `after_id`, `limit` up to 1000), `x-api-key` and `anthropic-version`
//!   (<https://platform.claude.com/docs/en/api/models/list>). Entries carry
//!   `display_name`, `lifecycle` and `max_input_tokens`; retired models are
//!   dropped. Every Messages model takes tools, so there is no tool filter.
//! * OpenAI: `GET /v1/models`, Bearer key
//!   (<https://developers.openai.com/api/reference/resources/models/methods/list>).
//!   Entries carry only `id`, `created`, `owned_by`: no capability or context
//!   field. The menu keeps the ids the Harness routes to OpenAI
//!   (`gpt-`, `o1-`, `o3-`, `o4-`, the `resolve_provider` prefixes) and drops
//!   the families that are not Chat Completions models with tools (see
//!   [`OPENAI_NON_CHAT_MARKERS`]); that filter is a name rule over the live
//!   list, never an invented model.
//! * Ollama: `GET http://localhost:11434/api/tags`
//!   (<https://docs.ollama.com/api/tags>). Entries carry no capability field
//!   (tool support is only on `POST /api/show`), so every installed model is
//!   offered except embedding models, as `ollama/<name>`, which routes to the
//!   local Ollama server. A model without tool support is refused by Ollama
//!   at its first call.
//!
//! No backend stays hardcoded. Bedrock and OpenRouter have their own session
//! providers and model discovery and are not part of the Harness menu.
//!
//! Reads ([`LiveCatalog::snapshot`], [`cached_context_window`]) take a short
//! synchronous lock and never wait for the network. A stale or missing list
//! starts at most one bounded background fetch per backend and credential. A
//! failed fetch keeps the last good list (`stale`, degraded with a reason
//! code) and is retried after a backoff; a backend never fetched reads
//! `unavailable`, degraded. Nothing is invented in its place. The credential
//! is sent only to its own provider and never appears in a log, an error or a
//! reason code: the cache is keyed by a keyed digest of the credential
//! (HMAC-SHA256 under a per-process random pepper, `live_credential_key`),
//! never by the credential or its unkeyed fingerprint.

use super::live_credential_key::Pepper;
use crate::vault::{SecretString, Slot, VaultHandle};
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

/// No list yet: the first fetch is running or has not started.
pub const REASON_PENDING: &str = "list_pending";
/// The fetch did not finish inside its time bound.
pub const REASON_TIMEOUT: &str = "list_timeout";
/// Connection or protocol failure before a response.
pub const REASON_TRANSPORT: &str = "list_transport_error";
/// HTTP 401 or 403: the key was refused.
pub const REASON_UNAUTHORIZED: &str = "list_unauthorized";
/// Any other non-success HTTP status.
pub const REASON_HTTP_STATUS: &str = "list_http_error";
/// The body is not the documented shape.
pub const REASON_MALFORMED: &str = "list_malformed";
/// The body passed the size bound.
pub const REASON_OVERSIZE: &str = "list_oversize";
/// The list held no model the Harness can drive.
pub const REASON_EMPTY: &str = "list_empty";
/// The provider listed more models than the cache keeps, so the list is
/// incomplete: it is shown (stale) but never refuses a model (#6295).
pub const REASON_TRUNCATED: &str = "list_truncated";
/// No credential key could be derived (the process pepper is missing), so a
/// keyed backend's list is neither cached nor fetched (#1251).
pub const REASON_CACHE_UNAVAILABLE: &str = "list_cache_unavailable";

/// Model ids of the local Ollama route: `ollama/<installed name>`.
pub const OLLAMA_MODEL_PREFIX: &str = "ollama/";

/// Time bound of one HTTP request of a fetch.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// Time bound of a whole fetch (all pages).
const FETCH_TIMEOUT: Duration = Duration::from_secs(20);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// A good list is refreshed in the background once it is this old.
const LIVE_TTL: Duration = Duration::from_secs(15 * 60);
/// A failed fetch is not repeated sooner than this.
const FAILURE_BACKOFF: Duration = Duration::from_secs(60);
/// Bytes accepted for one list response.
const MAX_LIST_BODY_BYTES: usize = 4 * 1024 * 1024;
/// Models kept per backend.
const MAX_MODELS_PER_BACKEND: usize = 256;
/// Anthropic pages read at most (1000 models each).
const MAX_ANTHROPIC_PAGES: usize = 5;
const MAX_ID_BYTES: usize = 128;
const MAX_LABEL_CHARS: usize = 120;
/// The Anthropic API version header every Harness Anthropic request sends.
const ANTHROPIC_VERSION: &str = "2023-06-01";

/// Id fragments of OpenAI models that are not Chat Completions models with
/// tool calling (embeddings, speech, image, moderation, search previews,
/// legacy completions, Responses-only `-pro`, `codex`, `computer-use` and
/// `deep-research` models). The OpenAI list API reports no capability, so
/// this name rule is the only filter available; it removes entries from the
/// live list and never adds one.
pub const OPENAI_NON_CHAT_MARKERS: &[&str] = &[
    "embedding",
    "tts",
    "whisper",
    "dall-e",
    "audio",
    "realtime",
    "transcribe",
    "image",
    "moderation",
    "search",
    "instruct",
    "-pro",
    "codex",
    "computer-use",
    "deep-research",
];

/// A Harness direct-API backend with a model-list API.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Backend {
    Inception,
    Anthropic,
    Openai,
    Ollama,
}

impl Backend {
    /// Menu order.
    pub const ALL: [Self; 4] = [Self::Inception, Self::Anthropic, Self::Openai, Self::Ollama];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Inception => "inception",
            Self::Anthropic => "anthropic",
            Self::Openai => "openai",
            Self::Ollama => "ollama",
        }
    }

    /// The vault slot whose key lists and runs this backend's models; `None`
    /// for the keyless local server.
    #[must_use]
    pub const fn slot(self) -> Option<Slot> {
        match self {
            Self::Inception => Some(Slot::Inception),
            Self::Anthropic => Some(Slot::Anthropic),
            Self::Openai => Some(Slot::Openai),
            Self::Ollama => None,
        }
    }

    /// The backend a Harness launch of `model` (no explicit endpoint) runs
    /// on, in `resolve_provider` order; `None` for a model none of these
    /// backends serves.
    #[must_use]
    pub fn for_model(model: &str) -> Option<Self> {
        if model.starts_with(OLLAMA_MODEL_PREFIX) {
            return Some(Self::Ollama);
        }
        if rsi_common::bedrock_model::bedrock_vendor(model).is_some() {
            return None;
        }
        if model.starts_with("claude-") {
            return Some(Self::Anthropic);
        }
        if openai_routed(model) {
            return Some(Self::Openai);
        }
        match rsid_store::store_support::compatible_table::lookup(model) {
            Some(entry) if entry.name == "mercury" => Some(Self::Inception),
            _ => None,
        }
    }
}

/// The prefixes `resolve_provider` routes to OpenAI.
fn openai_routed(model: &str) -> bool {
    ["gpt-", "o1-", "o3-", "o4-"]
        .iter()
        .any(|prefix| model.starts_with(prefix))
}

/// The model name the local Ollama server knows for a Harness `ollama/<name>`
/// id.
#[must_use]
pub fn ollama_wire_model(model: &str) -> Option<&str> {
    model
        .strip_prefix(OLLAMA_MODEL_PREFIX)
        .filter(|name| !name.is_empty())
}

/// One model a backend's list API returned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedModel {
    pub id: String,
    pub label: String,
    /// The context window the API reported, when it reports one.
    pub context_window: Option<u64>,
}

/// Where a backend's view came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogSource {
    /// The last fetch succeeded.
    Live,
    /// The last fetch failed; the list is the last good one.
    Stale,
    /// No list was ever fetched for this credential.
    Unavailable,
}

impl CatalogSource {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Stale => "stale",
            Self::Unavailable => "unavailable",
        }
    }
}

/// One backend's part of the menu.
#[derive(Debug, Clone)]
pub struct BackendView {
    pub backend: Backend,
    pub source: CatalogSource,
    pub fetched_at: Option<DateTime<Utc>>,
    pub degraded_reason: Option<&'static str>,
    pub models: Arc<Vec<ListedModel>>,
}

/// The Harness menu as the cache knows it now.
#[derive(Debug, Clone, Default)]
pub struct HarnessCatalog {
    pub backends: Vec<BackendView>,
}

impl HarnessCatalog {
    /// `(id, label)` rows, backends in [`Backend::ALL`] order.
    #[must_use]
    pub fn menu(&self) -> Vec<(String, String)> {
        self.backends
            .iter()
            .flat_map(|view| view.models.iter())
            .map(|model| (model.id.clone(), model.label.clone()))
            .collect()
    }

    #[must_use]
    pub fn view(&self, backend: Backend) -> Option<&BackendView> {
        self.backends.iter().find(|view| view.backend == backend)
    }

    #[must_use]
    pub fn degraded(&self) -> bool {
        self.backends
            .iter()
            .any(|view| view.degraded_reason.is_some())
    }

    /// `backend:reason` per degraded backend, comma separated.
    #[must_use]
    pub fn degraded_reason(&self) -> Option<String> {
        let reasons: Vec<String> = self
            .backends
            .iter()
            .filter_map(|view| {
                view.degraded_reason
                    .map(|reason| format!("{}:{reason}", view.backend.as_str()))
            })
            .collect();
        (!reasons.is_empty()).then(|| reasons.join(","))
    }

    /// `live` when every backend is live, `stale` when any lists a last good
    /// list after a failure, otherwise `unavailable`.
    #[must_use]
    pub fn source(&self) -> CatalogSource {
        if self
            .backends
            .iter()
            .all(|view| view.source == CatalogSource::Live)
        {
            CatalogSource::Live
        } else if self
            .backends
            .iter()
            .any(|view| view.source != CatalogSource::Unavailable)
        {
            CatalogSource::Stale
        } else {
            CatalogSource::Unavailable
        }
    }

    /// The oldest fetch time of the lists shown.
    #[must_use]
    pub fn fetched_at(&self) -> Option<DateTime<Utc>> {
        self.backends
            .iter()
            .filter_map(|view| view.fetched_at)
            .min()
    }
}

/// The production list URLs.
#[derive(Debug, Clone)]
pub struct Endpoints {
    /// OpenAI-compatible API root (`…/v1`).
    pub inception: String,
    /// API root without `/v1`, as the Harness Anthropic provider uses it.
    pub anthropic: String,
    /// OpenAI-compatible API root (`…/v1`).
    pub openai: String,
    /// Ollama server root.
    pub ollama: String,
}

impl Endpoints {
    /// The roots Harness launches use: the compatible-table Mercury root and
    /// the same base-URL overrides as the Anthropic and OpenAI providers.
    #[must_use]
    pub fn production() -> Self {
        let inception = rsid_store::store_support::compatible_table::lookup("mercury")
            .map_or("https://api.inceptionlabs.ai/v1", |entry| entry.base_url)
            .to_string();
        Self {
            inception,
            anthropic: rsi_common::identity::env_var("ANTHROPIC_API_BASE_URL")
                .unwrap_or_else(|_| "https://api.anthropic.com".into()),
            openai: rsi_common::identity::env_var("OPENAI_API_BASE_URL")
                .unwrap_or_else(|_| "https://api.openai.com/v1".into()),
            ollama: "http://127.0.0.1:11434".into(),
        }
    }

    fn list_url(&self, backend: Backend) -> String {
        let (root, path) = match backend {
            Backend::Inception => (&self.inception, "/models"),
            Backend::Anthropic => (&self.anthropic, "/v1/models"),
            Backend::Openai => (&self.openai, "/models"),
            Backend::Ollama => (&self.ollama, "/api/tags"),
        };
        format!("{}{path}", root.trim_end_matches('/'))
    }
}

#[derive(Default)]
struct Cell {
    ok: Option<(Arc<Vec<ListedModel>>, DateTime<Utc>, Instant)>,
    fail: Option<(&'static str, Instant)>,
    in_flight: bool,
    /// The last good list is a size-capped part of the provider's list
    /// (#6295): it reads stale with [`REASON_TRUNCATED`], never `Live`.
    truncated: bool,
}

/// A fetched list and whether the size cap cut it short.
#[derive(Debug, PartialEq, Eq)]
struct Fetched {
    models: Vec<ListedModel>,
    truncated: bool,
}

/// Clears a cell's `in_flight` flag when its refresh task ends, however it
/// ends: completion, a panic unwinding out of the future or the future being
/// dropped (runtime shutdown). Without it a dropped fetch would leave the cell
/// "in flight" for the life of the process (#6296).
struct InFlightGuard {
    catalog: Arc<LiveCatalog>,
    cell: (Backend, String),
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if let Some(cell) = self.catalog.cells().get_mut(&self.cell) {
            cell.in_flight = false;
        }
    }
}

/// The cache of every backend's last list, per credential key (a keyed digest,
/// see `live_credential_key`).
pub struct LiveCatalog {
    endpoints: Endpoints,
    /// Keys the credential digest. `None` when the OS random source failed:
    /// a keyed credential is then not cached at all (never a weaker key).
    /// Process memory only; never logged, serialized or exposed.
    pepper: Option<Pepper>,
    cells: Mutex<HashMap<(Backend, String), Cell>>,
}

static GLOBAL: LazyLock<Arc<LiveCatalog>> = LazyLock::new(|| LiveCatalog::new(global_endpoints()));

#[cfg(not(any(test, feature = "test-seam")))]
fn global_endpoints() -> Endpoints {
    Endpoints::production()
}

/// Test builds never reach a real provider through the daemon's catalog:
/// every list URL is a closed loopback port, so a fetch fails at once.
#[cfg(any(test, feature = "test-seam"))]
fn global_endpoints() -> Endpoints {
    let closed = "http://127.0.0.1:9".to_string();
    Endpoints {
        inception: closed.clone(),
        anthropic: closed.clone(),
        openai: closed.clone(),
        ollama: closed,
    }
}

/// Install `models` as `backend`'s last good list in the daemon's catalog
/// under the cell label `key` (tests only; a label, not a credential digest).
#[cfg(any(test, feature = "test-seam"))]
pub fn install_global_list_for_test(backend: Backend, key: &str, models: Vec<ListedModel>) {
    let mut cells = GLOBAL.cells();
    let cell = cells.entry((backend, key.to_string())).or_default();
    cell.ok = Some((Arc::new(models), Utc::now(), Instant::now()));
    cell.fail = None;
}

/// The daemon's catalog.
#[must_use]
pub fn global() -> Arc<LiveCatalog> {
    Arc::clone(&GLOBAL)
}

/// The context window the last good list of any backend reported for exactly
/// `model`, with its fetch time. Never fetches.
#[must_use]
pub fn cached_context_window(model: &str) -> Option<(Backend, u64, DateTime<Utc>)> {
    GLOBAL.cached_context_window(model)
}

impl LiveCatalog {
    #[must_use]
    pub fn new(endpoints: Endpoints) -> Arc<Self> {
        let pepper = Pepper::generate();
        if pepper.is_none() {
            tracing::warn!(
                "no OS randomness for the Harness model-list cache key; \
                 keyed backends are not cached (#1251)"
            );
        }
        Self::with_pepper(endpoints, pepper)
    }

    fn with_pepper(endpoints: Endpoints, pepper: Option<Pepper>) -> Arc<Self> {
        Arc::new(Self {
            endpoints,
            pepper,
            cells: Mutex::new(HashMap::new()),
        })
    }

    /// The cache key of `secret`: the keyed digest for a credential, `""` for
    /// the keyless local server, and `None` (cache nothing) for a credential
    /// when there is no pepper.
    fn credential_key(&self, secret: Option<&SecretString>) -> Option<String> {
        match secret {
            None => Some(String::new()),
            Some(secret) => self
                .pepper
                .as_ref()
                .map(|pepper| pepper.credential_key(secret.expose())),
        }
    }

    fn cells(&self) -> std::sync::MutexGuard<'_, HashMap<(Backend, String), Cell>> {
        self.cells
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The menu now, from the cache. A backend is part of it when its key
    /// resolves (Ollama when its server has answered once). A list that is
    /// missing, old or failed starts one background fetch (none offline or
    /// outside a Tokio runtime); this call never waits for it.
    pub fn snapshot(self: &Arc<Self>, vault: &VaultHandle, offline: bool) -> HarnessCatalog {
        let mut backends = Vec::new();
        for backend in Backend::ALL {
            let secret = match backend.slot() {
                Some(slot) => {
                    if !vault.resolvable(slot) {
                        continue;
                    }
                    match vault.resolve(slot) {
                        Ok(Some(resolved)) => Some(resolved.secret),
                        _ => continue,
                    }
                }
                None => None,
            };
            if let Some(view) = self.backend_view(backend, secret, offline) {
                backends.push(view);
            }
        }
        HarnessCatalog { backends }
    }

    fn backend_view(
        self: &Arc<Self>,
        backend: Backend,
        secret: Option<SecretString>,
        offline: bool,
    ) -> Option<BackendView> {
        let Some(key) = self.credential_key(secret.as_ref()) else {
            // Fail safe: no key, so no cell and no fetch whose result could be
            // shared with another credential.
            return Some(BackendView {
                backend,
                source: CatalogSource::Unavailable,
                fetched_at: None,
                degraded_reason: Some(REASON_CACHE_UNAVAILABLE),
                models: Arc::new(Vec::new()),
            });
        };
        let now = Instant::now();
        let mut cells = self.cells();
        // One credential per backend: a rotated key drops the old list.
        cells.retain(|(cached, cached_key), _| *cached != backend || *cached_key == key);
        let cell = cells.entry((backend, key.clone())).or_default();
        let due = cell
            .ok
            .as_ref()
            .is_none_or(|(_, _, at)| now.duration_since(*at) >= LIVE_TTL)
            && cell
                .fail
                .is_none_or(|(_, at)| now.duration_since(at) >= FAILURE_BACKOFF);
        if due
            && !offline
            && !cell.in_flight
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            cell.in_flight = true;
            let catalog = Arc::clone(self);
            runtime.spawn(async move { catalog.refresh_tracked(backend, key, secret).await });
        }
        let reason = if offline {
            Some(crate::offline::REASON_OFFLINE)
        } else if let Some((reason, _)) = cell.fail {
            Some(reason)
        } else if cell.ok.is_some() && cell.truncated {
            Some(REASON_TRUNCATED)
        } else {
            None
        };
        let view = match &cell.ok {
            Some((models, fetched_at, _)) => BackendView {
                backend,
                source: if reason.is_some() {
                    CatalogSource::Stale
                } else {
                    CatalogSource::Live
                },
                fetched_at: Some(*fetched_at),
                degraded_reason: reason,
                models: Arc::clone(models),
            },
            // A local server that never answered is simply not offered.
            None if backend == Backend::Ollama => return None,
            None => BackendView {
                backend,
                source: CatalogSource::Unavailable,
                fetched_at: None,
                degraded_reason: Some(reason.unwrap_or(REASON_PENDING)),
                models: Arc::new(Vec::new()),
            },
        };
        Some(view)
    }

    /// [`Self::refresh`] for a cell whose `in_flight` flag the caller set: the
    /// flag is cleared when this future ends or is dropped.
    async fn refresh_tracked(
        self: Arc<Self>,
        backend: Backend,
        key: String,
        secret: Option<SecretString>,
    ) {
        let _guard = InFlightGuard {
            catalog: Arc::clone(&self),
            cell: (backend, key.clone()),
        };
        self.refresh_keyed(backend, key, secret).await;
    }

    /// Fetch `backend`'s list now and record the outcome under `secret`'s
    /// cache key. Without a key (no pepper) nothing is fetched or recorded.
    pub async fn refresh(&self, backend: Backend, secret: Option<SecretString>) {
        if let Some(key) = self.credential_key(secret.as_ref()) {
            self.refresh_keyed(backend, key, secret).await;
        }
    }

    async fn refresh_keyed(&self, backend: Backend, key: String, secret: Option<SecretString>) {
        let outcome = match tokio::time::timeout(
            FETCH_TIMEOUT,
            fetch(&self.endpoints, backend, secret.as_ref()),
        )
        .await
        {
            Ok(outcome) => outcome,
            Err(_) => Err(REASON_TIMEOUT),
        };
        if let Err(reason) = outcome {
            tracing::warn!(
                backend = backend.as_str(),
                reason,
                "Harness model list fetch failed; the menu keeps the last good list"
            );
        }
        let mut cells = self.cells();
        let cell = cells.entry((backend, key)).or_default();
        match outcome {
            Ok(fetched) => {
                cell.ok = Some((Arc::new(fetched.models), Utc::now(), Instant::now()));
                cell.truncated = fetched.truncated;
                cell.fail = None;
            }
            Err(reason) => cell.fail = Some((reason, Instant::now())),
        }
    }

    fn cached_context_window(&self, model: &str) -> Option<(Backend, u64, DateTime<Utc>)> {
        let model = model.trim();
        let backend = Backend::for_model(model)?;
        self.cells()
            .iter()
            .filter(|((cached, _), _)| *cached == backend)
            .find_map(|(_, cell)| {
                let (models, fetched_at, _) = cell.ok.as_ref()?;
                let tokens = models
                    .iter()
                    .find(|listed| listed.id.eq_ignore_ascii_case(model))?
                    .context_window?;
                Some((backend, tokens, *fetched_at))
            })
    }
}

fn http_client() -> Result<reqwest::Client, &'static str> {
    rsi_common::http_client::Client::builder()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .build()
        .map_err(|_| REASON_TRANSPORT)
}

async fn fetch(
    endpoints: &Endpoints,
    backend: Backend,
    secret: Option<&SecretString>,
) -> Result<Fetched, &'static str> {
    let client = http_client()?;
    let url = endpoints.list_url(backend);
    let (models, more_pages) = match backend {
        Backend::Anthropic => fetch_anthropic(&client, &url, secret).await?,
        Backend::Inception | Backend::Openai | Backend::Ollama => {
            // Each request is one `.get(...)…send()` chain (the model-control
            // validator registers a send by the builder in its own item).
            let sent = match backend {
                Backend::Ollama => client.get(&url).send().await,
                _ => {
                    let key = secret.ok_or(REASON_UNAUTHORIZED)?.expose();
                    client.get(&url).bearer_auth(key).send().await
                }
            };
            let body = read_json(sent).await?;
            let models = match backend {
                Backend::Inception => parse_inception(&body)?,
                Backend::Openai => parse_openai(&body)?,
                _ => parse_ollama(&body)?,
            };
            (models, false)
        }
    };
    // An installed-nothing local server is a real, empty answer.
    if models.is_empty() && backend != Backend::Ollama {
        return Err(REASON_EMPTY);
    }
    Ok(cap_models(models, more_pages))
}

/// Keep the first [`MAX_MODELS_PER_BACKEND`] models. The list is truncated
/// when the cap cut entries or the provider has pages left unread: such a list
/// is incomplete and must not decide that a model is absent (#6295).
fn cap_models(mut models: Vec<ListedModel>, more_pages: bool) -> Fetched {
    let truncated = more_pages || models.len() > MAX_MODELS_PER_BACKEND;
    models.truncate(MAX_MODELS_PER_BACKEND);
    Fetched { models, truncated }
}

/// Every page read, and whether the provider has more pages than were read.
async fn fetch_anthropic(
    client: &reqwest::Client,
    url: &str,
    secret: Option<&SecretString>,
) -> Result<(Vec<ListedModel>, bool), &'static str> {
    let secret = secret.ok_or(REASON_UNAUTHORIZED)?;
    let mut models = Vec::new();
    let mut after: Option<String> = None;
    // Same rule as the Harness Anthropic provider: OAuth tokens use Bearer,
    // API keys `x-api-key`.
    let key = secret.expose();
    let (auth_header, auth_value) = if key.starts_with("sk-ant-oat01-") {
        ("authorization", format!("Bearer {key}"))
    } else {
        ("x-api-key", key.to_owned())
    };
    let mut more_pages = false;
    for _ in 0..MAX_ANTHROPIC_PAGES {
        let cursor: Vec<(&str, &str)> = after
            .as_deref()
            .map(|after_id| ("after_id", after_id))
            .into_iter()
            .collect();
        let sent = client
            .get(url)
            .header("anthropic-version", ANTHROPIC_VERSION)
            .header(auth_header, auth_value.as_str())
            .query(&[("limit", "1000")])
            .query(&cursor)
            .send()
            .await;
        let body = read_json(sent).await?;
        let (page, next) = parse_anthropic_page(&body)?;
        models.extend(page);
        more_pages = next.is_some();
        match next {
            Some(next) if models.len() < MAX_MODELS_PER_BACKEND => after = Some(next),
            _ => break,
        }
    }
    Ok((dedup(models), more_pages))
}

/// The bounded JSON body of a sent list request, or the typed failure.
async fn read_json(sent: Result<reqwest::Response, reqwest::Error>) -> Result<Value, &'static str> {
    let response = sent.map_err(|error| {
        if error.is_timeout() {
            REASON_TIMEOUT
        } else {
            REASON_TRANSPORT
        }
    })?;
    let status = response.status();
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        return Err(REASON_UNAUTHORIZED);
    }
    if !status.is_success() {
        return Err(REASON_HTTP_STATUS);
    }
    if response
        .content_length()
        .is_some_and(|declared| declared > MAX_LIST_BODY_BYTES as u64)
    {
        return Err(REASON_OVERSIZE);
    }
    let body = super::bounded_body::read_capped(response.bytes_stream(), MAX_LIST_BODY_BYTES).await;
    if body.truncated {
        return Err(REASON_OVERSIZE);
    }
    serde_json::from_slice(&body.bytes).map_err(|_| REASON_MALFORMED)
}

fn array<'a>(body: &'a Value, field: &str) -> Result<&'a Vec<Value>, &'static str> {
    body.get(field)
        .and_then(Value::as_array)
        .ok_or(REASON_MALFORMED)
}

/// A usable model id: short, no whitespace or control characters.
fn clean_id(id: Option<&str>) -> Option<String> {
    let id = id?.trim();
    (!id.is_empty()
        && id.len() <= MAX_ID_BYTES
        && !id.chars().any(|c| c.is_whitespace() || c.is_control()))
    .then(|| id.to_string())
}

/// A display label without control characters, bounded in length.
fn clean_label(label: &str) -> String {
    label
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_LABEL_CHARS)
        .collect::<String>()
        .trim()
        .to_string()
}

/// A positive context window inside the validated bound.
fn context_tokens(value: Option<&Value>) -> Option<u64> {
    value.and_then(Value::as_u64).filter(|tokens| {
        *tokens > 0 && *tokens <= crate::provider_capabilities::MAX_VALIDATED_CONTEXT_TOKENS
    })
}

fn has_string(value: Option<&Value>, wanted: &str) -> bool {
    value
        .and_then(Value::as_array)
        .is_some_and(|items| items.iter().any(|item| item.as_str() == Some(wanted)))
}

/// First occurrence of each id, case-insensitively. The size cap is applied
/// by [`cap_models`], which records that it cut the list.
fn dedup(models: Vec<ListedModel>) -> Vec<ListedModel> {
    let mut seen = HashSet::new();
    models
        .into_iter()
        .filter(|model| seen.insert(model.id.to_ascii_lowercase()))
        .collect()
}

/// Inception: chat-completions models with tool calling.
fn parse_inception(body: &Value) -> Result<Vec<ListedModel>, &'static str> {
    let models = array(body, "data")?
        .iter()
        .filter(|entry| {
            has_string(entry.get("supported_endpoints"), "chat.completions")
                && has_string(entry.get("supported_features"), "tools")
        })
        .filter_map(|entry| {
            let id = clean_id(entry.get("id").and_then(Value::as_str))?;
            // Routed to Inception only when the compatible table agrees.
            (Backend::for_model(&id) == Some(Backend::Inception)).then_some(())?;
            let name = entry
                .get("name")
                .and_then(Value::as_str)
                .map(|name| name.strip_prefix("Inception: ").unwrap_or(name))
                .map(clean_label)
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| id.clone());
            Some(ListedModel {
                label: format!("{name} (Inception Direct)"),
                context_window: context_tokens(entry.get("context_length")),
                id,
            })
        })
        .collect();
    Ok(dedup(models))
}

/// One Anthropic page and the cursor of the next, if any.
fn parse_anthropic_page(body: &Value) -> Result<(Vec<ListedModel>, Option<String>), &'static str> {
    let models = array(body, "data")?
        .iter()
        .filter(|entry| entry.get("lifecycle").and_then(Value::as_str) != Some("retired"))
        .filter_map(|entry| {
            let id = clean_id(entry.get("id").and_then(Value::as_str))?;
            (Backend::for_model(&id) == Some(Backend::Anthropic)).then_some(())?;
            let name = entry
                .get("display_name")
                .and_then(Value::as_str)
                .map(clean_label)
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| id.clone());
            let deprecated = entry.get("lifecycle").and_then(Value::as_str) == Some("deprecated");
            Some(ListedModel {
                label: if deprecated {
                    format!("{name} (Direct, deprecated)")
                } else {
                    format!("{name} (Direct)")
                },
                context_window: context_tokens(entry.get("max_input_tokens")),
                id,
            })
        })
        .collect();
    let next = (body.get("has_more").and_then(Value::as_bool) == Some(true))
        .then(|| body.get("last_id").and_then(Value::as_str))
        .flatten()
        .map(str::to_string);
    Ok((models, next))
}

/// OpenAI: the ids the Harness routes to OpenAI, newest first, minus the
/// non-chat families.
fn parse_openai(body: &Value) -> Result<Vec<ListedModel>, &'static str> {
    let mut entries: Vec<(i64, String)> = array(body, "data")?
        .iter()
        .filter_map(|entry| {
            let id = clean_id(entry.get("id").and_then(Value::as_str))?;
            let lower = id.to_ascii_lowercase();
            (openai_routed(&id)
                && !OPENAI_NON_CHAT_MARKERS
                    .iter()
                    .any(|marker| lower.contains(marker)))
            .then(|| {
                (
                    entry.get("created").and_then(Value::as_i64).unwrap_or(0),
                    id,
                )
            })
        })
        .collect();
    entries.sort_by(|(a_created, a_id), (b_created, b_id)| {
        b_created.cmp(a_created).then_with(|| a_id.cmp(b_id))
    });
    Ok(dedup(
        entries
            .into_iter()
            .map(|(_, id)| ListedModel {
                label: format!("{id} (Direct)"),
                id,
                context_window: None,
            })
            .collect(),
    ))
}

/// Ollama: every installed model except embedding models, by name.
fn parse_ollama(body: &Value) -> Result<Vec<ListedModel>, &'static str> {
    let mut names: Vec<String> = array(body, "models")?
        .iter()
        .filter_map(|entry| {
            let name = entry
                .get("name")
                .or_else(|| entry.get("model"))
                .and_then(Value::as_str);
            clean_id(name)
        })
        .filter(|name| !name.to_ascii_lowercase().contains("embed"))
        .collect();
    names.sort();
    Ok(dedup(
        names
            .into_iter()
            .filter_map(|name| {
                let id = clean_id(Some(&format!("{OLLAMA_MODEL_PREFIX}{name}")))?;
                Some(ListedModel {
                    label: format!("{name} (Ollama)"),
                    id,
                    context_window: None,
                })
            })
            .collect(),
    ))
}

#[cfg(test)]
#[path = "tests/live_models.rs"]
mod tests;
