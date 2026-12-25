//! Bounded manager policy pushes over the paired satellite deploy link (#1748).
use crate::harness_manager_v2::{
    DEFAULT_CREATED_SESSIONS_WINDOW_HOURS, HarnessManagerPolicyConfigV2, ManagerLaunchChoiceV2,
    ManagerPolicyV2, ManagerProviderLimitV2,
};
use crate::satellite::{SATELLITE_WIRE_VERSION_V1, SatelliteUuidV1};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const REQUEST_HUB_MANAGER_POLICY_METHOD: &str = "RequestHubManagerPolicy";
pub const POLICY_INVALID: &str = "satellite_policy_invalid";
/// #1003: a creation count without the window it is per cannot be proven
/// against the hub's windows; the reason names the missing field.
pub const POLICY_WINDOW_REQUIRED: &str = "satellite_policy_invalid: created_sessions_window_hours is required with max_created_sessions because the hub cannot prove a count without its window; send both, or neither to keep the saved allowance";
/// #1003: the window alone would re-time the saved count unproven.
pub const POLICY_COUNT_REQUIRED: &str = "satellite_policy_invalid: max_created_sessions is required with created_sessions_window_hours; send both, or neither to keep the saved allowance";
/// #1003: a first push (`expected_policy_version` 0, no saved policy) with
/// neither field would save the default allowance of zero sessions.
pub const POLICY_ALLOWANCE_REQUIRED: &str = "satellite_policy_invalid: max_created_sessions and created_sessions_window_hours are required when the satellite seat has no saved policy (expected_policy_version 0), because there is no saved allowance to keep";
/// #1003: the allowance reasons a satellite names in a refusal. The hub shows
/// one verbatim (never other remote text), so the caller sees the field.
#[must_use]
pub fn allowance_reason_in(remote_message: &str) -> Option<&'static str> {
    [
        POLICY_WINDOW_REQUIRED,
        POLICY_COUNT_REQUIRED,
        POLICY_ALLOWANCE_REQUIRED,
    ]
    .into_iter()
    .find(|reason| remote_message.contains(reason))
}
pub const POLICY_BOUNDS: &str = "satellite_policy_bounds_exceeded";
pub const POLICY_STALE: &str = "satellite_policy_stale";
pub const POLICY_KEY_CONFLICT: &str = "satellite_policy_key_conflict";
pub const POLICY_UNREACHABLE: &str = "satellite_policy_unreachable";
pub const POLICY_REFUSED: &str = "satellite_policy_refused";

/// Appended to a launch refusal when the resolved launch list is empty and
/// the seat has nothing to inherit: no portfolio parent supplies a list
/// (#1941) and the host is not a paired satellite, or the seat's delegating
/// grant was removed (#7605: a removed grant is an operator restriction, so
/// such a seat never falls back to the host's providers).
pub const NO_LAUNCH_CHOICES_HINT: &str = "no launch choices: the seat's launch list is empty and it has no parent grant to inherit; the operator saves a launch list or appoints the seat under a portfolio grant, or for a satellite seat the hub pushes one with AgentPushSatelliteManagerPolicy";

/// #7605: appended instead of [`NO_LAUNCH_CHOICES_HINT`] on a paired
/// satellite. An empty list there inherits the host's own providers (the
/// provider CLIs it is logged in to and the providers it holds a credential
/// for), so the list is empty only when the host has none.
pub const NO_USABLE_PROVIDER_HINT: &str = "no launch choices: the seat's empty launch list inherits this satellite's own providers, and it has none logged in or configured; log in a provider CLI (claude, codex) or save a provider credential on the satellite, or the hub pushes a launch list with AgentPushSatelliteManagerPolicy";

/// #7605: the `daemon_settings` row holding the providers this host can
/// launch, as the daemon last proved them (`provider_login` publishes the
/// list at every CLI login probe): a JSON list of `SessionProvider`. The
/// launch gate, which runs under the Store lock, reads this one row and
/// never probes a CLI or a vault.
pub const HOST_LAUNCH_PROVIDERS_KEY: &str = "satellite_host_launch_providers";

/// #7605: the providers a saved [`HOST_LAUNCH_PROVIDERS_KEY`] row lists. No
/// row (nothing published yet) and an unreadable row prove nothing.
#[must_use]
pub fn saved_host_providers(saved: Option<&str>) -> Vec<crate::SessionProvider> {
    saved
        .and_then(|raw| serde_json::from_str(raw).ok())
        .unwrap_or_default()
}

/// #7605: the provider-wide launch entries an empty list on a satellite seat
/// inherits, one per usable provider, in the order given without repeats.
/// Each admits any model of its provider at any effort the seat's ceiling
/// admits: the seat's "Max effort", session caps and provider limits, spend
/// caps and the launch login check all still apply.
///
/// #7659: no local provider allowlist exists, so nothing on the satellite
/// keeps a logged-in provider out of this list. It is what a seat inherits
/// only where no hub ever pushed the project's policy; on a hub-pushed seat
/// the operator's ceiling bounds it
/// ([`crate::satellite_launch_ceiling::SatelliteInheritanceV1`]).
#[must_use]
pub fn satellite_host_launches(
    usable: impl IntoIterator<Item = crate::SessionProvider>,
) -> Vec<ManagerLaunchChoiceV2> {
    let mut launches: Vec<ManagerLaunchChoiceV2> = Vec::new();
    for provider in usable {
        if !launches.iter().any(|choice| choice.provider == provider) {
            launches.push(ManagerLaunchChoiceV2 {
                provider,
                model: crate::provider_grant::PROVIDER_GRANT_ANY_MODEL.to_owned(),
                effort: None,
            });
        }
    }
    launches
}

/// #1303, #7605: how the policy editor words an empty saved "Allowed models"
/// list. An empty list is no restriction of its own: the seat inherits. A
/// delegated seat inherits its parent grant's list and a satellite seat the
/// providers its host is logged in to or holds a credential for
/// (`manager_exact_effective_launches`). Only a seat with neither launches
/// nothing, and the row says so.
pub const EMPTY_ALLOWED_MODELS_ROW: &str = "Empty = no restriction (inherits): the parent grant's models, or on a satellite its own providers; nothing to inherit launches nothing · Enter picks models";

/// #1303, #7605: the Allowed-models row description for an empty saved list.
pub const EMPTY_ALLOWED_MODELS_HELP: &str = "An empty list is no restriction: the seat inherits its parent grant's models, or on a satellite every provider that host is logged in to or holds a credential for (inside the operator's launch ceiling where a hub pushed the seat's policy). With nothing to inherit the launch is refused (manager_v2_launch_not_granted); pick exact catalog choices to restrict manual and automatic launches";

/// #1303, #7605: the one-line limits summary for an empty saved list.
pub const EMPTY_ALLOWED_MODELS_SUMMARY: &str = "Allowed models: empty = no restriction (inherits the parent grant or the satellite's own providers)";

