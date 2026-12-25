//! Provider resource identities and plan-window facts, independent of the store.
use crate::types::SessionProvider;
use chrono::{DateTime, Utc};
use uuid::Uuid;

pub const CODEX_USAGE_LIMIT_STOP_REASON: &str = "provider_error:codex_usage_limit";
/// Closed stop reason of a Claude turn the provider refused because the
/// account's plan usage limit (five-hour session, weekly, ...) is spent
/// (#6860). Automated continuations of every session on that account are held
/// until the reset (`store::provider_exhaustion`); the provider's own
/// `terminal_reason` is kept as reported.
pub const PROVIDER_USAGE_LIMIT_STOP_REASON: &str = "provider_usage_limit";

/// Whether `reason` is a typed usage-limit stop reason (Claude or Codex).
pub fn is_usage_limit_stop_reason(reason: &str) -> bool {
    reason == PROVIDER_USAGE_LIMIT_STOP_REASON || reason == CODEX_USAGE_LIMIT_STOP_REASON
}
const REFUSAL_ID_LIMIT: usize = 16;

/// The population the operator's resource snapshot and concurrency cap share.
pub const ACTIVE_BASIS: &str = "live leaf sessions (Starting, Running, WaitingApproval or a running \
     admitted model call) and rotation reservations in this manager's cohort; the manager's own \
     seat lineage (current tip, a rotating-out predecessor, a succession candidate) is listed in \
     excluded_manager_seat_ids and not counted";

pub fn provider_counts(
    active: &std::collections::BTreeMap<Uuid, ResourceProviders>,
) -> std::collections::BTreeMap<String, usize> {
    let mut counts = std::collections::BTreeMap::new();
    for provider in active.values().flat_map(|providers| providers.iter()) {
        *counts.entry(format!("{provider:?}")).or_default() += 1;
    }
    counts
}

/// Nonsecret dispatch inputs frozen before first admission. Model reports are
/// display metadata; later invocations restore this endpoint and, when a model
/// report would change providers, the original model spelling as well.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SessionResourceRoute {
    pub runtime: SessionProvider,
    pub model: Option<String>,
    pub base_url: Option<String>,
    /// Inline endpoints retain only their origin for resource classification.
    /// Their full dispatch endpoint is launch-only and cannot be resumed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub endpoint_origin_only: bool,
    /// The launch URL carried userinfo or a query that was deliberately omitted.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub requires_endpoint_credential: bool,
    /// The pre-upgrade route is unknown: reserve runtime and Bedrock together.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub legacy_ambiguous: bool,
}

/// Saved endpoints retain their path; inline endpoints must also use
/// `endpoint_origin` before persistence. Refusals never echo the input URL.
pub fn nonsecret_endpoint(raw: &str) -> Result<(String, bool), &'static str> {
    let mut url = url::Url::parse(raw).map_err(|_| "custom_provider_endpoint_invalid")?;
    if url.host_str().is_none() || !matches!(url.scheme(), "http" | "https") {
        return Err("custom_provider_endpoint_invalid");
    }
    if url.fragment().is_some() {
        return Err(
            "custom_provider_endpoint_fragment_unsupported: remove the endpoint fragment before launch",
        );
    }
    let credential =
        !url.username().is_empty() || url.password().is_some() || url.query().is_some();
    url.set_username("")
        .map_err(|_| "custom_provider_endpoint_invalid")?;
    url.set_password(None)
        .map_err(|_| "custom_provider_endpoint_invalid")?;
    url.set_query(None);
    url.set_fragment(None);
    Ok((url.into(), credential))
}

/// No path, userinfo, query or fragment from an inline endpoint is durable.
pub fn endpoint_origin(raw: &str) -> Result<String, &'static str> {
    let (endpoint, _) = nonsecret_endpoint(raw)?;
    let url = url::Url::parse(&endpoint).map_err(|_| "custom_provider_endpoint_invalid")?;
    Ok(url.origin().ascii_serialization())
}

