use rsi_common::model_control::ModelUsageConfidence;

#[derive(Debug, Clone, Default)]
pub struct ModelCallUsage {
    pub harness_price: Option<(ModelPrice, PriceBasis)>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_creation_tokens: Option<u64>,
    pub cache_creation_5m_tokens: Option<u64>,
    pub cache_creation_1h_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
    pub embedding_input_count: Option<u64>,
    pub wall_time_ms: Option<u64>,
    pub estimated_cost_usd: Option<f64>,
    pub confidence: Option<ModelUsageConfidence>,
}

// #7799: the rows settled from session telemetry; their `input_tokens` is the whole prompt (`resolve_invocation_cost_for_purpose`).
pub const SESSION_LIFECYCLE_PURPOSES: [&str; 3] = [
    "session.launch.fresh",
    "session.continue.resume",
    "session.rotate.child",
];

/// USD per 1M tokens for one model. `cache_read` is `None` when the source
/// documents no cached-input rate; a usage with cache-read tokens then has no
/// sound estimate and resolves to `None` rather than a guess. The optional
/// `cache_write_per_mtok` is the 5-minute Anthropic write rate; existing
/// OpenAI/OpenRouter prices leave it `None`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModelPrice {
    pub input_per_mtok: f64,
    pub output_per_mtok: f64,
    pub cache_read_per_mtok: Option<f64>,
    pub cache_write_per_mtok: Option<f64>,
    pub cache_write_1h_per_mtok: Option<f64>,
}

/// A price the daemon read from OpenRouter's own model discovery (#3154),
/// with the time of the fetch it came from.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DiscoveredPrice {
    pub price: ModelPrice,
    pub fetched_at: chrono::DateTime<chrono::Utc>,
}

/// The prices OpenRouter's own discovery reported, by model id, each with the
/// time of the fetch it came from. A fetch upserts the models it lists, so a
/// narrower catalog query (the picker asks for text models only) never erases a
/// price an earlier, wider one read.
static DISCOVERED_PRICES: parking_lot::RwLock<
    Option<std::collections::HashMap<String, DiscoveredPrice>>,
> = parking_lot::RwLock::new(None);

/// Upsert `prices` fetched at `fetched_at` into the discovered price table.
pub fn publish_discovered_prices(
    prices: impl IntoIterator<Item = (String, ModelPrice)>,
    fetched_at: chrono::DateTime<chrono::Utc>,
) {
    let mut table = DISCOVERED_PRICES.write();
    let table = table.get_or_insert_with(std::collections::HashMap::new);
    for (model, price) in prices {
        table.insert(model, DiscoveredPrice { price, fetched_at });
    }
}

/// The discovered price of `model`, if a catalog fetch listed one.
#[must_use]
pub fn discovered_price(model: &str) -> Option<DiscoveredPrice> {
    DISCOVERED_PRICES.read().as_ref()?.get(model).copied()
}

/// When the newest catalog fetch happened, `None` before the first one.
#[must_use]
pub fn discovered_prices_fetched_at() -> Option<chrono::DateTime<chrono::Utc>> {
    DISCOVERED_PRICES
        .read()
        .as_ref()?
        .values()
        .map(|entry| entry.fetched_at)
        .max()
}

/// Test seam: forget the discovered table so a test sees only [`PRICES`].
#[cfg(any(test, feature = "test-seam"))]
pub fn clear_discovered_prices() {
    *DISCOVERED_PRICES.write() = None;
}

const OPUS_4_PRICE: ModelPrice = ModelPrice {
    input_per_mtok: 5.0,
    output_per_mtok: 25.0,
    cache_read_per_mtok: Some(0.5),
    cache_write_per_mtok: Some(6.25),
    cache_write_1h_per_mtok: Some(10.0),
};

/// Claude Haiku 5.5 standard tier (prompts up to 100K tokens), #6137. Cache
/// reads are 0.1x and 5-minute writes 1.25x of input, as for every Claude model
/// except Opus 5.5 / Fable 5.1 (claude-api skill pricing table, 2026-10-06).
const HAIKU_5_5_PRICE: ModelPrice = ModelPrice {
    input_per_mtok: 0.10,
    output_per_mtok: 0.50,
    cache_read_per_mtok: Some(0.01),
    cache_write_per_mtok: Some(0.125),
    cache_write_1h_per_mtok: Some(0.2),
};

/// Haiku 5.5 rate for one request whose prompt exceeds [`LONG_PROMPT_TOKENS`]:
/// $0.50 / $2.50 per MTok, same cache multipliers.
const HAIKU_5_5_LONG_PROMPT_PRICE: ModelPrice = ModelPrice {
    input_per_mtok: 0.50,
    output_per_mtok: 2.50,
    cache_read_per_mtok: Some(0.05),
    cache_write_per_mtok: Some(0.625),
    cache_write_1h_per_mtok: Some(1.0),
};

/// A single request's prompt above this many tokens (uncached + cache writes +
/// cache reads) is billed at the model's long-prompt tier, where it has one.
const LONG_PROMPT_TOKENS: u64 = 100_000;