/// Most manager seats in the legacy satellite launch summary.
pub const SATELLITE_MAX_MANAGER_LAUNCH_ROWS: usize = 8;

/// One manager seat's effective launch-choice count, reported on satellite
/// health so the hub sees `launches: none` before the first refused create.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SatelliteManagerLaunchesV1 {
    pub project_id: Uuid,
    /// Effective launch choices (own list, or the live ancestor intersection).
    pub launches: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manager_session_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_version: Option<i64>,
    /// Zero means no saved policy; absent means unknown on an older satellite.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy_version: Option<i64>,
    /// Saved allowed_launches count, before any ancestor intersection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_launches: Option<u32>,
}

/// Safe facts returned with a stale policy push. Optional for mixed-version
/// links; the hub parses only these typed fields, never arbitrary remote text.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SatelliteManagerPolicyStaleV1 {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_scope_version: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_policy_version: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_launches: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manager_session_id: Option<Uuid>,
}

impl SatelliteManagerPolicyStaleV1 {
    #[must_use]
    pub fn rpc_error(&self) -> crate::rpc::RpcError {
        let shown = |value: Option<String>| value.unwrap_or_else(|| "unknown".into());
        let mut data = serde_json::to_value(self).expect("stale policy facts serialize");
        data["code"] = serde_json::json!(POLICY_STALE);
        crate::rpc::RpcError {
            code: crate::rpc::INTERNAL_ERROR,
            message: format!(
                "Policy denied (actual_scope_version={} actual_policy_version={} allowed_launches={} manager_session_id={}): {POLICY_STALE}",
                shown(self.actual_scope_version.map(|v| v.to_string())),
                shown(self.actual_policy_version.map(|v| v.to_string())),
                shown(self.allowed_launches.map(|v| v.to_string())),
                shown(self.manager_session_id.map(|v| v.to_string())),
            ),
            data: Some(data),
        }
    }
}

/// `none` for zero, otherwise the count; the one rendering hub views share.
#[must_use]
pub fn launches_label(launches: u32) -> String {
    if launches == 0 {
        "none".to_owned()
    } else {
        launches.to_string()
    }
}

/// One-word summary across manager seats: `none` if any seat has no launch
/// choices, otherwise the smallest count; `None` when no seat is reported.
#[must_use]
pub fn launches_summary(rows: &[SatelliteManagerLaunchesV1]) -> Option<String> {
    rows.iter()
        .map(|row| row.launches)
        .min()
        .map(launches_label)
}

/// #4457: whether `ceiling` bounds any effort: it is set and below the top
/// of the scale (a ceiling RSI cannot rank bounds every effort).
fn bounds_effort(ceiling: Option<&str>) -> bool {
    use crate::model_control::{EFFORT_CEILING_TOP, effort_ceiling_rank};
    ceiling.is_some_and(|ceiling| {
        match (
            effort_ceiling_rank(ceiling),
            effort_ceiling_rank(EFFORT_CEILING_TOP),
        ) {
            (Some(rank), Some(top)) => rank < top,
            _ => true,
        }
    })
}