impl SessionResourceRoute {
    pub fn retain_endpoint_origin(&mut self) -> Result<(), &'static str> {
        self.base_url = self.base_url.as_deref().map(endpoint_origin).transpose()?;
        self.endpoint_origin_only = self.base_url.is_some();
        Ok(())
    }

    pub fn new(
        runtime: SessionProvider,
        model: Option<&str>,
        base_url: Option<&str>,
    ) -> Result<Self, &'static str> {
        let endpoint = crate::bedrock_model::HarnessDispatch::explicit_endpoint(base_url)
            .map(nonsecret_endpoint)
            .transpose()?;
        Ok(Self {
            runtime,
            model: model.map(str::to_owned),
            base_url: endpoint.as_ref().map(|(url, _)| url.clone()),
            endpoint_origin_only: false,
            requires_endpoint_credential: endpoint.is_some_and(|(_, credential)| credential),
            legacy_ambiguous: false,
        })
    }

    pub fn resources(&self) -> ResourceProviders {
        if self.legacy_ambiguous {
            ResourceProviders::legacy(self.runtime, self.model.as_deref(), None, false)
        } else {
            ResourceProviders::exact(self.provider())
        }
    }
    pub fn provider(&self) -> SessionProvider {
        crate::bedrock_model::resource_provider_for_route(
            self.runtime,
            self.model.as_deref(),
            self.base_url.as_deref(),
        )
    }

    pub fn validate_endpoint(
        &self,
        runtime: SessionProvider,
        base_url: Option<&str>,
    ) -> Result<(), &'static str> {
        let endpoint = crate::bedrock_model::HarnessDispatch::explicit_endpoint(base_url)
            .map(|raw| {
                if self.endpoint_origin_only {
                    endpoint_origin(raw)
                } else {
                    nonsecret_endpoint(raw).map(|(url, _)| url)
                }
            })
            .transpose()?;
        if self.runtime != runtime || self.base_url != endpoint {
            return Err(
                "session_resource_route_unavailable: original runtime or endpoint cannot be restored; launch a new session",
            );
        }
        Ok(())
    }

    pub fn validate(
        &self,
        runtime: SessionProvider,
        model: Option<&str>,
        base_url: Option<&str>,
    ) -> Result<(), &'static str> {
        self.validate_endpoint(runtime, base_url)?;
        if crate::bedrock_model::resource_provider_for_route(runtime, model, base_url)
            != self.provider()
        {
            return Err(
                "session_resource_route_changed: dispatch differs from first admission; launch a new session",
            );
        }
        Ok(())
    }

    /// Keep an explicit model update or a report within the same provider
    /// route. A spelling that would change providers must use the admitted
    /// model again, rather than quietly moving capacity to another bucket.
    pub fn continuation_model(&self, model: Option<&str>) -> Option<String> {
        if crate::bedrock_model::resource_provider_for_route(
            self.runtime,
            model,
            self.base_url.as_deref(),
        ) == self.provider()
        {
            model.map(str::to_owned)
        } else {
            self.model.clone()
        }
    }

    pub fn legacy(
        runtime: SessionProvider,
        admitted: Option<(SessionProvider, Option<String>)>,
        base_url: Option<String>,
        frozen: Option<SessionProvider>,
        current_model: Option<&str>,
    ) -> Result<Self, &'static str> {
        let ambiguous = admitted.is_none()
            || (runtime == SessionProvider::Harness
                && crate::bedrock_model::HarnessDispatch::explicit_endpoint(base_url.as_deref())
                    .is_none());
        let (original_runtime, model) =
            admitted.unwrap_or_else(|| (runtime, current_model.map(str::to_owned)));
        let mut route = Self::new(original_runtime, model.as_deref(), base_url.as_deref())?;
        // Pre-upgrade rows cannot prove which route produced their mutable
        // model. Continue their runtime while retaining every plausible cap.
        route.legacy_ambiguous =
            ambiguous || frozen.is_some_and(|provider| provider != route.provider());
        Ok(route)
    }
}

/// Read the provider-only facts written before route snapshots were introduced.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub enum FrozenResourceRoute {
    Route(SessionResourceRoute),
    Legacy(SessionProvider),
}