/// The rate for one request of `model` with a `prompt_tokens`-token prompt: the
/// long-prompt tier above [`LONG_PROMPT_TOKENS`] where the model has one, else
/// [`price_for_model`]. A discovered (OpenRouter) price always wins. A
/// variable-price router with no reported cost is estimated at its ceiling
/// (#7276, `variable_price`), never at zero.
fn price_for_request(model: &str, prompt_tokens: u64) -> Option<RoutedPrice> {
    let identity = pricing_identity(model);
    if prompt_tokens > LONG_PROMPT_TOKENS
        && identity.price_model == "claude-haiku-5-5"
        && discovered_price(identity.price_model).is_none()
    {
        return Some(RoutedPrice {
            price: identity.route.apply(HAIKU_5_5_LONG_PROMPT_PRICE),
            basis: PriceBasis::Documented,
            route: identity.route,
        });
    }
    routed_list_price(model).or_else(|| {
        super::variable_price::variable_price_ceiling(model).map(|price| RoutedPrice {
            price,
            basis: PriceBasis::VariableCeiling,
            route: PricingRoute::Direct,
        })
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PricingRoute {
    Direct,
    BedrockGlobal,
    BedrockRegional,
}

// #7763: regional endpoints and geo inference profiles cost 10% over global (platform.claude.com claude-in-amazon-bedrock "Regions", read 2026-11-24).
pub const BEDROCK_REGIONAL_PREMIUM: f64 = 1.10;

impl PricingRoute {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::BedrockGlobal => "bedrock_global",
            Self::BedrockRegional => "bedrock_regional",
        }
    }

    #[must_use]
    pub const fn multiplier(self) -> f64 {
        match self {
            Self::Direct | Self::BedrockGlobal => 1.0,
            Self::BedrockRegional => BEDROCK_REGIONAL_PREMIUM,
        }
    }

    fn apply(self, price: ModelPrice) -> ModelPrice {
        let factor = self.multiplier();
        ModelPrice {
            input_per_mtok: price.input_per_mtok * factor,
            output_per_mtok: price.output_per_mtok * factor,
            cache_read_per_mtok: price.cache_read_per_mtok.map(|rate| rate * factor),
            cache_write_per_mtok: price.cache_write_per_mtok.map(|rate| rate * factor),
            cache_write_1h_per_mtok: price.cache_write_1h_per_mtok.map(|rate| rate * factor),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PricingIdentity<'a> {
    pub price_model: &'a str,
    pub route: PricingRoute,
}

#[must_use]
pub fn pricing_identity(model: &str) -> PricingIdentity<'_> {
    let model = model.trim();
    let bedrock_id = model.strip_prefix("bedrock/").unwrap_or(model);
    match rsi_common::bedrock_model::anthropic_model_name(bedrock_id) {
        Some(name) => PricingIdentity {
            price_model: name,
            route: if bedrock_id.starts_with("global.") {
                PricingRoute::BedrockGlobal
            } else {
                PricingRoute::BedrockRegional
            },
        },
        None => PricingIdentity {
            price_model: model,
            route: PricingRoute::Direct,
        },
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PriceBasis {
    Documented,
    Discovered,
    VariableCeiling,
}

impl PriceBasis {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Documented => "documented",
            Self::Discovered => "discovered",
            Self::VariableCeiling => "variable_ceiling",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct RoutedPrice {
    price: ModelPrice,
    basis: PriceBasis,
    route: PricingRoute,
}

fn routed_list_price(model: &str) -> Option<RoutedPrice> {
    let identity = pricing_identity(model);
    let (price, basis) = discovered_price(identity.price_model)
        .map(|entry| (entry.price, PriceBasis::Discovered))
        .or_else(|| {
            PRICES
                .iter()
                .find(|(id, _)| *id == identity.price_model)
                .map(|(_, price)| (*price, PriceBasis::Documented))
        })?;
    Some(RoutedPrice {
        price: identity.route.apply(price),
        basis,
        route: identity.route,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnpricedReason {
    NoModel,
    NoUsage,
    NoDocumentedPrice,
    NoCacheReadRate,
    NoCacheWriteRate,
    SettledWithoutPrice,
}

impl UnpricedReason {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NoModel => "no_model",
            Self::NoUsage => "no_usage",
            Self::NoDocumentedPrice => "no_documented_price",
            Self::NoCacheReadRate => "no_cache_read_rate",
            Self::NoCacheWriteRate => "no_cache_write_rate",
            Self::SettledWithoutPrice => "settled_without_price",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PricingSource {
    ProviderReported,
    LocalFree,
    Estimate {
        basis: PriceBasis,
        route: PricingRoute,
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CostResolution {
    Priced { usd: f64, source: PricingSource },
    Unknown(UnpricedReason),
}

impl CostResolution {
    #[must_use]
    pub const fn usd(self) -> Option<f64> {
        match self {
            Self::Priced { usd, .. } => Some(usd),
            Self::Unknown(_) => None,
        }
    }
}

/// Documented list prices, USD per 1M tokens, keyed by model id.
///
/// Source: OpenRouter `GET https://openrouter.ai/api/v1/models`, fetched
/// 2026-09-24T02:48Z (`pricing.prompt`, `pricing.completion`,
/// `pricing.input_cache_read`, converted per-token -> per-1M).
///
/// OpenAI GPT-6 family (#585): standard-tier list prices (requests up to
/// 272K input tokens; the >272K long-context tier is not applied because an
/// invocation row carries session-cumulative counters, so the standard rate is
/// a floor for very long sessions). Sources, fetched 2026-10-03:
/// <https://www.eesel.ai/blog/gpt-6-sol-pricing>,
/// <https://www.eesel.ai/blog/gpt-6-luna-pricing>,
/// <https://www.llmreference.com/model/gpt-6.1-sol/openai-api>,
/// <https://www.requesty.ai/models/openai/gpt-6-luna>.
///
/// Anthropic Claude (#3383 / laptop #480): standard global API list prices,
/// fetched 2026-10-20 from
/// <https://docs.anthropic.com/en/docs/about-claude/pricing>
/// (redirects to <https://platform.claude.com/docs/en/about-claude/pricing>).
/// #7763: the model-pricing table lists every rate below; a write prices at its reported TTL: 5-minute (1.25x input) or 1-hour (2x input).
/// IDs are from `rsi_common::claude_catalog::CLAUDE_MODEL_CATALOG` plus the
/// Sonnet 5.5 / Haiku 4.5 fallback IDs accepted by the Claude launch path.
/// #7763: a Bedrock Claude id prices as its Anthropic model ([`pricing_identity`]); OpenRouter aliases are not inferred.
///
/// Anthropic token accounting, fetched 2026-10-20:
/// <https://docs.anthropic.com/en/docs/build-with-claude/prompt-caching>
/// (redirects to <https://platform.claude.com/docs/en/build-with-claude/prompt-caching>).
/// On the API, `input_tokens` excludes both cache writes and cache reads; the Claude
/// CLI row (and any session-cumulative row) stores the whole prompt instead, see
/// [`estimate_from_tokens`] (#6137). Opus 5.5 / Sonnet 5.5 / Haiku 5.5 rows: the
/// claude-api skill pricing table, cached 2026-10-06.
///
/// Every unlisted model stays NULL (the store logs an "unpriced" warning at
/// settlement) until a cited price is added here.
const PRICES: &[(&str, ModelPrice)] = &[
    // Inception direct API, USD per million tokens (verified 2026-11-04).
    // https://docs.inceptionlabs.ai/get-started/models
    (
        "mercury-2.5",
        ModelPrice {
            input_per_mtok: 0.20,
            output_per_mtok: 0.75,
            cache_read_per_mtok: Some(0.02),
            cache_write_per_mtok: None,
            cache_write_1h_per_mtok: None,
        },
    ),
    // Mercury 3 (#6290), USD per million tokens, fetched 2026-11-07 from the
    // same page: $0.10 input, $0.35 output, $0.01 cached input, a "50% off at
    // launch" price (regular $0.20 / $0.70 / $0.02). The discount has no end
    // date; raise this row when the page's regular price takes over. The live
    // `GET /v1/models` `pricing` field reads "0" and is not used.
    (
        "mercury-3",
        ModelPrice {
            input_per_mtok: 0.10,
            output_per_mtok: 0.35,
            cache_read_per_mtok: Some(0.01),
            cache_write_per_mtok: None,
            cache_write_1h_per_mtok: None,
        },
    ),
    // #7797: Fable 5.2 is $8 / $40, reads $0.20, writes 1.25x and 2x input (claude-api skill, cached 2026-11-03).
    (
        "claude-fable-5-2",
        ModelPrice {
            input_per_mtok: 8.0,
            output_per_mtok: 40.0,
            cache_read_per_mtok: Some(0.2),
            cache_write_per_mtok: Some(10.0),
            cache_write_1h_per_mtok: Some(16.0),
        },
    ),
    (
        "claude-fable-5-1",
        ModelPrice {
            input_per_mtok: 10.0,
            output_per_mtok: 50.0,
            cache_read_per_mtok: Some(0.25),
            cache_write_per_mtok: Some(12.5),
            cache_write_1h_per_mtok: Some(20.0),
        },
    ),
    (
        "claude-opus-5-5",
        ModelPrice {
            input_per_mtok: 4.0,
            output_per_mtok: 20.0,
            cache_read_per_mtok: Some(0.2),
            cache_write_per_mtok: Some(5.0),
            cache_write_1h_per_mtok: Some(8.0),
        },
    ),
    ("claude-opus-4-8", OPUS_4_PRICE),
    ("claude-opus-4-5", OPUS_4_PRICE),
    (
        "claude-sonnet-5",
        ModelPrice {
            input_per_mtok: 2.0,
            output_per_mtok: 10.0,
            cache_read_per_mtok: Some(0.2),
            cache_write_per_mtok: Some(2.5),
            cache_write_1h_per_mtok: Some(4.0),
        },
    ),
    (
        "claude-haiku-4-5-20251001",
        ModelPrice {
            input_per_mtok: 1.0,
            output_per_mtok: 5.0,
            cache_read_per_mtok: Some(0.1),
            cache_write_per_mtok: Some(1.25),
            cache_write_1h_per_mtok: Some(2.0),
        },
    ),
    // #7763: Sonnet 5.5 cache reads are $0.10 (claude-api skill pricing table, cached 2026-11-03).
    (
        "claude-sonnet-5-5",
        ModelPrice {
            input_per_mtok: 2.0,
            output_per_mtok: 10.0,
            cache_read_per_mtok: Some(0.1),
            cache_write_per_mtok: Some(2.5),
            cache_write_1h_per_mtok: Some(4.0),
        },
    ),
    ("claude-haiku-5-5", HAIKU_5_5_PRICE),
    (
        "claude-haiku-4-5",
        ModelPrice {
            input_per_mtok: 1.0,
            output_per_mtok: 5.0,
            cache_read_per_mtok: Some(0.1),
            cache_write_per_mtok: Some(1.25),
            cache_write_1h_per_mtok: Some(2.0),
        },
    ),
    (
        "gpt-6.1-sol",
        ModelPrice {
            input_per_mtok: 2.0,
            output_per_mtok: 10.0,
            cache_read_per_mtok: Some(0.10),
            cache_write_per_mtok: None,
            cache_write_1h_per_mtok: None,
        },
    ),
    (
        "gpt-6-sol",
        ModelPrice {
            input_per_mtok: 2.0,
            output_per_mtok: 10.0,
            cache_read_per_mtok: Some(0.20),
            cache_write_per_mtok: None,
            cache_write_1h_per_mtok: None,
        },
    ),
    (
        "gpt-6-luna",
        ModelPrice {
            input_per_mtok: 0.10,
            output_per_mtok: 0.50,
            cache_read_per_mtok: Some(0.01),
            cache_write_per_mtok: None,
            cache_write_1h_per_mtok: None,
        },
    ),
    (
        "z-ai/glm-5.3-flashx",
        ModelPrice {
            input_per_mtok: 0.37,
            output_per_mtok: 1.25,
            cache_read_per_mtok: Some(0.09),
            cache_write_per_mtok: None,
            cache_write_1h_per_mtok: None,
        },
    ),
    (
        "z-ai/glm-5.3-flash",
        ModelPrice {
            input_per_mtok: 0.15,
            output_per_mtok: 0.50,
            cache_read_per_mtok: Some(0.03),
            cache_write_per_mtok: None,
            cache_write_1h_per_mtok: None,
        },
    ),
    (
        "deepseek/deepseek-v4.1-flash",
        ModelPrice {
            input_per_mtok: 0.14,
            output_per_mtok: 0.42,
            cache_read_per_mtok: Some(0.0042),
            cache_write_per_mtok: None,
            cache_write_1h_per_mtok: None,
        },
    ),
    // #7269: the id the bench launch grant allows. OpenRouter /api/v1/models, read 2026-11-17:
    // prompt $0.036, completion $0.50, input_cache_read $0.01 per Mtok.
    (
        "deepseek/deepseek-v4.1-flash-1017",
        ModelPrice {
            input_per_mtok: 0.036,
            output_per_mtok: 0.50,
            cache_read_per_mtok: Some(0.01),
            cache_write_per_mtok: None,
            cache_write_1h_per_mtok: None,
        },
    ),
    (
        "qwen/qwen3.8-flash",
        ModelPrice {
            input_per_mtok: 0.15,
            output_per_mtok: 0.47,
            cache_read_per_mtok: Some(0.016),
            cache_write_per_mtok: None,
            cache_write_1h_per_mtok: None,
        },
    ),
    (
        "minimax/minimax-m3",
        ModelPrice {
            input_per_mtok: 0.30,
            output_per_mtok: 1.20,
            cache_read_per_mtok: Some(0.06),
            cache_write_per_mtok: None,
            cache_write_1h_per_mtok: None,
        },
    ),
    (
        "qwen/qwen3-coder-next",
        ModelPrice {
            input_per_mtok: 0.12,
            output_per_mtok: 0.80,
            cache_read_per_mtok: Some(0.07),
            cache_write_per_mtok: None,
            cache_write_1h_per_mtok: None,
        },
    ),
];

/// The price for `model`: the one OpenRouter's own discovery reported (#3154),
/// else the documented list price in [`PRICES`], else `None`. A price is never
/// invented.
pub fn price_for_model(model: &str) -> Option<ModelPrice> {
    routed_list_price(model).map(|routed| routed.price)
}

/// Whether `provider` is the loopback `Local` backend (free by construction).
fn is_local_provider(provider: &str) -> bool {
    provider.eq_ignore_ascii_case("local")
}

fn reported_cost(usage: &ModelCallUsage) -> Option<f64> {
    usage
        .estimated_cost_usd
        .filter(|cost| cost.is_finite() && *cost >= 0.0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheWritesByTtl {
    pub five_minute: u64,
    pub one_hour: u64,
}

impl CacheWritesByTtl {
    // #7763: the undivided total wins; tokens no TTL split names are 5-minute writes, the API default.
    #[must_use]
    pub fn of(usage: &ModelCallUsage) -> Self {
        let split_5m = usage.cache_creation_5m_tokens.unwrap_or(0);
        let split_1h = usage.cache_creation_1h_tokens.unwrap_or(0);
        let total = usage
            .cache_creation_tokens
            .unwrap_or(0)
            .max(split_5m.saturating_add(split_1h));
        let one_hour = split_1h.min(total);
        Self {
            five_minute: total - one_hour,
            one_hour,
        }
    }

    #[must_use]
    pub(crate) const fn total(self) -> u64 {
        self.five_minute.saturating_add(self.one_hour)
    }
}

/// Estimate from token usage with a documented price; `None` without one.
///
/// #7763: list prices uncached input, cache reads, cache writes per TTL ([`CacheWritesByTtl`]) and output.
/// #6137: how `input_tokens` relates to the cache columns depends on the source:
///
/// * OpenAI-compatible (and OpenRouter, even for a routed Claude model):
///   `input_tokens` already includes cached prompt tokens, so uncached input is
///   the difference with the cache reads.
/// * Direct Anthropic API calls (the Harness adapter): `input_tokens` is the
///   uncached remainder only; reads and writes are reported separately.
/// * `full_prompt` Anthropic rows (the Claude CLI, and every session-cumulative
///   row): `input_tokens` is the whole prompt, uncached + writes + reads, so
///   uncached input is `input_tokens - cache_read - cache_creation`.
///
/// Reasoning is already in output. The Haiku 5.5 long-prompt tier is per
/// request, so it applies only to rows that are one request (not
/// `full_prompt`, whose figures sum many requests: the standard rate is a floor
/// there).
fn estimate_from_tokens(
    provider: &str,
    model: &str,
    usage: &ModelCallUsage,
    full_prompt: bool,
) -> CostResolution {
    let (Some(input), Some(output)) = (usage.input_tokens, usage.output_tokens) else {
        return CostResolution::Unknown(UnpricedReason::NoUsage);
    };
    let cache_read = usage.cache_read_tokens.unwrap_or(0);
    let cache_writes = CacheWritesByTtl::of(usage);
    let cache_creation = cache_writes.total();
    let anthropic = pricing_identity(model).price_model.starts_with("claude-")
        && ["Harness", "Claude", "Anthropic", "Bedrock"]
            .iter()
            .any(|name| provider.eq_ignore_ascii_case(name));
    let (uncached_input, prompt_tokens) = if !anthropic {
        (input.saturating_sub(cache_read), input)
    } else if full_prompt {
        let cached = cache_read.saturating_add(cache_creation);
        (input.saturating_sub(cached), 0)
    } else {
        let cached = cache_read.saturating_add(cache_creation);
        (input, input.saturating_add(cached))
    };
    let routed = usage
        .harness_price
        .map(|(price, basis)| RoutedPrice {
            price,
            basis,
            route: PricingRoute::Direct,
        })
        .or_else(|| price_for_request(model, prompt_tokens));
    let Some(routed) = routed else {
        return CostResolution::Unknown(UnpricedReason::NoDocumentedPrice);
    };
    let price = routed.price;
    let cache_read_cost = match (cache_read, price.cache_read_per_mtok) {
        (0, _) => 0.0,
        (tokens, Some(rate)) => tokens as f64 * rate,
        (_, None) => return CostResolution::Unknown(UnpricedReason::NoCacheReadRate),
    };
    let cache_write_cost = if anthropic {
        let five_minute = match (cache_writes.five_minute, price.cache_write_per_mtok) {
            (0, _) => 0.0,
            (tokens, Some(rate)) => tokens as f64 * rate,
            (_, None) => return CostResolution::Unknown(UnpricedReason::NoCacheWriteRate),
        };
        let one_hour = match (cache_writes.one_hour, price.cache_write_1h_per_mtok) {
            (0, _) => 0.0,
            (tokens, Some(rate)) => tokens as f64 * rate,
            (_, None) => return CostResolution::Unknown(UnpricedReason::NoCacheWriteRate),
        };
        five_minute + one_hour
    } else {
        0.0
    };
    let micro_usd = uncached_input as f64 * price.input_per_mtok
        + output as f64 * price.output_per_mtok
        + cache_read_cost
        + cache_write_cost;
    CostResolution::Priced {
        usd: micro_usd / 1_000_000.0,
        source: PricingSource::Estimate {
            basis: routed.basis,
            route: routed.route,
        },
    }
}

/// Whether `provider` is the Claude CLI. Its `input_tokens` is always the whole
/// prompt (`input + cache_creation + cache_read`, `extract_result_metadata`),
/// and its own `total_cost_usd` is not trusted as spend (#6137).
#[must_use]
pub fn is_claude_cli_provider(provider: &str) -> bool {
    provider.eq_ignore_ascii_case("claude")
}

/// Resolve the cost recorded for one settled invocation (module docs).
pub fn resolve_invocation_cost(
    provider: &str,
    model: Option<&str>,
    usage: &ModelCallUsage,
) -> Option<f64> {
    resolve_invocation_cost_for_purpose(provider, model, None, usage)
}

/// [`resolve_invocation_cost`] for a row of known `purpose`: a session-cumulative
/// row carries the whole session's prompt total, which includes its cache
/// tokens for every Anthropic-family provider, not only the CLI.
pub(crate) fn resolve_invocation_cost_for_purpose(
    provider: &str,
    model: Option<&str>,
    purpose: Option<&str>,
    usage: &ModelCallUsage,
) -> Option<f64> {
    resolve_cost(provider, model, purpose, usage).usd()
}

#[must_use]
pub fn resolve_cost(
    provider: &str,
    model: Option<&str>,
    purpose: Option<&str>,
    usage: &ModelCallUsage,
) -> CostResolution {
    if let Some(usd) = reported_cost(usage) {
        return CostResolution::Priced {
            usd,
            source: PricingSource::ProviderReported,
        };
    }
    if is_local_provider(provider) {
        return CostResolution::Priced {
            usd: 0.0,
            source: PricingSource::LocalFree,
        };
    }
    let Some(model) = model else {
        return CostResolution::Unknown(UnpricedReason::NoModel);
    };
    let full_prompt = is_claude_cli_provider(provider)
        || purpose.is_some_and(|purpose| SESSION_LIFECYCLE_PURPOSES.contains(&purpose));
    estimate_from_tokens(provider, model, usage, full_prompt)
}

#[must_use]
pub fn unpriced_reason_for_model(model: Option<&str>) -> UnpricedReason {
    let Some(model) = model else {
        return UnpricedReason::NoModel;
    };
    if price_for_request(model, 0).is_some() {
        UnpricedReason::SettledWithoutPrice
    } else {
        UnpricedReason::NoDocumentedPrice
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mercury_2_5_uses_documented_inception_direct_prices() {
        let price = price_for_model("mercury-2.5").unwrap();
        assert_eq!(price.input_per_mtok, 0.20);
        assert_eq!(price.output_per_mtok, 0.75);
        assert_eq!(price.cache_read_per_mtok, Some(0.02));
        assert_eq!(price.cache_write_per_mtok, None);
        let usage = ModelCallUsage {
            input_tokens: Some(1_000_000),
            output_tokens: Some(1_000_000),
            cache_read_tokens: Some(500_000),
            ..Default::default()
        };
        assert!(
            (resolve_invocation_cost("Harness", Some("mercury-2.5"), &usage).unwrap() - 0.86).abs()
                < 1e-9
        );
        assert_eq!(price_for_model("mercury-unpriced-fixture"), None);
    }

    #[test]
    fn mercury_3_uses_documented_inception_launch_prices() {
        let price = price_for_model("mercury-3").unwrap();
        assert_eq!(price.input_per_mtok, 0.10);
        assert_eq!(price.output_per_mtok, 0.35);
        assert_eq!(price.cache_read_per_mtok, Some(0.01));
        assert_eq!(price.cache_write_per_mtok, None);
        // `mercury-2.5` keeps its own row.
        assert_eq!(price_for_model("mercury-2.5").unwrap().input_per_mtok, 0.20);
    }

    /// #3135: batch 4 (`z-ai/glm-5.3-flash`) failed every launch with `bench_task_cost_unknown`
    /// because the model had no documented price; a bench run needs one to bound a call.
    #[test]
    fn the_glm_flash_bench_model_has_a_documented_price() {
        let price = PRICES
            .iter()
            .find(|(id, _)| *id == "z-ai/glm-5.3-flash")
            .map(|(_, price)| *price)
            .expect("z-ai/glm-5.3-flash is documented");
        assert_eq!(price.input_per_mtok, 0.15);
        assert_eq!(price.output_per_mtok, 0.50);
        assert_eq!(price.cache_read_per_mtok, Some(0.03));
    }

    /// #7269: bench runs of the dated flash id failed every call with `bench_task_cost_unknown`
    /// after a restart because only the undated id was documented and discovery is lazy.
    #[test]
    fn the_dated_deepseek_flash_bench_model_has_a_documented_price() {
        let price = PRICES
            .iter()
            .find(|(id, _)| *id == "deepseek/deepseek-v4.1-flash-1017")
            .map(|(_, price)| *price)
            .expect("deepseek/deepseek-v4.1-flash-1017 is documented");
        assert_eq!(price.input_per_mtok, 0.036);
        assert_eq!(price.output_per_mtok, 0.50);
        assert_eq!(price.cache_read_per_mtok, Some(0.01));
    }

    fn usage(input: u64, output: u64) -> ModelCallUsage {
        ModelCallUsage {
            input_tokens: Some(input),
            output_tokens: Some(output),
            ..ModelCallUsage::default()
        }
    }

    #[test]
    fn harness_settles_at_the_admitted_price_unless_the_provider_reports_cost_9671() {
        let mut call = usage(1_000_000, 1_000_000);
        let model = "minimax/minimax-m3";
        let mut admitted = price_for_model(model).unwrap();
        admitted.input_per_mtok = 0.125;
        admitted.output_per_mtok = 0.25;
        call.harness_price = Some((admitted, PriceBasis::Discovered));
        assert_eq!(
            resolve_cost("Harness", Some(model), None, &call),
            CostResolution::Priced {
                usd: 0.375,
                source: PricingSource::Estimate {
                    basis: PriceBasis::Discovered,
                    route: PricingRoute::Direct
                },
            }
        );
        call.estimated_cost_usd = Some(0.2);
        assert_eq!(
            resolve_invocation_cost("Harness", Some(model), &call),
            Some(0.2)
        );
    }

    #[test]
    fn provider_reported_cost_is_used_verbatim_over_any_estimate() {
        let mut call = usage(1_000_000, 1_000_000);
        call.estimated_cost_usd = Some(0.0123);
        let cost = resolve_invocation_cost("OpenRouter", Some("minimax/minimax-m3"), &call);
        assert_eq!(cost, Some(0.0123));
        // A reported cost is verbatim even when the model has no known price.
        let cost = resolve_invocation_cost("Codex", Some("unpriced-model"), &call);
        assert_eq!(cost, Some(0.0123));
    }

    /// #3154: an estimate uses the price OpenRouter's discovery reported when
    /// there is one, else the documented table; a provider-reported cost still
    /// wins over both.
    #[test]
    fn discovered_price_feeds_the_estimate_and_never_beats_a_reported_cost() {
        let model = "test-3154/discovered-only";
        assert_eq!(price_for_model(model), None);
        assert_eq!(
            resolve_invocation_cost("OpenRouter", Some(model), &usage(1_000_000, 1_000_000)),
            None,
            "an unpriced model stays NULL"
        );
        let at = chrono::DateTime::from_timestamp(1_767_225_600, 0).unwrap();
        publish_discovered_prices(
            [(
                model.to_string(),
                ModelPrice {
                    input_per_mtok: 0.20,
                    output_per_mtok: 0.60,
                    cache_read_per_mtok: Some(0.02),
                    cache_write_per_mtok: None,
                    cache_write_1h_per_mtok: None,
                },
            )],
            at,
        );
        assert_eq!(discovered_price(model).unwrap().fetched_at, at);
        // 1M in at $0.20 + 1M out at $0.60.
        let cost = resolve_invocation_cost("OpenRouter", Some(model), &usage(1_000_000, 1_000_000))
            .unwrap();
        assert!((cost - 0.80).abs() < 1e-9, "{cost}");
        let mut reported = usage(1_000_000, 1_000_000);
        reported.estimated_cost_usd = Some(0.5);
        assert_eq!(
            resolve_invocation_cost("OpenRouter", Some(model), &reported),
            Some(0.5)
        );
        // A later fetch replaces that model's price and keeps the others.
        publish_discovered_prices(
            [(
                model.to_string(),
                ModelPrice {
                    input_per_mtok: 1.0,
                    output_per_mtok: 1.0,
                    cache_read_per_mtok: None,
                    cache_write_per_mtok: None,
                    cache_write_1h_per_mtok: None,
                },
            )],
            at + chrono::Duration::minutes(5),
        );
        assert_eq!(price_for_model(model).unwrap().input_per_mtok, 1.0);
        assert_eq!(
            price_for_model("deepseek/deepseek-v4.1-flash")
                .unwrap()
                .input_per_mtok,
            0.14,
            "a model discovery never listed keeps its documented price"
        );
    }

    #[test]
    fn known_price_estimates_cost_from_tokens() {
        // minimax/minimax-m3: $0.30 in / $1.20 out per 1M tokens.
        let cost = resolve_invocation_cost(
            "OpenRouter",
            Some("minimax/minimax-m3"),
            &usage(2_000_000, 500_000),
        )
        .expect("known price estimates");
        assert!((cost - (0.60 + 0.60)).abs() < 1e-9, "cost was {cost}");
    }

    #[test]
    fn cache_read_tokens_are_billed_at_the_cached_rate_inside_the_prompt() {
        // 1M prompt tokens of which 600k are cache reads at $0.06; 400k plain
        // input at $0.30; 100k output at $1.20.
        let mut call = usage(1_000_000, 100_000);
        call.cache_read_tokens = Some(600_000);
        let cost = resolve_invocation_cost("OpenRouter", Some("minimax/minimax-m3"), &call)
            .expect("known price estimates");
        let expected = 0.4 * 0.30 + 0.6 * 0.06 + 0.1 * 1.20;
        assert!((cost - expected).abs() < 1e-9, "cost was {cost}");
    }

    #[test]
    fn claude_catalog_and_launch_fallbacks_have_complete_prices() {
        let models = rsi_common::claude_catalog::CLAUDE_MODEL_CATALOG
            .iter()
            .map(|spec| spec.id)
            .chain(["claude-sonnet-5-5", "claude-haiku-4-5", "claude-haiku-5-5"]);
        for model in models {
            let price = price_for_model(model).expect(model);
            assert!(price.input_per_mtok > 0.0, "{model}");
            assert!(price.output_per_mtok > 0.0, "{model}");
            assert!(price.cache_read_per_mtok.is_some(), "{model}");
            assert!(price.cache_write_per_mtok.is_some(), "{model}");
        }
    }

    // #1381: input, output, cache read, 5-minute write, 1-hour write per MTok, platform.claude.com/docs/en/about-claude/pricing read 2026-11-29.
    #[test]
    fn anthropic_rows_match_the_published_price_table_1381() {
        let published: [(&str, [f64; 5]); 9] = [
            ("claude-fable-5-2", [8.0, 40.0, 0.20, 10.0, 16.0]),
            ("claude-fable-5-1", [10.0, 50.0, 0.25, 12.5, 20.0]),
            ("claude-opus-5-5", [4.0, 20.0, 0.20, 5.0, 8.0]),
            ("claude-opus-4-8", [5.0, 25.0, 0.50, 6.25, 10.0]),
            ("claude-opus-4-5", [5.0, 25.0, 0.50, 6.25, 10.0]),
            ("claude-sonnet-5-5", [2.0, 10.0, 0.10, 2.5, 4.0]),
            ("claude-sonnet-5", [2.0, 10.0, 0.20, 2.5, 4.0]),
            ("claude-haiku-5-5", [0.10, 0.50, 0.01, 0.125, 0.20]),
            ("claude-haiku-4-5", [1.0, 5.0, 0.10, 1.25, 2.0]),
        ];
        for (model, [input, output, read, write_5m, write_1h]) in published {
            let price = price_for_model(model).expect(model);
            assert_eq!(price.input_per_mtok, input, "{model} input");
            assert_eq!(price.output_per_mtok, output, "{model} output");
            assert_eq!(price.cache_read_per_mtok, Some(read), "{model} cache read");
            assert_eq!(
                price.cache_write_per_mtok,
                Some(write_5m),
                "{model} 5m write"
            );
            assert_eq!(
                price.cache_write_1h_per_mtok,
                Some(write_1h),
                "{model} 1h write"
            );
        }
        let dated = price_for_model("claude-haiku-4-5-20251001").unwrap();
        assert_eq!(dated, price_for_model("claude-haiku-4-5").unwrap());
        assert_eq!(HAIKU_5_5_LONG_PROMPT_PRICE.input_per_mtok, 0.50);
        assert_eq!(HAIKU_5_5_LONG_PROMPT_PRICE.output_per_mtok, 2.50);
        assert_eq!(HAIKU_5_5_LONG_PROMPT_PRICE.cache_read_per_mtok, Some(0.05));
        assert_eq!(
            HAIKU_5_5_LONG_PROMPT_PRICE.cache_write_per_mtok,
            Some(0.625)
        );
        assert_eq!(
            HAIKU_5_5_LONG_PROMPT_PRICE.cache_write_1h_per_mtok,
            Some(1.0)
        );
    }

    #[test]
    fn anthropic_cache_tokens_are_separate_from_plain_input() {
        let mut call = usage(1_000, 500);
        call.cache_creation_tokens = Some(2_000);
        call.cache_read_tokens = Some(6_000);
        for provider in ["Harness", "Anthropic"] {
            let cost = resolve_invocation_cost(provider, Some("claude-sonnet-5"), &call)
                .expect("documented Claude price");
            // .002 input + .005 writes + .0012 reads + .005 output.
            assert!((cost - 0.0132).abs() < 1e-12, "{provider}: {cost}");
        }
        // Absent cache counters mean no cache activity, and zero plain input
        // is valid for a fully cached request.
        let plain = resolve_invocation_cost("Harness", Some("claude-sonnet-5"), &usage(1_000, 500))
            .expect("plain Claude call");
        assert!((plain - 0.007).abs() < 1e-12, "{plain}");
        call.input_tokens = Some(0);
        let cached = resolve_invocation_cost("Harness", Some("claude-sonnet-5"), &call)
            .expect("fully cached Claude call");
        assert!((cached - 0.0112).abs() < 1e-12, "{cached}");
    }

    /// #6137: the PM seat row bccecf7d recorded $14.584 for a turn that costs
    /// about $0.34 at list price. The Claude CLI's `input_tokens` is the whole
    /// prompt, so 1,500,554 - 1,497,817 - 2,727 = 10 tokens are uncached.
    #[test]
    fn claude_cli_issue_6137_row_prices_at_list_not_forty_times_over() {
        let call = ModelCallUsage {
            input_tokens: Some(1_500_554),
            output_tokens: Some(1_327),
            cache_read_tokens: Some(1_497_817),
            cache_creation_tokens: Some(2_727),
            // The CLI's own figure must never decide the row.
            ..ModelCallUsage::default()
        };
        let cost = resolve_invocation_cost("Claude", Some("claude-opus-5-5"), &call)
            .expect("opus 5.5 is priced");
        // 10 x $4 + 1,497,817 x $0.20 + 2,727 x $5 + 1,327 x $20, per 1M.
        let expected = (10.0 * 4.0 + 1_497_817.0 * 0.2 + 2_727.0 * 5.0 + 1_327.0 * 20.0) / 1e6;
        assert!((cost - expected).abs() < 1e-9, "cost was {cost}");
        assert!(
            (cost - 0.34).abs() / 0.34 < 0.05,
            "cost was {cost}, want ~0.34"
        );
        // The same row on a session-cumulative purpose, whatever the provider.
        for provider in ["Claude", "Harness"] {
            let cost = resolve_invocation_cost_for_purpose(
                provider,
                Some("claude-opus-5-5"),
                Some("session.launch.fresh"),
                &call,
            )
            .expect("priced");
            assert!((cost - expected).abs() < 1e-9, "{provider}: {cost}");
        }
    }

    /// The four token classes at list for sonnet-5-5 and haiku-5-5, with the
    /// uncached input derived from the full prompt.
    #[test]
    fn claude_cli_prices_sonnet_and_haiku_5_5_from_the_four_token_classes() {
        let call = ModelCallUsage {
            input_tokens: Some(1_000_000),
            output_tokens: Some(100_000),
            cache_read_tokens: Some(800_000),
            cache_creation_tokens: Some(100_000),
            ..ModelCallUsage::default()
        };
        let sonnet = resolve_invocation_cost("Claude", Some("claude-sonnet-5-5"), &call).unwrap();
        assert!(
            (sonnet - (0.2 + 0.08 + 0.25 + 1.0)).abs() < 1e-9,
            "{sonnet}"
        );
        // 100k uncached x $0.10 + 800k x $0.01 + 100k x $0.125 + 100k x $0.50.
        let haiku = resolve_invocation_cost("Claude", Some("claude-haiku-5-5"), &call).unwrap();
        assert!(
            (haiku - (0.01 + 0.008 + 0.0125 + 0.05)).abs() < 1e-9,
            "{haiku}"
        );
        // A cache total above the prompt never prices negative uncached input.
        let skewed = ModelCallUsage {
            input_tokens: Some(1_000),
            output_tokens: Some(0),
            cache_read_tokens: Some(5_000),
            ..ModelCallUsage::default()
        };
        let cost = resolve_invocation_cost("Claude", Some("claude-sonnet-5-5"), &skewed).unwrap();
        assert!((cost - 5_000.0 * 0.1 / 1e6).abs() < 1e-12, "{cost}");
    }

    /// Haiku 5.5 bills a single request whose prompt exceeds 100K tokens at
    /// $0.50 / $2.50 (cache read $0.05, write $0.625). That is per request: only
    /// a single-call (API-shaped) row applies it.
    #[test]
    fn haiku_5_5_long_prompt_tier_applies_to_a_single_request_over_100k() {
        let one_call = |uncached: u64, read: u64| ModelCallUsage {
            input_tokens: Some(uncached),
            output_tokens: Some(1_000_000),
            cache_read_tokens: Some(read),
            ..ModelCallUsage::default()
        };
        // Prompt = 100,000 exactly: standard tier. 20k x 0.10 + 80k x 0.01 + 1M x 0.50.
        let at = resolve_invocation_cost(
            "Harness",
            Some("claude-haiku-5-5"),
            &one_call(20_000, 80_000),
        )
        .unwrap();
        assert!((at - (0.002 + 0.0008 + 0.5)).abs() < 1e-9, "{at}");
        // Prompt = 100,001: long tier. 20,001 x 0.50 + 80k x 0.05 + 1M x 2.50.
        let over = resolve_invocation_cost(
            "Harness",
            Some("claude-haiku-5-5"),
            &one_call(20_001, 80_000),
        )
        .unwrap();
        assert!((over - (0.010_000_5 + 0.004 + 2.5)).abs() < 1e-9, "{over}");
    }

    /// The Harness estimator (#3383) agrees with the same arithmetic: its direct
    /// Anthropic `input_tokens` is the uncached remainder, so it adds reads and
    /// writes without subtracting them; both shapes price one prompt identically.
    #[test]
    fn harness_and_cli_shapes_price_the_same_prompt_identically() {
        let api_shape = ModelCallUsage {
            input_tokens: Some(10),
            output_tokens: Some(1_327),
            cache_read_tokens: Some(1_497_817),
            cache_creation_tokens: Some(2_727),
            ..ModelCallUsage::default()
        };
        let cli_shape = ModelCallUsage {
            input_tokens: Some(1_500_554),
            ..api_shape.clone()
        };
        let harness =
            resolve_invocation_cost("Harness", Some("claude-opus-5-5"), &api_shape).unwrap();
        let cli = resolve_invocation_cost("Claude", Some("claude-opus-5-5"), &cli_shape).unwrap();
        assert!(
            (harness - cli).abs() < 1e-12,
            "harness {harness} vs cli {cli}"
        );
    }

    #[test]
    fn openrouter_keeps_inclusive_input_accounting_even_for_a_claude_model() {
        let mut call = usage(10_000, 500);
        call.cache_creation_tokens = Some(2_000);
        call.cache_read_tokens = Some(6_000);
        let cost = resolve_invocation_cost("OpenRouter", Some("claude-sonnet-5"), &call)
            .expect("documented price");
        // The existing path bills 4k uncached + 6k cached input + 500 output;
        // cache creation does not add an Anthropic surcharge to this path.
        assert!((cost - 0.0142).abs() < 1e-12, "cost was {cost}");
    }

    #[test]
    fn anthropic_cache_usage_requires_documented_cache_rates() {
        let model = "claude-test-3383-no-cache-rates";
        publish_discovered_prices(
            [(
                model.to_string(),
                ModelPrice {
                    input_per_mtok: 2.0,
                    output_per_mtok: 10.0,
                    cache_read_per_mtok: None,
                    cache_write_per_mtok: None,
                    cache_write_1h_per_mtok: None,
                },
            )],
            chrono::Utc::now(),
        );
        let mut call = usage(1_000, 500);
        let plain = resolve_invocation_cost("Harness", Some(model), &call).unwrap();
        assert!((plain - 0.007).abs() < 1e-12);
        call.cache_creation_tokens = Some(2_000);
        assert_eq!(resolve_invocation_cost("Harness", Some(model), &call), None);
        call.cache_creation_tokens = Some(0);
        call.cache_read_tokens = Some(6_000);
        assert_eq!(resolve_invocation_cost("Harness", Some(model), &call), None);
        call.estimated_cost_usd = Some(0.25);
        assert_eq!(
            resolve_invocation_cost("Harness", Some(model), &call),
            Some(0.25)
        );
    }

    #[test]
    fn unknown_price_stays_null_for_every_provider_path() {
        for (provider, model) in [
            ("Codex", "gpt-6-astra"),
            ("CodexAppServer", "gpt-6-terra"),
            ("Harness", "gpt-5.4"),
            ("Harness", "us.anthropic.claude-unlisted-1-v1:0"),
            ("OpenRouter", "vendor/unpriced-model"),
        ] {
            let cost = resolve_invocation_cost(provider, Some(model), &usage(1000, 1000));
            assert_eq!(cost, None, "{provider}/{model} has no documented price");
        }
        assert_eq!(
            resolve_invocation_cost("Harness", None, &usage(1000, 1000)),
            None
        );
    }

    #[test]
    fn missing_usage_does_not_guess_a_cost() {
        let model = Some("minimax/minimax-m3");
        assert_eq!(
            resolve_invocation_cost("OpenRouter", model, &ModelCallUsage::default()),
            None
        );
        assert!(price_for_model("minimax/minimax-m3").is_some());
    }

    #[test]
    fn codex_gpt_6_1_sol_settles_with_a_documented_price_estimate() {
        // 1M input of which 400k cached, 100k output:
        // 600k*$2 + 400k*$0.10 + 100k*$10 per 1M = 1.2 + 0.04 + 1.0.
        let mut call = usage(1_000_000, 100_000);
        call.cache_read_tokens = Some(400_000);
        for provider in ["Codex", "CodexAppServer"] {
            let cost = resolve_invocation_cost(provider, Some("gpt-6.1-sol"), &call)
                .expect("gpt-6.1-sol is priced");
            assert!((cost - 2.24).abs() < 1e-9, "{provider}: {cost}");
        }
        let luna =
            resolve_invocation_cost("Codex", Some("gpt-6-luna"), &usage(1_000_000, 1_000_000))
                .expect("gpt-6-luna is priced");
        assert!((luna - 0.60).abs() < 1e-9, "{luna}");
    }

    #[test]
    fn local_models_cost_a_real_zero() {
        assert_eq!(
            resolve_invocation_cost("Local", Some("qwen3:14b"), &usage(5000, 700)),
            Some(0.0)
        );
        // Even with no usage at all: free is not unknown.
        assert_eq!(
            resolve_invocation_cost("Local", None, &ModelCallUsage::default()),
            Some(0.0)
        );
    }

    #[test]
    fn negative_or_non_finite_reported_cost_is_ignored() {
        let mut call = usage(1_000_000, 0);
        call.estimated_cost_usd = Some(f64::NAN);
        let cost = resolve_invocation_cost("OpenRouter", Some("minimax/minimax-m3"), &call);
        assert!((cost.expect("non-finite falls back to estimate") - 0.30).abs() < 1e-9);
        call.estimated_cost_usd = Some(-1.0);
        let cost = resolve_invocation_cost("Codex", Some("gpt-6-astra"), &call);
        assert_eq!(cost, None);
    }

    #[test]
    fn bedrock_claude_ids_price_as_their_model_with_the_regional_premium_7763() {
        let opus = price_for_model("claude-opus-5-5").unwrap();
        for (model, route) in [
            (
                "us.anthropic.claude-opus-5-5-v1:0",
                PricingRoute::BedrockRegional,
            ),
            (
                "eu.anthropic.claude-opus-5-5",
                PricingRoute::BedrockRegional,
            ),
            ("anthropic.claude-opus-5-5", PricingRoute::BedrockRegional),
            (
                "bedrock/us.anthropic.claude-opus-5-5-v1:0",
                PricingRoute::BedrockRegional,
            ),
            (
                "global.anthropic.claude-opus-5-5-v1:0",
                PricingRoute::BedrockGlobal,
            ),
            ("claude-opus-5-5", PricingRoute::Direct),
        ] {
            let identity = pricing_identity(model);
            assert_eq!(identity.price_model, "claude-opus-5-5", "{model}");
            assert_eq!(identity.route, route, "{model}");
            let price = price_for_model(model).expect(model);
            let factor = route.multiplier();
            assert!((price.input_per_mtok - opus.input_per_mtok * factor).abs() < 1e-12);
            assert!((price.output_per_mtok - opus.output_per_mtok * factor).abs() < 1e-12);
            assert!(
                (price.cache_read_per_mtok.unwrap() - opus.cache_read_per_mtok.unwrap() * factor)
                    .abs()
                    < 1e-12
            );
            assert!(
                (price.cache_write_per_mtok.unwrap() - opus.cache_write_per_mtok.unwrap() * factor)
                    .abs()
                    < 1e-12
            );
        }
        assert!((PricingRoute::BedrockRegional.multiplier() - 1.10).abs() < 1e-12);
        assert_eq!(
            pricing_identity("claude-haiku-4-5-20251001").route,
            PricingRoute::Direct
        );
        assert_eq!(
            pricing_identity("us.anthropic.claude-haiku-4-5-20251001-v1:0").price_model,
            "claude-haiku-4-5-20251001"
        );
        assert_eq!(price_for_model("us.anthropic.claude-unlisted-1-v1:0"), None);
        assert_eq!(price_for_model("global.openai.gpt-5.6-sol"), None);
    }

    #[test]
    fn claude_code_on_bedrock_cumulative_rows_are_priced_7763() {
        let cli_row = ModelCallUsage {
            input_tokens: Some(1_500_554),
            output_tokens: Some(1_327),
            cache_read_tokens: Some(1_497_817),
            cache_creation_tokens: Some(2_727),
            ..ModelCallUsage::default()
        };
        let direct = resolve_invocation_cost("Claude", Some("claude-opus-5-5"), &cli_row).unwrap();
        for purpose in SESSION_LIFECYCLE_PURPOSES {
            let resolution = resolve_cost(
                "Claude",
                Some("us.anthropic.claude-opus-5-5-v1:0"),
                Some(purpose),
                &cli_row,
            );
            let CostResolution::Priced { usd, source } = resolution else {
                panic!("{purpose}: {resolution:?}");
            };
            assert!((usd - direct * 1.10).abs() < 1e-9, "{purpose}: {usd}");
            assert_eq!(
                source,
                PricingSource::Estimate {
                    basis: PriceBasis::Documented,
                    route: PricingRoute::BedrockRegional,
                }
            );
        }
        let api_row = ModelCallUsage {
            input_tokens: Some(10),
            ..cli_row.clone()
        };
        for provider in ["Harness", "Bedrock"] {
            let global = resolve_invocation_cost(
                provider,
                Some("global.anthropic.claude-opus-5-5"),
                &api_row,
            )
            .unwrap();
            assert!((global - direct).abs() < 1e-9, "{provider}: {global}");
        }
    }

    #[test]
    fn unknown_cost_names_its_reason_and_priced_cost_names_its_source_7763() {
        let bedrock = Some("us.anthropic.claude-opus-5-5-v1:0");
        let mut output_missing = usage(10_000, 0);
        output_missing.output_tokens = None;
        assert_eq!(
            resolve_cost("Claude", bedrock, None, &output_missing),
            CostResolution::Unknown(UnpricedReason::NoUsage)
        );
        assert_eq!(
            resolve_cost("Claude", None, None, &usage(1, 1)),
            CostResolution::Unknown(UnpricedReason::NoModel)
        );
        assert_eq!(
            resolve_cost(
                "Claude",
                Some("us.anthropic.claude-unlisted-1-v1:0"),
                None,
                &usage(1, 1)
            ),
            CostResolution::Unknown(UnpricedReason::NoDocumentedPrice)
        );
        let model = "claude-test-7763-no-cache-rates";
        publish_discovered_prices(
            [(
                model.to_string(),
                ModelPrice {
                    input_per_mtok: 1.0,
                    output_per_mtok: 1.0,
                    cache_read_per_mtok: None,
                    cache_write_per_mtok: None,
                    cache_write_1h_per_mtok: None,
                },
            )],
            chrono::Utc::now(),
        );
        let mut reads = usage(10, 10);
        reads.cache_read_tokens = Some(5);
        assert_eq!(
            resolve_cost("Harness", Some(model), None, &reads),
            CostResolution::Unknown(UnpricedReason::NoCacheReadRate)
        );
        let mut writes = usage(10, 10);
        writes.cache_creation_tokens = Some(5);
        assert_eq!(
            resolve_cost("Harness", Some(model), None, &writes),
            CostResolution::Unknown(UnpricedReason::NoCacheWriteRate)
        );
        assert!(matches!(
            resolve_cost("Harness", Some(model), None, &usage(10, 10)),
            CostResolution::Priced {
                source: PricingSource::Estimate {
                    basis: PriceBasis::Discovered,
                    route: PricingRoute::Direct
                },
                ..
            }
        ));
        let mut reported = usage(10, 10);
        reported.estimated_cost_usd = Some(0.5);
        assert_eq!(
            resolve_cost(
                "Claude",
                Some("us.anthropic.claude-unlisted-1-v1:0"),
                None,
                &reported
            ),
            CostResolution::Priced {
                usd: 0.5,
                source: PricingSource::ProviderReported
            }
        );
        assert_eq!(
            resolve_cost("Local", None, None, &ModelCallUsage::default()),
            CostResolution::Priced {
                usd: 0.0,
                source: PricingSource::LocalFree
            }
        );
        assert_eq!(
            unpriced_reason_for_model(Some("us.anthropic.claude-unlisted-1-v1:0")),
            UnpricedReason::NoDocumentedPrice
        );
        assert_eq!(
            unpriced_reason_for_model(Some("us.anthropic.claude-opus-5-5-v1:0")),
            UnpricedReason::SettledWithoutPrice
        );
        assert_eq!(unpriced_reason_for_model(None), UnpricedReason::NoModel);
    }
}