/// Only launch choices, session caps and (#4457) the hub's effort ceiling
/// for model-only entries can be pushed. Other policy fields remain exactly
/// as saved by the satellite operator.
///
/// #1003: the creation allowance is a pair. `max_created_sessions` is a count
/// per `created_sessions_window_hours`, and the hub cannot prove a count
/// without the window it is per (it does not know the satellite's saved
/// window), so a push carries both or neither. The window is part of the
/// allowance the hub's Deploy authority delegates: it is burst-checked against
/// every hub window and saved as pushed. A push with neither leaves the seat's
/// saved count and window exactly as the satellite operator saved them; apply
/// never writes a defaulted window. The exception is a seat with no saved
/// policy: there is no saved allowance to keep, so the satellite refuses a
/// neither-push there (`satellite_policy_invalid`, [`POLICY_ALLOWANCE_REQUIRED`])
/// and the push must state the pair too (the default policy would save zero
/// sessions). The satellite judges that against its actual saved policy after
/// the stale-version check, so a neither-push at `expected_policy_version` 0
/// to a seat that has a saved policy returns the stale facts instead (#6951).
///
/// Mixed versions: the sender is strict and the receiver lenient. A satellite
/// still accepts an older hub's count-only push: it saves the count per the
/// default 24 h window, replacing any saved window, because an older hub proves
/// a count-only push as count per 24 h and keeping a shorter saved window would
/// widen the grant. A window-only push is refused on both sides.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SatelliteManagerPolicyPatchV1 {
    #[serde(deserialize_with = "crate::strict_input::deserialize")]
    pub allowed_launches: Vec<ManagerLaunchChoiceV2>,
    /// Sessions the seat may create per `created_sessions_window_hours`
    /// (#3416). Requires the window (#1003).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_created_sessions: Option<u16>,
    /// The rolling window of `max_created_sessions`, in hours. Required with
    /// the count and refused without it (#1003); never defaulted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_sessions_window_hours: Option<u16>,
    pub max_active_sessions: u16,
    #[serde(deserialize_with = "crate::strict_input::deserialize")]
    pub provider_limits: Vec<ManagerProviderLimitV2>,
    /// #4457: the hub's effective effort ceiling for the model-only entries
    /// of `allowed_launches`, stamped by the hub ([`Self::carry_ceiling`];
    /// an agent's request never names it). The satellite saves it as the
    /// seat's "Max effort"; absent, the seat keeps its own.
    ///
    /// #4459: the version fence. Omitted when absent, so an uncapped push
    /// is byte-identical for an older satellite. A capped push carries it,
    /// and a satellite that predates the field refuses the whole push
    /// (this struct is `deny_unknown_fields`), so it never reads a
    /// model-only entry without its ceiling as "any effort".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_effort: Option<String>,
}
impl SatelliteManagerPolicyPatchV1 {
    /// The creation allowance as one pair (`None` when the push carries
    /// neither field), or the typed reason naming the field a half-stated
    /// pair lacks (#1003).
    pub fn created_allowance(&self) -> Result<Option<(u16, u16)>, &'static str> {
        match (
            self.max_created_sessions,
            self.created_sessions_window_hours,
        ) {
            (Some(count), Some(window)) => Ok(Some((count, window))),
            (None, None) => Ok(None),
            (Some(_), None) => Err(POLICY_WINDOW_REQUIRED),
            (None, Some(_)) => Err(POLICY_COUNT_REQUIRED),
        }
    }
    /// #4459, #1003: why a satellite built before a field refuses this push as
    /// a bare `satellite_policy_invalid`, so the caller upgrades it instead of
    /// retrying. A carried ceiling is refused by `deny_unknown_fields`; a push
    /// without the allowance pair by the then-required count.
    #[must_use]
    pub fn older_receiver_hint(&self) -> Option<&'static str> {
        if self.max_effort.is_some() {
            return Some(
                "satellite_policy_invalid: this push carries the hub's effort ceiling (max_effort) for its model-only entries, and a satellite built before that field refuses every capped push rather than run them at any effort; upgrade the satellite, or push entries that pin their effort",
            );
        }
        self.max_created_sessions.is_none().then_some(
            "satellite_policy_invalid: this push omits the created-sessions allowance to keep the saved one, and a satellite built before #1003 requires max_created_sessions; upgrade the satellite, or state max_created_sessions with created_sessions_window_hours",
        )
    }
    /// What a satellite accepts (#1003): as [`Self::created_allowance`], but a
    /// count without its window is still read, as an older hub sends it. The
    /// window is then `None` and apply saves the count per the default 24 h
    /// window (the older hub proved it against 24 h), replacing the saved one.
    pub fn received_allowance(&self) -> Result<Option<(u16, Option<u16>)>, &'static str> {
        match (
            self.max_created_sessions,
            self.created_sessions_window_hours,
        ) {
            (None, Some(_)) => Err(POLICY_COUNT_REQUIRED),
            (count, window) => Ok(count.map(|count| (count, window))),
        }
    }
    pub fn apply(&self, policy: &mut ManagerPolicyV2) {
        policy.allowed_launches.clone_from(&self.allowed_launches);
        if let Ok(Some((count, window))) = self.received_allowance() {
            policy.max_created_sessions = count;
            policy.created_sessions_window_hours =
                window.unwrap_or(DEFAULT_CREATED_SESSIONS_WINDOW_HOURS);
        }
        policy.max_active_sessions = self.max_active_sessions;
        policy.provider_limits.clone_from(&self.provider_limits);
        if let Some(ceiling) = &self.max_effort {
            policy.max_effort = Some(ceiling.clone());
        }
    }

    /// Whether any entry is model-only (no pinned effort), so its effort is
    /// bounded only by a ceiling.
    fn has_model_only_entry(&self) -> bool {
        self.allowed_launches
            .iter()
            .any(|launch| launch.effort.is_none())
    }

    /// #4457: stamp the hub's effective `ceiling` on a patch with a
    /// model-only entry. A ceiling at the top of the scale bounds nothing
    /// and is not carried, so the push stays readable by an older satellite.
    pub fn carry_ceiling(&mut self, ceiling: Option<&str>) {
        if self.max_effort.is_none() && bounds_effort(ceiling) && self.has_model_only_entry() {
            self.max_effort = ceiling.map(str::to_string);
        }
    }
    /// The sender's check: the allowance pair is complete (#1003).
    pub fn validate(&self) -> Result<(), &'static str> {
        self.validated(Some(true))
    }
    /// The satellite's check: also reads an older hub's count-only push.
    pub fn validate_received(&self) -> Result<(), &'static str> {
        self.validated(Some(false))
    }
    /// Everything but the allowance pair (#6951): a satellite looks up an
    /// exact retry's stored receipt before it judges the pair, so a retry of
    /// a push an earlier build accepted still replays.
    pub fn validate_shape(&self) -> Result<(), &'static str> {
        self.validated(None)
    }
    /// `pair`: `None` skips the allowance pair, `Some(strict)` checks it.
    fn validated(&self, pair: Option<bool>) -> Result<(), &'static str> {
        // An empty delegated list means inheritance; require an explicit list
        // so a push cannot accidentally grant launches through that fallback.
        if self.allowed_launches.is_empty() {
            return Err(POLICY_INVALID);
        }
        match pair {
            Some(true) => drop(self.created_allowance()?),
            Some(false) => drop(self.received_allowance()?),
            None => {}
        }
        let mut policy = ManagerPolicyV2::default();
        self.apply(&mut policy);
        policy.validate().map_err(|_| POLICY_INVALID)
    }
    /// Whether the patch stays inside the hub's grant: its `launches`, caps
    /// and (#4457) effective effort `ceiling`. A pinned entry must be
    /// admitted at its effort under the ceiling; a model-only entry needs a
    /// model-only grant entry and, when the ceiling bounds anything, a
    /// carried `max_effort` at or below it.
    #[must_use]
    pub fn within(
        &self,
        launches: &[ManagerLaunchChoiceV2],
        caps: &crate::portfolio_nodes::ManagerResourceCapsV1,
        ceiling: Option<&str>,
    ) -> bool {
        self.refusal(launches, caps, ceiling).is_none()
    }

    /// Why the patch leaves the hub's grant (`None` when it stays inside):
    /// the typed [`POLICY_BOUNDS`] code, and for a creation allowance that
    /// could burst past a governing window (#999) the window it exceeds.
    #[must_use]
    pub fn refusal(
        &self,
        launches: &[ManagerLaunchChoiceV2],
        caps: &crate::portfolio_nodes::ManagerResourceCapsV1,
        ceiling: Option<&str>,
    ) -> Option<String> {
        use crate::model_control::effort_ceiling_rank;
        let allowance = match self.created_allowance() {
            Ok(allowance) => allowance,
            Err(reason) => return Some(reason.to_owned()),
        };
        let violation = allowance.and_then(|(count, hours)| {
            caps.created_window_violation(count, hours)
                .map(|window| (count, hours, window))
        });
        if let Some((count, hours, window)) = violation {
            return Some(format!(
                "{POLICY_BOUNDS}: max_created_sessions {count} per {hours}h can burst past the hub's {} per {}h window",
                window.max_created_sessions, window.window_hours
            ));
        }
        let carried = match (self.max_effort.as_deref(), ceiling) {
            (Some(carried), Some(hub)) => effort_ceiling_rank(carried)
                .zip(effort_ceiling_rank(hub))
                .is_some_and(|(carried, hub)| carried <= hub),
            (None, hub) => !bounds_effort(hub) || !self.has_model_only_entry(),
            (Some(_), None) => true,
        };
        let inside = carried
            && self.allowed_launches.iter().all(|launch| {
                launches.iter().any(|entry| {
                    if launch.effort.is_none() {
                        entry.allows(launch)
                    } else {
                        entry.admits(launch, ceiling)
                    }
                })
            })
            && self.max_active_sessions <= caps.max_active_sessions
            && caps.provider_limits.iter().all(|cap| {
                self.provider_limits.iter().any(|limit| {
                    limit.provider == cap.provider && limit.max_active <= cap.max_active
                })
            });
        (!inside).then(|| POLICY_BOUNDS.to_owned())
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentPushSatelliteManagerPolicyRequestV1 {
    #[serde(default)]
    pub project_id: Option<Uuid>,
    pub peer_id: SatelliteUuidV1,
    /// Operator-declared remote scope root (stable across seat rotation).
    pub remote_session_id: SatelliteUuidV1,
    pub expected_scope_version: i64,
    pub expected_policy_version: i64,
    pub idempotency_key: String,
    pub policy: SatelliteManagerPolicyPatchV1,
}
impl AgentPushSatelliteManagerPolicyRequestV1 {
    /// The hub verb's check: a complete allowance pair, or neither (#1003).
    /// Whether a neither-push has a saved allowance to keep is the
    /// satellite's to judge ([`Self::require_allowance_without_saved_policy`]):
    /// the hub cannot know, and `expected_policy_version` 0 may be a stale
    /// view of a seat that has one (#6951).
    pub fn validate(&self) -> Result<(), &'static str> {
        self.validate_envelope()?;
        self.policy.validate()
    }
    /// The satellite's check: also reads an older hub's count-only push.
    pub fn validate_received(&self) -> Result<(), &'static str> {
        self.validate_envelope()?;
        self.policy.validate_received()
    }
    /// The satellite's check before it looks anything up (#6951): the
    /// envelope and the policy shape, without the allowance pair.
    pub fn validate_shape(&self) -> Result<(), &'static str> {
        self.validate_envelope()?;
        self.policy.validate_shape()
    }
    /// The pair rule alone, as [`Self::validate_received`] applies it (#6951).
    pub fn validate_allowance_received(&self) -> Result<(), &'static str> {
        self.policy.received_allowance().map(drop)
    }
    /// A push with neither field keeps the saved allowance; a seat with no
    /// saved policy has none to keep (the default would save zero sessions),
    /// so such a push must state the pair (#1003). Judged by the satellite
    /// against its actual saved policy, after the stale-version check.
    pub fn require_allowance_without_saved_policy(&self) -> Result<(), &'static str> {
        let neither = self.policy.max_created_sessions.is_none()
            && self.policy.created_sessions_window_hours.is_none();
        match neither {
            true => Err(POLICY_ALLOWANCE_REQUIRED),
            false => Ok(()),
        }
    }
    fn validate_envelope(&self) -> Result<(), &'static str> {
        if self.peer_id.0.is_nil()
            || self.remote_session_id.0.is_nil()
            || self.project_id.is_some_and(|id| id.is_nil())
            || self.expected_scope_version <= 0
            || self.expected_policy_version < 0
            || self.idempotency_key.is_empty()
            || self.idempotency_key.len() > 128
            || self.idempotency_key.contains('\0')
        {
            return Err(POLICY_INVALID);
        }
        Ok(())
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SatelliteManagerPolicyRequestV1 {
    pub wire_version: u16,
    pub hub_installation_id: SatelliteUuidV1,
    pub sender_session_id: Uuid,
    pub request: AgentPushSatelliteManagerPolicyRequestV1,
    /// #7659: the operator's launch ceiling, the hub caller's whole effective
    /// grant as exact tuples
    /// ([`crate::satellite_launch_ceiling::pushed_launch_ceiling`]). The hub
    /// daemon stamps it ([`Self::with_operator_ceiling`]); it is outside
    /// `request`, so an agent's push can never name it. The satellite journals
    /// it with the push, and a seat whose list is later cleared inherits its
    /// host's usable providers inside it, not inside the pushed list.
    ///
    /// Mixed versions: omitted when absent, so a push without it is
    /// byte-identical for a satellite built before the field. Such a
    /// satellite refuses a push that carries it (this struct denies unknown
    /// fields) as a bare `satellite_policy_invalid`; the hub then sends the
    /// push again without it. A satellite reading a push without it stays
    /// bounded by the pushed list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_ceiling: Option<Vec<ManagerLaunchChoiceV2>>,
}
impl SatelliteManagerPolicyRequestV1 {
    pub fn validate(&self) -> Result<(), &'static str> {
        self.validate_wire()?;
        self.request.validate_received()
    }
    /// As [`Self::validate`], without the allowance pair (#6951).
    pub fn validate_shape(&self) -> Result<(), &'static str> {
        self.validate_wire()?;
        self.request.validate_shape()
    }
    fn validate_wire(&self) -> Result<(), &'static str> {
        let ceiling = self.launch_ceiling.as_deref();
        if self.wire_version != SATELLITE_WIRE_VERSION_V1
            || self.hub_installation_id.0.is_nil()
            || self.sender_session_id.is_nil()
            || ceiling.is_some_and(|c| !crate::satellite_launch_ceiling::valid_launch_ceiling(c))
        {
            return Err(POLICY_INVALID);
        }
        Ok(())
    }
    /// #7659, hub side: this push with the operator's ceiling stamped from
    /// the hub caller's effective `grant`. When the ceiling has a model-only
    /// entry and the hub's `effort_ceiling` bounds anything, the push also
    /// carries that ceiling as the seat's "Max effort" (#4457), so an entry
    /// inherited from the ceiling never runs above the hub's effort bound. A
    /// grant that cannot be sent leaves the push unchanged.
    #[must_use]
    pub fn with_operator_ceiling(
        mut self,
        grant: &[ManagerLaunchChoiceV2],
        effort_ceiling: Option<&str>,
    ) -> Self {
        self.launch_ceiling =
            crate::satellite_launch_ceiling::pushed_launch_ceiling(grant, effort_ceiling);
        let model_only = (self.launch_ceiling.iter().flatten()).any(|l| l.effort.is_none());
        let policy = &mut self.request.policy;
        if policy.max_effort.is_none() && model_only && bounds_effort(effort_ceiling) {
            policy.max_effort = effort_ceiling.map(str::to_string);
        }
        self
    }
    /// #7659: what an exact retry is compared by: the push without the
    /// ceiling. The ceiling is the hub's state at send time, not part of the
    /// caller's request, so a retry after the hub's grant changed (or after
    /// either side was upgraded) still replays its stored receipt.
    pub fn replay_payload(&self) -> serde_json::Result<serde_json::Value> {
        let mut payload = serde_json::to_value(self)?;
        if let Some(fields) = payload.as_object_mut() {
            fields.remove(crate::satellite_launch_ceiling::LAUNCH_CEILING_FIELD);
        }
        Ok(payload)
    }
    /// #7659: the journal row of this applied push: its `receipt` with the
    /// carried ceiling beside it.
    #[must_use]
    pub fn journal(&self, receipt: &serde_json::Value) -> serde_json::Value {
        crate::satellite_launch_ceiling::journal_with_ceiling(
            receipt,
            self.launch_ceiling.as_deref(),
        )
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SatelliteManagerPolicyReceiptV1 {
    pub hub_installation_id: SatelliteUuidV1,
    pub sender_session_id: Uuid,
    pub config: HarnessManagerPolicyConfigV2,
    pub deduplicated: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_manager_health_and_stale_error_shapes_round_trip() {
        let project = Uuid::new_v4();
        let old_row = serde_json::json!({"project_id": project, "launches": 0});
        let row: SatelliteManagerLaunchesV1 = serde_json::from_value(old_row.clone()).unwrap();
        assert_eq!(row.manager_session_id, None);
        assert_eq!(row.scope_version, None);
        assert_eq!(row.policy_version, None);
        assert_eq!(row.allowed_launches, None);
        assert_eq!(serde_json::to_value(&row).unwrap(), old_row);

        // An old hub ignores additive fields and still reads the original count.
        #[derive(Deserialize)]
        struct OldRow {
            project_id: Uuid,
            launches: u32,
        }
        let current = SatelliteManagerLaunchesV1 {
            manager_session_id: Some(Uuid::new_v4()),
            scope_version: Some(3),
            policy_version: Some(7),
            allowed_launches: Some(0),
            ..row
        };
        let wire = serde_json::to_value(&current).unwrap();
        let old: OldRow = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!((old.project_id, old.launches), (project, 0));
        assert_eq!(
            serde_json::from_value::<SatelliteManagerLaunchesV1>(wire).unwrap(),
            current
        );

        let legacy: crate::rpc::RpcError = serde_json::from_value(serde_json::json!({
            "code": crate::rpc::INTERNAL_ERROR,
            "message": format!("Policy denied: {POLICY_STALE}")
        }))
        .unwrap();
        assert_eq!(legacy.data, None);
        let facts: SatelliteManagerPolicyStaleV1 =
            serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(serde_json::to_value(facts).unwrap(), serde_json::json!({}));
        let error = SatelliteManagerPolicyStaleV1 {
            actual_scope_version: Some(3),
            actual_policy_version: Some(7),
            allowed_launches: Some(0),
            manager_session_id: current.manager_session_id,
        }
        .rpc_error();
        // Old hubs classify the exact code after the final prefix separator.
        assert_eq!(error.message.rsplit_once(": ").unwrap().1, POLICY_STALE);
        let round_trip: crate::rpc::RpcError =
            serde_json::from_value(serde_json::to_value(&error).unwrap()).unwrap();
        assert_eq!(round_trip.data, error.data);

        // The new list lives beside the legacy summary, whose old eight-row
        // validation limit must still admit a new satellite's health payload.
        let legacy_health = serde_json::json!({
            "daemon_version": "1.2.3", "uptime_seconds": 1,
            "sessions_running": 0, "sessions_waiting_approval": 0,
            "manager_launches": [old_row],
        });
        let mut health: crate::satellite::SatelliteHealthV1 =
            serde_json::from_value(legacy_health).unwrap();
        assert_eq!(health.manager_policies, None);
        let legacy_wire = serde_json::to_value(&health).unwrap();
        assert_eq!(legacy_wire["manager_policies"], serde_json::Value::Null);
        health.manager_policies = Some(vec![
                current;
                crate::satellite_dispatch::SATELLITE_INBOUND_MAX_ENTRIES
            ]);
        health.validate().unwrap();
        #[derive(Deserialize)]
        struct OldHealth {
            manager_launches: Vec<OldRow>,
        }
        let wire = serde_json::to_value(&health).unwrap();
        let old: OldHealth = serde_json::from_value(wire.clone()).unwrap();
        assert!(old.manager_launches.len() <= 8);
        let received: crate::satellite::SatelliteHealthV1 = serde_json::from_value(wire).unwrap();
        assert_eq!(received, health);
    }

    #[test]
    fn launch_summary_says_none_for_an_empty_seat_and_the_smallest_count_otherwise() {
        let row = |launches| SatelliteManagerLaunchesV1 {
            project_id: Uuid::new_v4(),
            launches,
            ..Default::default()
        };
        assert_eq!(launches_summary(&[]), None);
        assert_eq!(launches_summary(&[row(3)]).as_deref(), Some("3"));
        assert_eq!(launches_summary(&[row(3), row(0)]).as_deref(), Some("none"));
        assert!(NO_LAUNCH_CHOICES_HINT.contains("AgentPushSatelliteManagerPolicy"));
    }

    /// #7605: an empty list on a satellite seat inherits one provider-wide
    /// entry per usable provider; no usable provider inherits nothing, and
    /// the editor words the empty list as inheritance.
    #[test]
    fn a_satellite_seat_inherits_one_provider_wide_entry_per_usable_provider() {
        let launches = satellite_host_launches([
            SessionProvider::Claude,
            SessionProvider::Codex,
            SessionProvider::Claude,
        ]);
        assert_eq!(
            launches
                .iter()
                .map(|choice| choice.provider)
                .collect::<Vec<_>>(),
            vec![SessionProvider::Claude, SessionProvider::Codex]
        );
        let sonnet = ManagerLaunchChoiceV2 {
            provider: SessionProvider::Claude,
            model: "claude-sonnet-5".into(),
            effort: None,
        };
        assert!(launches.iter().all(ManagerLaunchChoiceV2::is_provider_wide));
        assert!(launches.iter().any(|choice| choice.allows(&sonnet)));
        let openrouter = ManagerLaunchChoiceV2 {
            provider: SessionProvider::OpenRouter,
            ..sonnet
        };
        assert!(!launches.iter().any(|choice| choice.allows(&openrouter)));
        assert_eq!(satellite_host_launches([]), vec![]);
        // The saved row round-trips; no row and an unreadable row list nothing.
        let saved = serde_json::to_string(&[SessionProvider::Codex]).unwrap();
        assert_eq!(
            saved_host_providers(Some(&saved)),
            vec![SessionProvider::Codex]
        );
        assert_eq!(saved_host_providers(None), vec![]);
        assert_eq!(saved_host_providers(Some("not json")), vec![]);
        assert!(NO_USABLE_PROVIDER_HINT.contains("log in a provider CLI"));
        for text in [
            EMPTY_ALLOWED_MODELS_ROW,
            EMPTY_ALLOWED_MODELS_HELP,
            EMPTY_ALLOWED_MODELS_SUMMARY,
        ] {
            assert!(text.contains("no restriction"), "{text}");
            assert!(text.contains("inherits"), "{text}");
        }
    }

    use crate::SessionProvider;
    use crate::harness_manager_v2::ManagerProviderLimitV2;
    use crate::portfolio_nodes::ManagerResourceCapsV1;
    #[test]
    fn explicit_launch_triples_and_every_provider_cap_must_fit_the_grant() {
        let choice = ManagerLaunchChoiceV2 {
            provider: SessionProvider::Claude,
            model: "model".into(),
            effort: Some("high".into()),
        };
        let caps = ManagerResourceCapsV1::from_policy(&ManagerPolicyV2 {
            max_created_sessions: 4,
            max_active_sessions: 3,
            provider_limits: vec![ManagerProviderLimitV2 {
                provider: SessionProvider::Claude,
                max_active: 2,
            }],
            ..Default::default()
        });
        let mut patch = SatelliteManagerPolicyPatchV1 {
            allowed_launches: vec![choice.clone()],
            max_created_sessions: Some(4),
            created_sessions_window_hours: Some(24),
            max_active_sessions: 3,
            provider_limits: Vec::new(),
            max_effort: None,
        };
        assert!(!patch.within(&[choice.clone()], &caps, None));
        patch.provider_limits = caps.provider_limits.clone();
        assert!(patch.within(&[choice.clone()], &caps, None));
        patch.provider_limits[0].max_active = 3;
        assert!(!patch.within(&[choice.clone()], &caps, None));
        patch.provider_limits[0].max_active = 1;
        patch.allowed_launches[0].effort = None;
        assert!(!patch.within(&[choice.clone()], &caps, None));
        let mut any = choice.clone();
        any.effort = None;
        assert!(patch.within(&[any.clone()], &caps, None));
        patch.allowed_launches = vec![choice.clone()];
        assert!(patch.within(&[any], &caps, None));
        patch.allowed_launches = vec![choice];
        patch.max_active_sessions = 4;
        assert!(!patch.within(&patch.allowed_launches, &caps, None));
        patch.allowed_launches.clear();
        assert_eq!(patch.validate(), Err(POLICY_INVALID));
    }

    /// #3416: the hub grant's number is per window, so a push compares as a
    /// rate: it cannot exceed the grant's sessions per hour, however the
    /// window is stated (#1003: the window is always stated with the count).
    #[test]
    fn a_pushed_created_sessions_allowance_cannot_exceed_the_grants_per_window_rate() {
        let choice = ManagerLaunchChoiceV2 {
            provider: SessionProvider::Claude,
            model: "model".into(),
            effort: Some("high".into()),
        };
        let caps = ManagerResourceCapsV1::from_policy(&ManagerPolicyV2 {
            max_created_sessions: 240,
            created_sessions_window_hours: 24,
            max_active_sessions: 3,
            provider_limits: vec![ManagerProviderLimitV2 {
                provider: SessionProvider::Claude,
                max_active: 2,
            }],
            ..Default::default()
        });
        let mut patch = SatelliteManagerPolicyPatchV1 {
            allowed_launches: vec![choice.clone()],
            max_created_sessions: Some(240),
            created_sessions_window_hours: Some(24),
            max_active_sessions: 3,
            provider_limits: caps.provider_limits.clone(),
            max_effort: None,
        };
        assert!(patch.within(&[choice.clone()], &caps, None));
        patch.max_created_sessions = Some(241);
        assert!(!patch.within(&[choice.clone()], &caps, None));
        // Half the window carries at most half the number.
        patch.created_sessions_window_hours = Some(12);
        patch.max_created_sessions = Some(120);
        assert!(patch.within(&[choice.clone()], &caps, None));
        patch.max_created_sessions = Some(121);
        assert!(!patch.within(&[choice.clone()], &caps, None));
        // #999: a longer window with the same average rate is a burst of twice
        // the cap inside one 24h window, so it is out of the grant, and the
        // refusal names the window it exceeds.
        patch.created_sessions_window_hours = Some(48);
        patch.max_created_sessions = Some(480);
        assert!(!patch.within(&[choice.clone()], &caps, None));
        let reason = patch.refusal(&[choice.clone()], &caps, None).unwrap();
        assert!(reason.starts_with(POLICY_BOUNDS), "{reason}");
        assert!(reason.contains("240 per 24h"), "{reason}");
        // A longer window carrying no more than the cap is contained.
        patch.max_created_sessions = Some(240);
        assert!(patch.within(&[choice], &caps, None));
        let mut policy = ManagerPolicyV2::default();
        patch.apply(&mut policy);
        assert_eq!(policy.created_sessions_window_hours, 48);
        assert_eq!(policy.max_created_sessions, 240);
        patch.created_sessions_window_hours = Some(0);
        assert_eq!(patch.validate(), Err(POLICY_INVALID));
    }

    /// #1003: an omitted window never silently changes the saved window. A
    /// push with neither field keeps the operator's saved allowance, and a
    /// count without its window is refused with the missing field named,
    /// both at validation and in the hub's bounds check (before any link
    /// effect).
    #[test]
    fn an_omitted_window_keeps_the_saved_window_and_a_count_needs_its_window() {
        let choice = opus(Some("high"));
        let caps = ManagerResourceCapsV1::from_policy(&ManagerPolicyV2 {
            max_created_sessions: 240,
            created_sessions_window_hours: 24,
            max_active_sessions: 3,
            ..Default::default()
        });
        let saved = ManagerPolicyV2 {
            max_created_sessions: 30,
            created_sessions_window_hours: 6,
            ..Default::default()
        };
        let mut patch = patch_of(vec![choice.clone()]);
        patch.max_created_sessions = None;
        patch.created_sessions_window_hours = None;
        assert_eq!(patch.validate(), Ok(()));
        assert_eq!(patch.refusal(&[choice.clone()], &caps, None), None);
        let mut policy = saved.clone();
        patch.apply(&mut policy);
        assert_eq!(policy.created_sessions_window_hours, 6);
        assert_eq!(policy.max_created_sessions, 30);
        assert_eq!(policy.allowed_launches, patch.allowed_launches);

        patch.max_created_sessions = Some(10);
        assert_eq!(patch.validate(), Err(POLICY_WINDOW_REQUIRED));
        let reason = patch.refusal(&[choice.clone()], &caps, None).unwrap();
        assert!(reason.starts_with(POLICY_INVALID), "{reason}");
        assert!(reason.contains("created_sessions_window_hours"), "{reason}");

        patch.max_created_sessions = None;
        patch.created_sessions_window_hours = Some(6);
        assert_eq!(patch.validate(), Err(POLICY_COUNT_REQUIRED));
        assert!(
            (patch.refusal(&[choice.clone()], &caps, None).unwrap())
                .contains("max_created_sessions is required")
        );

        // Both stated: applied exactly as pushed, after the burst check.
        patch.max_created_sessions = Some(10);
        patch.created_sessions_window_hours = Some(1);
        assert_eq!(patch.validate(), Ok(()));
        assert_eq!(patch.refusal(&[choice], &caps, None), None);
        let mut policy = saved;
        patch.apply(&mut policy);
        assert_eq!(policy.created_sessions_window_hours, 1);
        assert_eq!(policy.max_created_sessions, 10);
    }

    /// #1003: strict as a sender, lenient as a receiver. A satellite reads an
    /// older hub's count-only push, saving the count per the default 24 h
    /// window and replacing any saved window (the older hub proved count per
    /// 24 h); a window-only push is refused on both sides; neither keeps the
    /// saved allowance.
    #[test]
    fn a_satellite_reads_an_older_hubs_count_only_push_as_count_per_the_default_window() {
        let saved = ManagerPolicyV2 {
            max_created_sessions: 30,
            created_sessions_window_hours: 6,
            ..Default::default()
        };
        let allowance = |policy: &ManagerPolicyV2| {
            (
                policy.max_created_sessions,
                policy.created_sessions_window_hours,
            )
        };
        let mut patch = patch_of(vec![opus(Some("high"))]);
        patch.max_created_sessions = Some(10);
        patch.created_sessions_window_hours = None;
        // The sender refuses it; the receiver reads it.
        assert_eq!(patch.validate(), Err(POLICY_WINDOW_REQUIRED));
        assert_eq!(patch.validate_received(), Ok(()));
        assert_eq!(patch.received_allowance(), Ok(Some((10, None))));
        let mut policy = saved.clone();
        patch.apply(&mut policy);
        assert_eq!(
            allowance(&policy),
            (10, 24),
            "count-only is count per 24 h, replacing the saved 6 h window"
        );
        let mut fresh = ManagerPolicyV2::default();
        patch.apply(&mut fresh);
        assert_eq!(
            allowance(&fresh),
            (10, 24),
            "no saved window: the same 24 h"
        );

        // A window alone re-times the saved count unproven: refused on both sides.
        patch.max_created_sessions = None;
        patch.created_sessions_window_hours = Some(1);
        assert_eq!(patch.validate(), Err(POLICY_COUNT_REQUIRED));
        assert_eq!(patch.validate_received(), Err(POLICY_COUNT_REQUIRED));
        let mut policy = saved.clone();
        patch.apply(&mut policy);
        assert_eq!(allowance(&policy), (30, 6));

        // Neither keeps both; a pair is applied as pushed; both sides agree.
        patch.created_sessions_window_hours = None;
        assert_eq!(
            (patch.validate(), patch.validate_received()),
            (Ok(()), Ok(()))
        );
        let mut policy = saved.clone();
        patch.apply(&mut policy);
        assert_eq!(allowance(&policy), (30, 6));
        patch.max_created_sessions = Some(5);
        patch.created_sessions_window_hours = Some(2);
        assert_eq!(
            (patch.validate(), patch.validate_received()),
            (Ok(()), Ok(()))
        );
        let mut policy = saved;
        patch.apply(&mut policy);
        assert_eq!(allowance(&policy), (5, 2));
    }

    /// #1003: the request-level checks. A push to a seat with no saved policy
    /// (`expected_policy_version` 0) must state the pair, since neither would
    /// save the default of zero sessions; with a saved policy neither is fine.
    #[test]
    fn a_first_push_states_the_allowance_pair_and_the_wire_keeps_the_old_shape() {
        let request = |version, count, window| AgentPushSatelliteManagerPolicyRequestV1 {
            project_id: None,
            peer_id: SatelliteUuidV1(Uuid::new_v4()),
            remote_session_id: SatelliteUuidV1(Uuid::new_v4()),
            expected_scope_version: 1,
            expected_policy_version: version,
            idempotency_key: "k".into(),
            policy: SatelliteManagerPolicyPatchV1 {
                max_created_sessions: count,
                created_sessions_window_hours: window,
                ..patch_of(vec![opus(Some("high"))])
            },
        };
        for check in [
            AgentPushSatelliteManagerPolicyRequestV1::validate,
            AgentPushSatelliteManagerPolicyRequestV1::validate_received,
        ] {
            // #6951: version 0 may be a stale view of a saved seat, so the
            // envelope check lets a neither-push through; the satellite
            // judges it against its actual saved policy.
            assert_eq!(check(&request(0, None, None)), Ok(()));
            assert_eq!(check(&request(0, Some(4), Some(24))), Ok(()));
            assert_eq!(check(&request(3, None, None)), Ok(()));
            assert_eq!(check(&request(3, Some(4), Some(24))), Ok(()));
            assert_eq!(
                check(&request(3, None, Some(24))),
                Err(POLICY_COUNT_REQUIRED)
            );
        }
        // The satellite's no-saved-policy rule and the shape check that
        // leaves the pair to it (#6951).
        assert_eq!(
            request(0, None, None).require_allowance_without_saved_policy(),
            Err(POLICY_ALLOWANCE_REQUIRED)
        );
        assert_eq!(
            request(0, Some(4), None).require_allowance_without_saved_policy(),
            Ok(())
        );
        for (count, window) in [(Some(4), None), (None, Some(24)), (None, None)] {
            assert_eq!(request(3, count, window).validate_shape(), Ok(()));
        }
        assert_eq!(
            request(3, None, Some(24)).validate_allowance_received(),
            Err(POLICY_COUNT_REQUIRED)
        );
        assert_eq!(
            request(3, Some(4), None).validate_allowance_received(),
            Ok(())
        );
        let mut empty = request(3, None, None);
        empty.policy.allowed_launches.clear();
        assert_eq!(empty.validate_shape(), Err(POLICY_INVALID));
        // A satellite's refusal reaches the hub caller with the field named.
        let remote = format!("Invalid parameter: {POLICY_COUNT_REQUIRED}");
        assert_eq!(allowance_reason_in(&remote), Some(POLICY_COUNT_REQUIRED));
        assert_eq!(allowance_reason_in("Invalid parameter: other text"), None);
        // The old hub's count-only push validates only as a receiver.
        let count_only = request(3, Some(4), None);
        assert_eq!(count_only.validate(), Err(POLICY_WINDOW_REQUIRED));
        assert_eq!(count_only.validate_received(), Ok(()));

        // A pair serializes to the shape the pre-change struct reads (a
        // required count, an optional window); neither omits both keys.
        #[derive(Debug, Deserialize)]
        #[serde(deny_unknown_fields)]
        #[allow(dead_code)]
        struct PatchBeforePair {
            allowed_launches: Vec<ManagerLaunchChoiceV2>,
            max_created_sessions: u16,
            #[serde(default)]
            created_sessions_window_hours: Option<u16>,
            max_active_sessions: u16,
            provider_limits: Vec<ManagerProviderLimitV2>,
        }
        let pair = serde_json::to_value(request(3, Some(4), Some(24)).policy).unwrap();
        assert_eq!(pair["max_created_sessions"], 4);
        assert_eq!(pair["created_sessions_window_hours"], 24);
        serde_json::from_value::<PatchBeforePair>(pair).unwrap();
        let neither = serde_json::to_value(request(3, None, None).policy).unwrap();
        assert!(neither.get("max_created_sessions").is_none(), "{neither}");
        assert!(
            neither.get("created_sessions_window_hours").is_none(),
            "{neither}"
        );
        assert!(serde_json::from_value::<PatchBeforePair>(neither).is_err());
    }

    /// #999: a grant with two governing windows (a daily total and an hourly
    /// burst ceiling) keeps both through the intersection, and a push must
    /// fit each; the refusal names the window it could exceed.
    #[test]
    fn a_push_is_proven_against_every_governing_window_of_the_grant() {
        let choice = opus(Some("high"));
        let policy = |sessions, window| ManagerPolicyV2 {
            max_created_sessions: sessions,
            created_sessions_window_hours: window,
            max_active_sessions: 3,
            ..Default::default()
        };
        let mut caps = ManagerResourceCapsV1::from_policy(&policy(240, 24));
        caps.intersect(&policy(100, 1));
        assert_eq!(caps.created_windows().count(), 2, "{caps:?}");
        let mut patch = patch_of(vec![choice.clone()]);
        let mut with = |sessions, window| {
            patch.max_created_sessions = Some(sessions);
            patch.created_sessions_window_hours = Some(window);
            patch.refusal(&[choice.clone()], &caps, None)
        };
        // The daily number alone discards the hourly burst ceiling.
        let reason = with(240, 24).expect("a burst of 240 in one hour");
        assert!(reason.starts_with(POLICY_BOUNDS), "{reason}");
        assert!(reason.contains("100 per 1h"), "{reason}");
        assert!(
            with(200, 24)
                .expect("200 in one hour")
                .contains("100 per 1h")
        );
        // 100 per hour fits the hourly bound but could reach 2400 in a day.
        assert!(with(100, 1).expect("2400 in a day").contains("240 per 24h"));
        // 10 per hour fits both; so do 5 per hour and 100 per day.
        assert_eq!(with(10, 1), None);
        assert_eq!(with(5, 1), None);
        assert_eq!(with(100, 24), None);
    }

    fn opus(effort: Option<&str>) -> ManagerLaunchChoiceV2 {
        ManagerLaunchChoiceV2 {
            provider: SessionProvider::Claude,
            model: "claude-opus-5-5".into(),
            effort: effort.map(str::to_string),
        }
    }

    fn patch_of(launches: Vec<ManagerLaunchChoiceV2>) -> SatelliteManagerPolicyPatchV1 {
        SatelliteManagerPolicyPatchV1 {
            allowed_launches: launches,
            max_created_sessions: Some(4),
            created_sessions_window_hours: Some(24),
            max_active_sessions: 3,
            provider_limits: Vec::new(),
            max_effort: None,
        }
    }

    /// #4457: a push never lets the satellite exceed the hub's effective
    /// effort ceiling. A model-only entry travels with the ceiling the hub
    /// stamps; a pinned entry above the ceiling, or a carried ceiling above
    /// the hub's, is out of bounds. A top ceiling bounds nothing and is not
    /// carried.
    #[test]
    fn a_push_carries_the_hub_effort_ceiling_and_never_exceeds_it() {
        let caps = ManagerResourceCapsV1::from_policy(&ManagerPolicyV2 {
            max_created_sessions: 4,
            max_active_sessions: 3,
            ..Default::default()
        });
        let hub = [opus(None)];
        let mut patch = patch_of(vec![opus(None)]);
        assert!(
            !patch.within(&hub, &caps, Some("high")),
            "no carried ceiling"
        );
        assert!(
            patch.within(&hub, &caps, None),
            "an unbounded hub carries none"
        );
        patch.carry_ceiling(Some("high"));
        assert_eq!(patch.max_effort.as_deref(), Some("high"));
        assert!(patch.within(&hub, &caps, Some("high")));
        patch.validate().unwrap();
        // A lower carried ceiling narrows; a higher one is out of bounds.
        patch.max_effort = Some("medium".into());
        assert!(patch.within(&hub, &caps, Some("high")));
        patch.max_effort = Some("max".into());
        assert!(!patch.within(&hub, &caps, Some("high")));
        // A pinned entry is admitted at its effort under the hub's ceiling.
        let pinned = patch_of(vec![opus(Some("high"))]);
        assert!(pinned.within(&hub, &caps, Some("high")));
        let above = patch_of(vec![opus(Some("xhigh"))]);
        assert!(!above.within(&hub, &caps, Some("high")));
        assert!(above.within(&hub, &caps, None));
        // A pinned-only push needs no carried ceiling, so it stays uncapped.
        let mut pinned = pinned;
        pinned.carry_ceiling(Some("high"));
        assert_eq!(pinned.max_effort, None);
        // The top of the scale bounds nothing and is not carried.
        let mut top = patch_of(vec![opus(None)]);
        top.carry_ceiling(Some(crate::model_control::EFFORT_CEILING_TOP));
        assert_eq!(top.max_effort, None);
        assert!(top.within(&hub, &caps, Some(crate::model_control::EFFORT_CEILING_TOP)));
        // The satellite saves a carried ceiling as the seat's Max effort and
        // keeps its own when none is carried.
        let mut policy = ManagerPolicyV2 {
            max_effort: Some("low".into()),
            ..Default::default()
        };
        top.apply(&mut policy);
        assert_eq!(policy.max_effort.as_deref(), Some("low"));
        patch.max_effort = Some("high".into());
        patch.apply(&mut policy);
        assert_eq!(policy.max_effort.as_deref(), Some("high"));
        // An invalid carried ceiling is refused like any malformed field.
        patch.max_effort = Some("turbo".into());
        assert_eq!(patch.validate(), Err(POLICY_INVALID));
    }

    /// #4459: the mixed-version fence. A satellite built before the field
    /// parses the patch with `deny_unknown_fields`, so it refuses a capped
    /// push outright instead of reading its model-only entries as any
    /// effort; an uncapped push stays byte-identical and readable by it.
    #[test]
    fn a_satellite_that_predates_max_effort_refuses_a_capped_push() {
        /// The patch as a satellite before #4457 reads it.
        #[derive(Debug, Deserialize)]
        #[serde(deny_unknown_fields)]
        #[allow(dead_code)]
        struct PatchBeforeMaxEffort {
            allowed_launches: Vec<ManagerLaunchChoiceV2>,
            max_created_sessions: u16,
            #[serde(default)]
            created_sessions_window_hours: Option<u16>,
            max_active_sessions: u16,
            provider_limits: Vec<ManagerProviderLimitV2>,
        }
        let mut patch = patch_of(vec![opus(None)]);
        let uncapped = serde_json::to_value(&patch).unwrap();
        assert!(uncapped.get("max_effort").is_none(), "{uncapped}");
        serde_json::from_value::<PatchBeforeMaxEffort>(uncapped).unwrap();
        patch.carry_ceiling(Some("low"));
        let capped = serde_json::to_value(&patch).unwrap();
        assert_eq!(capped["max_effort"], "low");
        assert!(serde_json::from_value::<PatchBeforeMaxEffort>(capped.clone()).is_err());
        // A current satellite reads the ceiling and saves it with the list.
        let read: SatelliteManagerPolicyPatchV1 = serde_json::from_value(capped).unwrap();
        assert_eq!(read, patch);
        let mut policy = ManagerPolicyV2::default();
        read.apply(&mut policy);
        assert_eq!(policy.max_effort.as_deref(), Some("low"));
    }
}