impl FrozenResourceRoute {
    pub fn resources(&self) -> ResourceProviders {
        match self {
            Self::Route(route) => route.resources(),
            // #6984: a bare provider written before route snapshots recorded
            // neither model nor endpoint, so a Claude or Harness fact may be
            // either bucket today. Hold both (Bedrock stays exact).
            Self::Legacy(provider) => ResourceProviders::legacy(*provider, None, None, false),
        }
    }
    pub fn provider(&self) -> SessionProvider {
        match self {
            Self::Route(route) => route.provider(),
            Self::Legacy(provider) => *provider,
        }
    }
}

/// The exhausted plan window behind a `manager_v2_provider_usage_limit` hold
/// and where its record came from (#4023).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderUsageWindowHold {
    /// The provider's own window key (`seven_day`, `five_hour`, ...).
    pub window_key: String,
    /// When the hold ends (the window's reset, or a bounded re-check).
    pub until: DateTime<Utc>,
    /// False when the window reported no reset time (`until` is a re-check).
    pub reset_known: bool,
    /// When the daemon recorded this window.
    pub observed_at: Option<DateTime<Utc>>,
    /// Which writer recorded it: a session's stream or the plan-window poll.
    pub source: String,
    /// Whether an opaque account identity is stored for the provider. Without
    /// one, an account change cannot invalidate the record on its own.
    pub account_identity_recorded: bool,
}

/// How long an exhausted window that reports no reset time holds, measured
/// from the window's own observation (#6881). Long enough that a real
/// exhausted window is probed once per half hour rather than hammered, short
/// enough that a missing `resetsAt` cannot stall the host's sessions for
/// hours; a probe that is refused again records a fresh observation.
pub const RESET_LESS_WINDOW_HOLD: chrono::Duration = chrono::Duration::minutes(30);

/// Whether a snapshot says the provider still serves requests past an
/// exhausted window (#6900): overage is in use, or the provider's own
/// overage verdict is `allowed` (Claude also reports `allowed_warning`).
/// Such a window holds nothing: the operator's standing directive is never to
/// ration or hedge Claude for quota windows. `rejected`, no overage
/// information at all (the observed #6860 shape) and any other verdict keep
/// the hold, so only a positive serving signal releases it.
fn serving_on_overage(snapshot: &crate::rpc::ProviderRateLimitSnapshot) -> bool {
    snapshot.is_using_overage
        || matches!(
            snapshot.overage_status.as_deref(),
            Some("allowed" | "allowed_warning")
        )
}

impl ProviderUsageWindowHold {
    /// `window_observed_at` names when a window's own row was last written
    /// (a snapshot merges a provider's windows under the newest observation,
    /// so another window's event must not extend a reset-less hold); `None`
    /// falls back to the snapshot's `observed_at`. A snapshot that reports
    /// overage allowed or in use holds nothing (#6900, [`serving_on_overage`]).
    pub fn from_snapshots(
        snapshots: &[crate::rpc::ProviderRateLimitSnapshot],
        provider: SessionProvider,
        now: DateTime<Utc>,
        window_observed_at: impl Fn(&str) -> Option<DateTime<Utc>>,
    ) -> Option<Self> {
        let mut held: Option<Self> = None;
        for snapshot in snapshots
            .iter()
            .filter(|snapshot| snapshot.provider == provider && !serving_on_overage(snapshot))
        {
            for window in &snapshot.windows {
                // A window with no reset holds for a bounded life from its
                // own observation, never from `now`: the deadline is fixed,
                // so a missing reset cannot slide the hold forever.
                let until = window
                    .resets_at_epoch
                    .and_then(|reset| DateTime::from_timestamp(reset, 0))
                    .unwrap_or_else(|| {
                        window_observed_at(&window.window_key).unwrap_or(snapshot.observed_at)
                            + RESET_LESS_WINDOW_HOLD
                    });
                if window.utilization < 1.0 || until <= now {
                    continue;
                }
                if held.as_ref().is_some_and(|hold| hold.until >= until) {
                    continue;
                }
                held = Some(Self {
                    window_key: window.window_key.clone(),
                    until,
                    reset_known: window.resets_at_epoch.is_some(),
                    observed_at: None,
                    source: String::new(),
                    account_identity_recorded: false,
                });
            }
        }
        held
    }

