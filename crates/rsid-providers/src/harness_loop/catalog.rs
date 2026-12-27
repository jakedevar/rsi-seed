use std::collections::{BTreeMap, HashSet};
use std::sync::LazyLock;

use super::RouteRefusal;
use rsid_store::model_control::{
    ModelPrice, PriceBasis, discovered_price, is_variable_price_model, variable_price_ceiling,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Clone, Deserialize, Serialize, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[serde(transparent)]
pub(super) struct Slot(pub String);

type Check<T> = Result<T, RouteRefusal>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Routes {
    version: u32,
    routes: Vec<Route>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Route {
    pub id: String,
    pub display_name: String,
    pub dialect: Dialect,
    pub endpoint: String,
    pub slot: Slot,
    #[serde(skip)]
    pub fixture: bool,
    #[serde(skip)]
    pub unavailable: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Dialect {
    ChatCompletions,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Profiles {
    version: u32,
    prompts: BTreeMap<String, String>,
    profiles: Vec<Profile>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Profile {
    pub id: String,
    pub model: String,
    pub enabled: bool,
    pub route: String,
    pub prompt: String,
    pub tools: Vec<Tool>,
    pub tool_format: Format,
    pub token_field: TokenField,
    pub context_tokens: u64,
    pub compact_tokens: u64,
    pub output_tokens: u32,
    pub recovery_output_tokens: u32,
    pub iterations: u32,
    pub tool_output_bytes: usize,
    usd_per_mtok: Option<Price>,
    bound: Bound,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Format {
    NativeFunction,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum TokenField {
    MaxTokens,
    MaxCompletionTokens,
}

#[derive(Deserialize, Serialize, Eq, PartialEq, Hash)]
#[serde(rename_all = "snake_case")]
pub(super) enum Tool {
    ReadFile,
    WriteFile,
    FileEdit,
    ApplyPatch,
    ListFiles,
    Grep,
    Glob,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Policy {
    version: u32,
    enabled_routes: Vec<String>,
    denied_vendor_families: Vec<String>,
    bound: Bound,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Price {
    input: f64,
    output: f64,
    cache_read: Option<f64>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Bound {
    input: f64,
    output: f64,
}

fn rate(value: f64) -> bool {
    value.is_finite() && value >= 0.0
}

impl Bound {
    fn valid(&self) -> bool {
        rate(self.input) && rate(self.output)
    }
    fn covers(&self, price: ModelPrice) -> bool {
        price.input_per_mtok <= self.input
            && price.output_per_mtok <= self.output
            && price.cache_read_per_mtok.is_none_or(|v| v <= self.input)
    }
}

impl Profile {
    pub fn price(&self) -> Option<(ModelPrice, PriceBasis)> {
        if is_variable_price_model(&self.model) {
            return variable_price_ceiling(&self.model).map(|p| (p, PriceBasis::VariableCeiling));
        }
        let model = crate::openrouter::harness_model_id(&self.model).unwrap_or(&self.model);
        if let Some(entry) = discovered_price(model) {
            return Some((entry.price, PriceBasis::Discovered));
        }
        let p = self.usd_per_mtok.as_ref()?;
        Some((
            ModelPrice {
                input_per_mtok: p.input,
                output_per_mtok: p.output,
                cache_read_per_mtok: p.cache_read,
                cache_write_per_mtok: None,
                cache_write_1h_per_mtok: None,
            },
            PriceBasis::Documented,
        ))
    }
}

pub(super) struct Catalog {
    pub(super) routes: Vec<Route>,
    profiles: Vec<Profile>,
    policy: Policy,
}

#[derive(Clone, Copy)]
pub(super) struct Selection<'a> {
    pub profile: &'a Profile,
    pub route: &'a Route,
    pub price: (ModelPrice, PriceBasis),
}

impl Selection<'_> {
    pub fn event(&self) -> super::StreamEvent {
        fn digest(value: &impl Serialize) -> String {
            hex::encode(Sha256::digest(
                serde_json::to_vec(&(1, value)).expect("validated catalog entry"),
            ))
        }
        super::StreamEvent {
            event_type: rsid_harness::profile::PROFILE_SELECTED_EVENT.into(),
            data: serde_json::json!({
                "profile":{"id":self.profile.id,"family":self.profile.id,"revision":1,"digest":digest(self.profile)},
                "route":{"id":self.route.id,"digest":digest(self.route)},
                "reason":self.route.display_name,
            }),
        }
    }
}

fn parse<T: serde::de::DeserializeOwned>(src: &str, code: &'static str) -> Check<T> {
    serde_json::from_str(src).map_err(|e| RouteRefusal::new(code, e.to_string()))
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && !id.chars().any(|c| c.is_control() || c.is_whitespace())
}

fn valid_endpoint(route: &Route) -> bool {
    let raw = &route.endpoint;
    let Ok(url) = reqwest::Url::parse(raw) else {
        return false;
    };
    let Some((_, rest)) = raw.split_once("://") else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or_default();
    !authority.is_empty()
        && !authority.contains('@')
        && !raw.contains('\\')
        && valid_id(raw)
        && url.has_host()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
        && (url.scheme() == "https"
            || (route.fixture
                && url.scheme() == "http"
                && url.host_str().is_some_and(|h| {
                    h.trim_matches(['[', ']'])
                        .parse::<std::net::IpAddr>()
                        .is_ok_and(|ip| ip.is_loopback())
                })))
}

impl Catalog {
    #[cfg(any(test, not(any(feature = "test-seam", feature = "harness-fixture"))))]
    fn load(routes: &str, profiles: &str, policy: &str) -> Check<Self> {
        let routes: Routes = parse(routes, "harness_routes_malformed")?;
        let profiles: Profiles = parse(profiles, "harness_profiles_malformed")?;
        let policy: Policy = parse(policy, "harness_policy_malformed")?;
        Self::validate(routes, profiles, policy)
    }

    fn validate(routes: Routes, mut profiles: Profiles, policy: Policy) -> Check<Self> {
        if [routes.version, profiles.version, policy.version] != [1; 3] {
            return Err(RouteRefusal::new(
                "harness_catalog_version",
                "expected version 1",
            ));
        }
        let mut ids = HashSet::new();
        let mut slots = HashSet::new();
        for r in &routes.routes {
            if !valid_id(&r.slot.0)
                || !slots.insert(&r.slot)
                || !valid_id(&r.id)
                || !ids.insert(&r.id)
                || r.display_name.trim().is_empty()
            {
                return Err(RouteRefusal::new("harness_routes_malformed", &r.id));
            }
            if !valid_endpoint(r) {
                return Err(RouteRefusal::new("harness_endpoint_invalid", &r.id));
            }
        }
        if !policy.bound.valid()
            || policy.enabled_routes.iter().any(|id| !ids.contains(id))
            || policy.denied_vendor_families.iter().any(|id| !valid_id(id))
        {
            return Err(RouteRefusal::new(
                "harness_policy_malformed",
                "invalid bound, vendor or route",
            ));
        }
        let mut models = HashSet::new();
        let mut names = HashSet::new();
        for p in &mut profiles.profiles {
            if !ids.contains(&p.route) {
                return Err(RouteRefusal::new("harness_route_unknown", &p.route));
            }
            if !valid_id(&p.model)
                || !valid_id(&p.id)
                || !models.insert(&p.model)
                || !names.insert(&p.id)
                || p.tools.iter().collect::<HashSet<_>>().len() != p.tools.len()
                || p.context_tokens == 0
                || p.compact_tokens == 0
                || p.iterations == 0
                || p.output_tokens == 0
                || p.recovery_output_tokens < p.output_tokens
                || p.tool_output_bytes == 0
                || !p.bound.valid()
                || p.usd_per_mtok.as_ref().is_some_and(|v| {
                    !rate(v.input) || !rate(v.output) || !v.cache_read.is_none_or(rate)
                })
            {
                return Err(RouteRefusal::new("harness_profiles_malformed", &p.id));
            }
            p.prompt = profiles
                .prompts
                .get(&p.prompt)
                .filter(|s| !s.trim().is_empty() && !s.contains('\0'))
                .ok_or_else(|| RouteRefusal::new("harness_prompt_invalid", &p.id))?
                .clone();
        }
        Ok(Self {
            routes: routes.routes,
            profiles: profiles.profiles,
            policy,
        })
    }

    fn route(&self, p: &Profile) -> &Route {
        self.routes
            .iter()
            .find(|r| r.id == p.route)
            .expect("validated route")
    }

    pub fn menu(&self) -> Vec<(String, String)> {
        self.profiles
            .iter()
            .filter(|p| p.enabled)
            .map(|p| {
                (
                    p.model.clone(),
                    format!("{} ({})", p.model, self.route(p).display_name),
                )
            })
            .collect()
    }

    pub fn select(
        &self,
        model: Option<&str>,
        price: impl FnOnce(&Profile) -> Option<(ModelPrice, PriceBasis)>,
    ) -> Check<Selection<'_>> {
        let model = model.filter(|s| !s.trim().is_empty()).ok_or_else(|| {
            RouteRefusal::new(
                "harness_model_required",
                "name the model: the Harness has no default",
            )
        })?;
        let p = self
            .profiles
            .iter()
            .find(|p| p.enabled && p.model == model)
            .ok_or_else(|| {
                RouteRefusal::new(
                    "harness_model_not_approved",
                    format!("`{model}` is not an approved Harness model"),
                )
            })?;
        let route = self.route(p);
        if !self.policy.enabled_routes.contains(&route.id) {
            return Err(RouteRefusal::new("harness_route_disabled", &route.id));
        }
        let vendor = crate::openrouter::harness_model_id(model)
            .unwrap_or(model)
            .split('/')
            .next()
            .unwrap_or_default();
        let family = |id: &str| {
            rsi_common::model_utils::vendor_family(rsi_common::types::SessionProvider::Harness, id)
        };
        if self.policy.denied_vendor_families.iter().any(|v| {
            v.eq_ignore_ascii_case(vendor)
                || family(model).is_some_and(|f| Some(f) == family(&format!("{v}/")))
        }) {
            return Err(RouteRefusal::new("harness_vendor_policy_refused", model));
        }
        let (price, basis) = price(p)
            .filter(|(p, _)| {
                rate(p.input_per_mtok)
                    && rate(p.output_per_mtok)
                    && p.cache_read_per_mtok.is_none_or(rate)
            })
            .ok_or_else(|| {
                RouteRefusal::new(
                    "harness_price_unknown",
                    format!("`{model}` has no known price, so its spend cannot be bounded"),
                )
            })?;
        if !p.bound.covers(price) || !self.policy.bound.covers(price) {
            return Err(RouteRefusal::new(
                "harness_price_too_high",
                format!("`{model}` now costs more than an approved Harness model may"),
            ));
        }
        Ok(Selection {
            profile: p,
            route,
            price: (price, basis),
        })
    }
}

const ROUTES: &str = include_str!("../../assets/harness/routes.json");
const PROFILES: &str = include_str!("../../assets/harness/profiles.json");
const POLICY: &str = include_str!("../../assets/harness/policy.json");

fn embedded() -> Check<Catalog> {
    #[cfg(not(any(test, feature = "test-seam", feature = "harness-fixture")))]
    return Catalog::load(ROUTES, PROFILES, POLICY);
    #[cfg(any(test, feature = "test-seam", feature = "harness-fixture"))]
    fixture()
}

#[cfg(any(test, feature = "test-seam", feature = "harness-fixture"))]
fn fixture() -> Check<Catalog> {
    use super::endpoint;
    let mut routes: Routes = parse(ROUTES, "harness_routes_malformed")?;
    let mut profiles: Profiles = parse(PROFILES, "harness_profiles_malformed")?;
    let mut policy: Policy = parse(POLICY, "harness_policy_malformed")?;
    let url = rsi_common::identity::env_var(endpoint::URL_ENV).ok();
    for route in &mut routes.routes {
        if !valid_endpoint(route) {
            return Err(RouteRefusal::new("harness_endpoint_invalid", &route.id));
        }
        route.fixture = true;
        route.unavailable = url.is_none();
        if let Some(raw) = &url {
            route.endpoint = endpoint::loopback(raw)
                .ok_or_else(|| RouteRefusal::new("harness_endpoint_invalid", &route.id))?;
        }
    }
    if let Ok(raw) = rsi_common::identity::env_var("SEED_HARNESS_FIXTURE_ALT_URL") {
        let extra: Routes = parse(
            include_str!("../../assets/harness/fixture/routes.json"),
            "harness_routes_malformed",
        )?;
        let other: Profiles = parse(
            include_str!("../../assets/harness/fixture/profiles.json"),
            "harness_profiles_malformed",
        )?;
        if extra.version != 1 || other.version != 1 {
            return Err(RouteRefusal::new(
                "harness_catalog_version",
                "expected fixture version 1",
            ));
        }
        for mut route in extra.routes {
            route.fixture = true;
            if !valid_endpoint(&route) || endpoint::loopback(&route.endpoint).is_none() {
                return Err(RouteRefusal::new("harness_endpoint_invalid", &route.id));
            }
            route.endpoint = endpoint::loopback(&raw)
                .ok_or_else(|| RouteRefusal::new("harness_endpoint_invalid", &route.id))?;
            policy.enabled_routes.push(route.id.clone());
            routes.routes.push(route);
        }
        profiles.profiles.extend(other.profiles);
        profiles.prompts.extend(other.prompts);
    }
    Catalog::validate(routes, profiles, policy)
}

#[cfg(test)]
pub(super) fn shipped() -> Catalog {
    Catalog::load(ROUTES, PROFILES, POLICY).expect("shipped catalog")
}

static CATALOG: LazyLock<Check<Catalog>> = LazyLock::new(embedded);

pub(super) fn get() -> Check<&'static Catalog> {
    CATALOG.as_ref().map_err(Clone::clone)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn files() -> Value {
        let read = |s| serde_json::from_str::<Value>(s).unwrap();
        json!({"routes":read(ROUTES),"profiles":read(PROFILES),"policy":read(POLICY)})
    }

    fn load(v: &Value) -> Check<Catalog> {
        Catalog::load(
            &v["routes"].to_string(),
            &v["profiles"].to_string(),
            &v["policy"].to_string(),
        )
    }

    #[test]
    fn malformed_catalog_is_refused_by_name_9671() {
        for (path, value, code) in [
            (
                "/routes/routes/0/slot",
                json!(""),
                "harness_routes_malformed",
            ),
            (
                "/routes/routes/0/dialect",
                json!("unknown"),
                "harness_routes_malformed",
            ),
            (
                "/profiles/profiles/0/tool_format",
                json!("xml"),
                "harness_profiles_malformed",
            ),
            (
                "/profiles/profiles/0/tools/0",
                json!("shell"),
                "harness_profiles_malformed",
            ),
            (
                "/profiles/profiles/0/bound/input",
                json!(-1),
                "harness_profiles_malformed",
            ),
            (
                "/profiles/profiles/0/route",
                json!("gone"),
                "harness_route_unknown",
            ),
            (
                "/profiles/profiles/0/prompt",
                json!("gone"),
                "harness_prompt_invalid",
            ),
            (
                "/profiles/profiles/0/output_tokens",
                json!(0),
                "harness_profiles_malformed",
            ),
            (
                "/profiles/profiles/0/recovery_output_tokens",
                json!(0),
                "harness_profiles_malformed",
            ),
            (
                "/profiles/profiles/0/recovery_output_tokens",
                json!(8191),
                "harness_profiles_malformed",
            ),
            (
                "/policy/bound/output",
                json!(-1),
                "harness_policy_malformed",
            ),
            (
                "/policy/bound/output",
                json!("NaN"),
                "harness_policy_malformed",
            ),
            ("/policy/version", json!(2), "harness_catalog_version"),
        ] {
            let mut v = files();
            *v.pointer_mut(path).unwrap() = value;
            assert_eq!(load(&v).err().unwrap().code, code, "{path}");
        }
        for (file, code) in [
            ("routes", "harness_routes_malformed"),
            ("profiles", "harness_profiles_malformed"),
            ("policy", "harness_policy_malformed"),
        ] {
            let mut v = files();
            v[file]["unknown"] = json!(true);
            assert_eq!(load(&v).err().unwrap().code, code);
        }
        assert!(Catalog::load(ROUTES, PROFILES, &POLICY.replace("1.5", "1e500")).is_err());
        for url in [
            "ftp://example.org",
            "https://",
            "http://example.org",
            "https://user:pass@example.org",
            "https://@example.org",
            "https://example.org/?k=1",
            "https://example.org/#f",
            "http://127.0.0.1/v1",
        ] {
            let mut v = files();
            v["routes"]["routes"][0]["endpoint"] = json!(url);
            assert_eq!(
                load(&v).err().unwrap().code,
                "harness_endpoint_invalid",
                "{url}"
            );
        }
        let mut v = files();
        v["routes"]["routes"][0]["slot"] = json!("custom-slot");
        assert!(load(&v).is_ok());
        v["routes"]["routes"][0]["endpoint"] = json!("http://192.0.2.1/v1");
        assert_eq!(load(&v).err().unwrap().code, "harness_endpoint_invalid");
    }

    #[test]
    fn discovery_overrides_profile_and_can_close_the_route_9671() {
        let mut v = files();
        let model = "test/discovered-9671";
        v["profiles"]["profiles"][0]["model"] = json!(model);
        let catalog = load(&v).unwrap();
        let (mut price, basis) = catalog.select(Some(model), Profile::price).unwrap().price;
        assert_eq!(basis, PriceBasis::Documented);
        price.input_per_mtok = 0.51;
        rsid_store::model_control::publish_discovered_prices(
            [(model.to_owned(), price)],
            chrono::Utc::now(),
        );
        assert_eq!(
            catalog
                .select(Some(model), Profile::price)
                .err()
                .unwrap()
                .code,
            "harness_price_too_high"
        );
    }

    #[test]
    fn explicit_approval_and_both_bounds_apply_9671() {
        for (path, value, code, detail_part) in [
            (
                "/policy/enabled_routes",
                json!([]),
                "harness_route_disabled",
                "openrouter",
            ),
            (
                "/profiles/profiles/0/enabled",
                json!(false),
                "harness_model_not_approved",
                "is not an approved Harness model",
            ),
            (
                "/profiles/profiles/0/usd_per_mtok",
                Value::Null,
                "harness_price_unknown",
                "has no known price, so its spend cannot be bounded",
            ),
            (
                "/profiles/profiles/0/bound/input",
                json!(0.1),
                "harness_price_too_high",
                "now costs more than an approved Harness model may",
            ),
            (
                "/policy/bound/output",
                json!(0.3),
                "harness_price_too_high",
                "now costs more than an approved Harness model may",
            ),
            (
                "/profiles/profiles/0/usd_per_mtok/output",
                json!(1.51),
                "harness_price_too_high",
                "now costs more than an approved Harness model may",
            ),
            (
                "/policy/denied_vendor_families",
                json!(["z-ai"]),
                "harness_vendor_policy_refused",
                "z-ai/glm-5.3-flash",
            ),
        ] {
            let mut v = files();
            *v.pointer_mut(path).unwrap() = value;
            let catalog = load(&v).unwrap();
            let model = &catalog.profiles[0].model;
            let refused = catalog.select(Some(model), Profile::price).err().unwrap();
            assert_eq!(refused.code, code, "{path}");
            assert!(
                refused.detail.contains(detail_part),
                "{path}: {}",
                refused.detail
            );
        }
        let mut v = files();
        let model = "anthropic/fictional";
        v["profiles"]["profiles"][0]["model"] = json!(model);
        assert!(
            load(&v)
                .unwrap()
                .select(Some(model), Profile::price)
                .is_ok()
        );
        v["policy"]["denied_vendor_families"] = json!(["anthropic"]);
        assert_eq!(
            load(&v)
                .unwrap()
                .select(Some(model), Profile::price)
                .err()
                .unwrap()
                .code,
            "harness_vendor_policy_refused"
        );
    }
}