    /// One line for the refusal text: the window kind, its reset, its source.
    #[must_use]
    pub fn describe(&self, provider: SessionProvider) -> String {
        let secs = chrono::SecondsFormat::Secs;
        let reset = if self.reset_known {
            format!("resets {}", self.until.to_rfc3339_opts(secs, true))
        } else {
            format!(
                "no reset time reported, re-checked {}",
                self.until.to_rfc3339_opts(secs, true)
            )
        };
        let observed = self
            .observed_at
            .map_or_else(|| "unknown".into(), |at| at.to_rfc3339_opts(secs, true));
        format!(
            "{provider:?} {} window is at full utilization, {reset}; recorded {observed} by {}; \
             account identity {}; a stale record is cleared by an account change or a newer \
             observation, or by the operator's ClearProviderUsageHold (TUI <Space>hu)",
            self.window_key,
            self.source,
            if self.account_identity_recorded {
                "recorded"
            } else {
                "not recorded"
            },
        )
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ResourceProviders {
    pub primary: SessionProvider,
    legacy: Option<SessionProvider>,
}

/// One live session consumes one total slot and each conservatively held
/// provider bucket. A continuation credits that same entry once in every cap.
pub fn resource_counts(
    active: &std::collections::BTreeMap<Uuid, ResourceProviders>,
    provider: SessionProvider,
    existing: Option<Uuid>,
) -> (u64, u64, Option<Uuid>) {
    let mut total = active.len() as u64;
    let mut provider_active = active.values().filter(|p| p.contains(provider)).count() as u64;
    let replaced = existing.filter(|id| active.contains_key(id));
    if let Some(previous) = replaced.and_then(|id| active.get(&id)) {
        total = total.saturating_sub(1);
        if previous.contains(provider) {
            provider_active = provider_active.saturating_sub(1);
        }
    }
    (total, provider_active, replaced)
}

impl ResourceProviders {
    /// Select the latest exhausted window among the identity's charged buckets.
    pub fn window_hold<E>(
        self,
        mut lookup: impl FnMut(SessionProvider) -> Result<Option<ProviderUsageWindowHold>, E>,
    ) -> Result<Option<(SessionProvider, ProviderUsageWindowHold)>, E> {
        let mut held: Option<(SessionProvider, ProviderUsageWindowHold)> = None;
        for provider in self.iter() {
            if let Some(hold) = lookup(provider)?
                && held
                    .as_ref()
                    .is_none_or(|(_, previous)| previous.until < hold.until)
            {
                held = Some((provider, hold));
            }
        }
        Ok(held)
    }

    pub fn exact(primary: SessionProvider) -> Self {
        Self {
            primary,
            legacy: None,
        }
    }

    /// An old inline Harness endpoint or a mutable model with no admitted
    /// tuple leaves no durable route evidence. Retain the deployed runtime cap
    /// as well as the possible Bedrock cap, without a second total session.
    pub fn legacy(
        runtime: SessionProvider,
        model: Option<&str>,
        base_url: Option<&str>,
        admitted: bool,
    ) -> Self {
        let primary = crate::bedrock_model::resource_provider_for_route(runtime, model, base_url);
        let legacy = if !admitted
            && crate::bedrock_model::HarnessDispatch::explicit_endpoint(base_url).is_none()
            && matches!(runtime, SessionProvider::Claude | SessionProvider::Harness)
        {
            // A model report may already have replaced the launch model. Both
            // runtimes can reach Bedrock, so a native spelling proves nothing.
            Some(if primary == SessionProvider::Bedrock {
                runtime
            } else {
                SessionProvider::Bedrock
            })
        } else {
            (primary == SessionProvider::Bedrock
                && (runtime == SessionProvider::Harness
                    || (runtime == SessionProvider::Claude && !admitted)))
                .then_some(runtime)
        };
        Self { primary, legacy }
    }

    pub fn contains(self, provider: SessionProvider) -> bool {
        self.primary == provider || self.legacy == Some(provider)
    }

    pub fn iter(self) -> impl Iterator<Item = SessionProvider> {
        std::iter::once(self.primary).chain(self.legacy)
    }
}

/// Session rows and not-yet-published reservations share one candidate entry.
/// Liveness from admitted invocations is added by the store after this projection.
pub fn resource_candidates<'a>(
    sessions: impl Iterator<Item = &'a crate::types::Session>,
    reservations: impl Iterator<Item = (uuid::Uuid, SessionProvider)>,
) -> std::collections::BTreeMap<uuid::Uuid, (SessionProvider, Option<&'a str>, bool)> {
    use crate::types::SessionStatus;
    let mut candidates: std::collections::BTreeMap<_, _> = sessions
        .filter(|s| crate::is_leaf_kind(s.session_kind))
        .map(|s| {
            let live = matches!(
                s.status,
                SessionStatus::Starting | SessionStatus::Running | SessionStatus::WaitingApproval
            );
            (s.id, (s.provider, s.model.as_deref(), live))
        })
        .collect();
    for (id, provider) in reservations {
        candidates.entry(id).or_insert((provider, None, false));
    }
    candidates
}

/// Bounded capacity refusal text shared by resource-policy consumers.
pub fn concurrency_refusal(
    active: u64,
    max: u16,
    counted: impl IntoIterator<Item = Uuid>,
    seat: impl IntoIterator<Item = Uuid>,
) -> String {
    format!(
        "manager_v2_concurrency_capacity: active_sessions={active} max_active_sessions={max} \
         counted=[{}] excluded_manager_seat=[{}]",
        id_list(counted),
        id_list(seat)
    )
}

fn id_list(ids: impl IntoIterator<Item = Uuid>) -> String {
    let ids: Vec<Uuid> = ids.into_iter().collect();
    let mut out = ids
        .iter()
        .take(REFUSAL_ID_LIMIT)
        .map(Uuid::to_string)
        .collect::<Vec<_>>()
        .join(",");
    if ids.len() > REFUSAL_ID_LIMIT {
        out.push_str(&format!(",+{} more", ids.len() - REFUSAL_ID_LIMIT));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_origins_preserve_classification_without_endpoint_parts_5950() {
        for runtime in [SessionProvider::Harness, SessionProvider::Claude] {
            let mut route = SessionResourceRoute::new(runtime, Some("us.anthropic.claude-opus-5-5"), Some("https://fixture-user:fixture-pass@example.test:8443/fixture-secret/v1?key=fixture-query")).unwrap();
            let provider = route.provider();
            route.retain_endpoint_origin().unwrap();
            assert_eq!(route.base_url.as_deref(), Some("https://example.test:8443"));
            assert!(route.endpoint_origin_only);
            assert!(route.requires_endpoint_credential);
            assert_eq!(route.provider(), provider);
            route
                .validate_endpoint(runtime, Some("https://example.test:8443/fixture-secret/v1"))
                .unwrap();
            assert!(
                route
                    .validate_endpoint(
                        runtime,
                        Some("https://other.example.test:8443/fixture-secret/v1")
                    )
                    .is_err()
            );
        }
        for endpoint in [
            "https://example.test/v1#fixture-secret",
            "https://example.test/v1#",
        ] {
            assert_eq!(
                nonsecret_endpoint(endpoint).unwrap_err(),
                "custom_provider_endpoint_fragment_unsupported: remove the endpoint fragment before launch"
            );
        }
    }

    #[test]
    fn unknown_legacy_routes_hold_both_buckets_across_model_reports_5929() {
        for runtime in [SessionProvider::Claude, SessionProvider::Harness] {
            for model in [
                None,
                Some("claude-opus-5-5"),
                Some("us.anthropic.claude-opus-5-5"),
                // #5939: a GPT spelling, native or Bedrock, keeps both holds too.
                Some("gpt-5.5"),
                Some("global.openai.gpt-5.6-sol"),
            ] {
                let identity = ResourceProviders::legacy(runtime, model, None, false);
                let id = Uuid::new_v4();
                let mut active = std::collections::BTreeMap::from([(id, identity)]);
                for provider in [runtime, SessionProvider::Bedrock] {
                    assert!(identity.contains(provider));
                    assert_eq!(resource_counts(&active, provider, None), (1, 1, None));
                    assert_eq!(
                        resource_counts(&active, provider, Some(id)),
                        (0, 0, Some(id))
                    );
                }
                active.remove(&id);
                for provider in [runtime, SessionProvider::Bedrock] {
                    assert_eq!(resource_counts(&active, provider, None), (0, 0, None));
                }
            }
        }
    }

    /// #6984: an empty endpoint is an unset one for the frozen route, its
    /// validation and the dispatch classification alike, so a Bedrock model
    /// with `Some("")` is billed, gated and dispatched as Bedrock everywhere.
    #[test]
    fn empty_endpoint_is_unset_for_route_validation_and_dispatch_6984() {
        for model in ["global.openai.gpt-5.6-sol", "us.anthropic.claude-opus-5-5"] {
            for endpoint in [None, Some("")] {
                let route =
                    SessionResourceRoute::new(SessionProvider::Harness, Some(model), endpoint)
                        .unwrap();
                assert_eq!(route.base_url, None, "{model} {endpoint:?}");
                assert_eq!(route.provider(), SessionProvider::Bedrock);
                route
                    .validate(SessionProvider::Harness, Some(model), endpoint)
                    .unwrap();
                assert_eq!(
                    crate::bedrock_model::resource_provider_for_route(
                        SessionProvider::Harness,
                        Some(model),
                        endpoint
                    ),
                    route.provider()
                );
            }
        }
    }

    /// #6984: a bare provider fact from before route snapshots cannot say
    /// which bucket a Claude or Harness session reaches, so it holds both.
    #[test]
    fn bare_legacy_runtime_fact_holds_the_bedrock_bucket_too_6984() {
        for runtime in ["Harness", "Claude"] {
            let old: FrozenResourceRoute = serde_json::from_str(&format!("\"{runtime}\"")).unwrap();
            let held = old.resources();
            assert!(held.contains(old.provider()), "{runtime}");
            assert!(held.contains(SessionProvider::Bedrock), "{runtime}");
        }
        let bedrock: FrozenResourceRoute = serde_json::from_str("\"Bedrock\"").unwrap();
        assert_eq!(bedrock.resources().iter().count(), 1);
        let codex: FrozenResourceRoute = serde_json::from_str("\"Codex\"").unwrap();
        assert!(!codex.resources().contains(SessionProvider::Bedrock));
    }

    #[test]
    fn frozen_route_round_trip_preserves_endpoint_and_legacy_provider_5928() {
        let route = SessionResourceRoute {
            runtime: SessionProvider::Harness,
            model: Some("us.anthropic.claude-opus-5-5".into()),
            base_url: Some("http://localhost:1234/v1".into()),
            endpoint_origin_only: false,
            requires_endpoint_credential: false,
            legacy_ambiguous: false,
        };
        let raw = serde_json::to_string(&FrozenResourceRoute::Route(route.clone())).unwrap();
        let saved: FrozenResourceRoute = serde_json::from_str(&raw).unwrap();
        assert_eq!(saved.provider(), SessionProvider::Harness);
        assert!(matches!(saved, FrozenResourceRoute::Route(saved) if saved == route));
        let old: FrozenResourceRoute = serde_json::from_str("\"Bedrock\"").unwrap();
        assert_eq!(old.provider(), SessionProvider::Bedrock);
        let native = "claude-opus-5-5";
        assert_eq!(
            route.continuation_model(Some(native)).as_deref(),
            Some(native)
        );
        route
            .validate(route.runtime, Some(native), route.base_url.as_deref())
            .unwrap();
        for runtime in [SessionProvider::Claude, SessionProvider::Harness] {
            let bedrock = SessionResourceRoute {
                runtime,
                base_url: None,
                ..route.clone()
            };
            assert_eq!(bedrock.continuation_model(Some(native)), bedrock.model);
            assert!(
                bedrock
                    .validate(runtime, Some(native), None)
                    .unwrap_err()
                    .contains("session_resource_route_changed")
            );
            let native_route = SessionResourceRoute {
                model: Some(native.into()),
                ..bedrock
            };
            assert_eq!(
                native_route.continuation_model(route.model.as_deref()),
                native_route.model
            );
        }
    }

    /// #5939: a native GPT admission and a Bedrock GPT model report are
    /// different Harness dispatch routes, so neither continues as the other;
    /// with an explicit endpoint both reach that endpoint and pass.
    #[test]
    fn harness_gpt_continuation_cannot_change_bedrock_route_5939() {
        let native = "gpt-5.5";
        let bedrock = "global.openai.gpt-5.6-sol";
        let runtime = SessionProvider::Harness;
        for (admitted, reported, billed) in [
            (native, bedrock, SessionProvider::Harness),
            (bedrock, native, SessionProvider::Bedrock),
        ] {
            let route = SessionResourceRoute::new(runtime, Some(admitted), None).unwrap();
            assert_eq!(route.provider(), billed);
            assert_eq!(route.resources().iter().collect::<Vec<_>>(), [billed]);
            assert_eq!(
                route.continuation_model(Some(reported)).as_deref(),
                Some(admitted)
            );
            assert!(
                route
                    .validate(runtime, Some(reported), None)
                    .unwrap_err()
                    .contains("session_resource_route_changed")
            );
            route.validate(runtime, Some(admitted), None).unwrap();
        }
        let endpoint = "https://endpoint.example.test/v1";
        let route = SessionResourceRoute::new(runtime, Some(native), Some(endpoint)).unwrap();
        assert_eq!(route.provider(), runtime);
        assert_eq!(
            route.continuation_model(Some(bedrock)).as_deref(),
            Some(bedrock)
        );
        route
            .validate(runtime, Some(bedrock), route.base_url.as_deref())
            .unwrap();
    }

    /// #6881: a window without a reset holds for a bounded life measured from
    /// its observation, not from each read; one with a reset is unchanged.
    #[test]
    fn a_reset_less_exhausted_window_holds_for_a_bounded_life_6881() {
        use crate::rpc::{ProviderRateLimitSnapshot, ProviderRateLimitWindow};
        use chrono::TimeZone;
        let observed = Utc.with_ymd_and_hms(2026, 11, 12, 6, 0, 0).unwrap();
        let snapshot = |utilization: f64, resets_at_epoch: Option<i64>| {
            vec![ProviderRateLimitSnapshot {
                provider: SessionProvider::Claude,
                status: Some("rejected".into()),
                rate_limit_type: None,
                overage_status: None,
                is_using_overage: false,
                observed_at: observed,
                windows: vec![ProviderRateLimitWindow {
                    window_key: "seven_day".into(),
                    utilization,
                    resets_at_epoch,
                }],
                stale_reason: None,
            }]
        };
        let hold = |snapshots: &[ProviderRateLimitSnapshot], at: DateTime<Utc>| {
            ProviderUsageWindowHold::from_snapshots(snapshots, SessionProvider::Claude, at, |_| {
                None
            })
        };
        let bound = observed + RESET_LESS_WINDOW_HOLD;
        let reset_less = snapshot(1.0, None);
        // Held now, to a fixed deadline: re-reading later does not slide it.
        for at in [observed, observed + chrono::Duration::minutes(29)] {
            let held = hold(&reset_less, at).expect("held inside the bound");
            assert_eq!((held.until, held.reset_known), (bound, false));
        }
        assert_eq!(hold(&reset_less, bound), None, "stops at the bound");
        assert_eq!(hold(&reset_less, bound + chrono::Duration::hours(5)), None);
        // Another provider is never held by it.
        assert_eq!(
            ProviderUsageWindowHold::from_snapshots(
                &reset_less,
                SessionProvider::Codex,
                observed,
                |_| None
            ),
            None
        );

        // The window's own, older observation bounds it, not the snapshot's
        // newer one (another window's event must not extend the hold).
        let own = observed - chrono::Duration::minutes(20);
        let held = ProviderUsageWindowHold::from_snapshots(
            &reset_less,
            SessionProvider::Claude,
            observed,
            |_| Some(own),
        )
        .expect("still inside its own bound");
        assert_eq!(held.until, own + RESET_LESS_WINDOW_HOLD);

        // A real reset is honoured long past the bound, then ends at the reset.
        let reset = observed + chrono::Duration::days(3);
        let with_reset = snapshot(1.0, Some(reset.timestamp()));
        let held = hold(&with_reset, observed + chrono::Duration::days(1)).unwrap();
        assert_eq!((held.until, held.reset_known), (reset, true));
        assert_eq!(hold(&with_reset, reset), None);

        // An allowed observation of the same window clears either shape.
        assert_eq!(hold(&snapshot(0.0, None), observed), None);
        assert_eq!(
            hold(&snapshot(0.5, Some(reset.timestamp())), observed),
            None
        );
    }

    /// #6900: an exhausted Claude window holds only while the provider really
    /// refuses work. Overage `allowed` or in use holds nothing; `rejected` and
    /// a snapshot with no overage information (the #6860 shape) still hold.
    #[test]
    fn an_exhausted_window_holds_only_while_overage_is_refused_6900() {
        use crate::rpc::{ProviderRateLimitSnapshot, ProviderRateLimitWindow};
        use chrono::TimeZone;
        let observed = Utc.with_ymd_and_hms(2026, 11, 12, 6, 0, 0).unwrap();
        let reset = observed + chrono::Duration::days(3);
        let now = observed + chrono::Duration::hours(1);
        let snapshot = |overage_status: Option<&str>, is_using_overage: bool| {
            vec![ProviderRateLimitSnapshot {
                provider: SessionProvider::Claude,
                status: Some("allowed".into()),
                rate_limit_type: Some("seven_day".into()),
                overage_status: overage_status.map(str::to_string),
                is_using_overage,
                observed_at: observed,
                windows: vec![
                    ProviderRateLimitWindow {
                        window_key: "seven_day".into(),
                        utilization: 1.0,
                        resets_at_epoch: Some(reset.timestamp()),
                    },
                    ProviderRateLimitWindow {
                        window_key: "five_hour".into(),
                        utilization: 1.0,
                        resets_at_epoch: None,
                    },
                ],
                stale_reason: None,
            }]
        };
        let hold = |snapshots: &[ProviderRateLimitSnapshot]| {
            ProviderUsageWindowHold::from_snapshots(snapshots, SessionProvider::Claude, now, |_| {
                None
            })
        };

        // The provider still serves: neither window holds.
        assert_eq!(hold(&snapshot(Some("allowed"), false)), None);
        assert_eq!(hold(&snapshot(Some("allowed_warning"), false)), None);
        assert_eq!(hold(&snapshot(None, true)), None);
        assert_eq!(hold(&snapshot(Some("rejected"), true)), None);

        // The provider refuses, or says nothing about overage: held to the
        // exhausted window's reset, as before.
        for refusing in [snapshot(Some("rejected"), false), snapshot(None, false)] {
            let held = hold(&refusing).expect("an exhausted window without overage holds");
            assert_eq!(
                (held.window_key.as_str(), held.until, held.reset_known),
                ("seven_day", reset, true)
            );
        }
    }
}

impl crate::types::Session {
    /// #994: whether the session is `Failed` on a typed usage-limit stop reason,
    /// the only state a usage-limit hold is stamped on.
    pub fn refused_for_usage_limit(&self) -> bool {
        self.status == crate::types::SessionStatus::Failed
            && self
                .stop_reason
                .as_deref()
                .is_some_and(is_usage_limit_stop_reason)
    }
}
