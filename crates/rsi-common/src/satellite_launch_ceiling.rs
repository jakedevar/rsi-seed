//! #7659: the operator's launch ceiling on a satellite, and what an empty
//! launch list on a satellite manager seat inherits under it.
//!
//! #7605 made an empty list on a satellite seat inherit every provider its
//! host can launch. Nothing on the satellite keeps a logged-in provider out,
//! so a seat whose hub-pushed list was cleared admitted providers the
//! operator's hub grant excludes. The operator's restriction reaches a
//! satellite only through the hub: a policy push now also carries the hub
//! caller's whole effective grant (the ceiling), which the satellite journals
//! with the push. The inherited set is the host's usable providers inside
//! that ceiling, never the pushed seat list, so a clear still means "no
//! restriction of the seat's own".
use crate::SessionProvider;
use crate::harness_manager_v2::ManagerLaunchChoiceV2;
use crate::satellite_manager_policy::{
    NO_LAUNCH_CHOICES_HINT, NO_USABLE_PROVIDER_HINT, satellite_host_launches, saved_host_providers,
};
use serde::Deserialize;

/// The key a hub push's journal row (`satellite_policy` in
/// `harness_manager_v2_events`) holds the ceiling under, beside the receipt.
pub const LAUNCH_CEILING_FIELD: &str = "launch_ceiling";

/// Most entries a pushed ceiling holds. A hub whose effective grant is larger
/// sends no ceiling, and the satellite stays bounded by the pushed list.
pub const LAUNCH_CEILING_MAX_ENTRIES: usize = 256;

/// The byte limit of one `harness_manager_v2_events` payload. A journal row
/// that would pass it is written without the ceiling, never refused.
const JOURNAL_MAX_BYTES: usize = 65536;

/// Appended to a launch refusal on a satellite seat whose empty list inherits
/// under the ceiling its hub pushed.
pub const OPERATOR_CEILING_HINT: &str = "the seat's empty launch list inherits this satellite's own providers inside the operator's launch ceiling the hub last pushed, and this launch is outside it; the operator widens the hub's grant and the hub pushes again with AgentPushSatelliteManagerPolicy";

/// Appended to a launch refusal on a satellite seat whose newest hub push
/// recorded no ceiling (a hub built before #7659).
pub const HUB_PUSH_BOUND_HINT: &str = "the seat's empty launch list inherits this satellite's own providers, bounded by the launch list the hub last pushed because that push recorded no operator ceiling (an older hub); a push from a newer hub with AgentPushSatelliteManagerPolicy records the ceiling and widens what the empty list inherits";

/// The ceiling a hub push carries: the hub caller's effective grant as exact
/// tuples, without repeats. `None` (no ceiling is sent, so the satellite
/// stays bounded by the pushed list) when the grant has no exact tuple, has
/// more than [`LAUNCH_CEILING_MAX_ENTRIES`], or the hub's `effort_ceiling`
/// cannot be ranked: a model-only ceiling entry is bounded on the satellite
/// by the seat's "Max effort", which the push must then be able to carry.
#[must_use]
pub fn pushed_launch_ceiling(
    grant: &[ManagerLaunchChoiceV2],
    effort_ceiling: Option<&str>,
) -> Option<Vec<ManagerLaunchChoiceV2>> {
    if effort_ceiling.is_some_and(|c| crate::model_control::effort_ceiling_rank(c).is_none()) {
        return None;
    }
    let mut ceiling: Vec<ManagerLaunchChoiceV2> = Vec::new();
    // #3417: a provider-wide entry is charged against the hub's own spend; a
    // satellite carries exact tuples only.
    for choice in grant.iter().filter(|choice| !choice.is_provider_wide()) {
        if !ceiling.contains(choice) {
            ceiling.push(choice.clone());
        }
    }
    valid_launch_ceiling(&ceiling).then_some(ceiling)
}

/// What a satellite accepts as a ceiling: one to
/// [`LAUNCH_CEILING_MAX_ENTRIES`] well-formed exact tuples.
#[must_use]
pub fn valid_launch_ceiling(ceiling: &[ManagerLaunchChoiceV2]) -> bool {
    (1..=LAUNCH_CEILING_MAX_ENTRIES).contains(&ceiling.len())
        && ceiling.iter().all(|choice| choice.validate().is_ok())
}

/// `receipt` (a push's journal row) with `ceiling` beside it. The receipt
/// alone when no ceiling came, or when the row would pass the payload limit.
#[must_use]
pub fn journal_with_ceiling(
    receipt: &serde_json::Value,
    ceiling: Option<&[ManagerLaunchChoiceV2]>,
) -> serde_json::Value {
    let mut journal = receipt.clone();
    let (Some(ceiling), Some(fields)) = (ceiling, journal.as_object_mut()) else {
        return journal;
    };
    fields.insert(LAUNCH_CEILING_FIELD.to_owned(), serde_json::json!(ceiling));
    match serde_json::to_string(&journal) {
        Ok(text) if text.len() <= JOURNAL_MAX_BYTES => journal,
        _ => receipt.clone(),
    }
}

/// The two facts read from a hub push's journal row. Everything else in the
/// row (the receipt) is ignored, and an unreadable row yields no entry.
#[derive(Default, Deserialize)]
struct HubPushJournal {
    #[serde(default)]
    launch_ceiling: Option<Vec<ManagerLaunchChoiceV2>>,
    #[serde(default)]
    config: JournalConfig,
}

#[derive(Default, Deserialize)]
struct JournalConfig {
    #[serde(default)]
    policy: JournalPolicy,
}

#[derive(Default, Deserialize)]
struct JournalPolicy {
    #[serde(default)]
    allowed_launches: Vec<ManagerLaunchChoiceV2>,
}

/// What bounds the host providers an empty satellite seat list inherits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SatelliteInheritBoundV1 {
    /// No hub ever pushed this project's policy: nothing stands above the
    /// satellite's own operator, so every usable provider is inherited
    /// (#7605).
    Host,
    /// The newest hub push recorded the operator's ceiling.
    OperatorCeiling,
    /// The newest hub push recorded no ceiling (an older hub). Fail safe:
    /// the list that push saved bounds the seat until a newer hub pushes.
    LastHubPush,
}

/// What an empty launch list on a satellite manager seat inherits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SatelliteInheritanceV1 {
    pub launches: Vec<ManagerLaunchChoiceV2>,
    pub bound: SatelliteInheritBoundV1,
    /// Whether the host has proved any provider usable.
    pub host_usable: bool,
}

impl SatelliteInheritanceV1 {
    /// Resolve the inherited set from the saved
    /// [`HOST_LAUNCH_PROVIDERS_KEY`](crate::satellite_manager_policy::HOST_LAUNCH_PROVIDERS_KEY)
    /// row and the journal row of the project's newest hub push (`None`: no
    /// hub ever pushed). Under a hub bound the result is that bound's exact
    /// tuples of the providers the host can launch, in the bound's order.
    #[must_use]
    pub fn resolve(host_providers: Option<&str>, newest_hub_push: Option<&str>) -> Self {
        let usable = saved_host_providers(host_providers);
        let host_usable = !usable.is_empty();
        let Some(raw) = newest_hub_push else {
            return Self {
                launches: satellite_host_launches(usable),
                bound: SatelliteInheritBoundV1::Host,
                host_usable,
            };
        };
        let journal: HubPushJournal = serde_json::from_str(raw).unwrap_or_default();
        let (bound, entries) = match journal.launch_ceiling {
            Some(ceiling) => (SatelliteInheritBoundV1::OperatorCeiling, ceiling),
            None => (
                SatelliteInheritBoundV1::LastHubPush,
                journal.config.policy.allowed_launches,
            ),
        };
        Self {
            launches: usable_entries(&entries, &usable),
            bound,
            host_usable,
        }
    }

    /// [`Self::resolve`] of the two rows as the store reads them.
    #[must_use]
    pub fn of_saved(host_providers: Option<String>, newest_hub_push: Option<String>) -> Self {
        Self::resolve(host_providers.as_deref(), newest_hub_push.as_deref())
    }

    /// The launches a seat inherits; none for a seat that inherits no host.
    #[must_use]
    pub fn launches_of(host: Option<Self>) -> Vec<ManagerLaunchChoiceV2> {
        host.map(|host| host.launches).unwrap_or_default()
    }

    /// The hint a refused launch appends (`; <hint>`, or nothing) for a seat
    /// with an empty list and no live ancestor. `host` is `None` for a seat
    /// that inherits no host (a hub seat, or a restriction that forbids the
    /// fallback); `nothing_allowed` when the resolved list is empty.
    #[must_use]
    pub fn refusal_hint(host: Option<&Self>, nothing_allowed: bool) -> String {
        let hint = match host {
            None => nothing_allowed.then_some(NO_LAUNCH_CHOICES_HINT),
            Some(host) if !host.host_usable => Some(NO_USABLE_PROVIDER_HINT),
            Some(host) => match host.bound {
                SatelliteInheritBoundV1::Host => None,
                SatelliteInheritBoundV1::OperatorCeiling => Some(OPERATOR_CEILING_HINT),
                SatelliteInheritBoundV1::LastHubPush => Some(HUB_PUSH_BOUND_HINT),
            },
        };
        hint.map(|hint| format!("; {hint}")).unwrap_or_default()
    }
}

/// The entries of `bound` whose provider the host can launch, without repeats.
fn usable_entries(
    bound: &[ManagerLaunchChoiceV2],
    usable: &[SessionProvider],
) -> Vec<ManagerLaunchChoiceV2> {
    let mut launches: Vec<ManagerLaunchChoiceV2> = Vec::new();
    for choice in bound {
        if usable.contains(&choice.provider) && !launches.contains(choice) {
            launches.push(choice.clone());
        }
    }
    launches
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::satellite_manager_policy::{
        AgentPushSatelliteManagerPolicyRequestV1, POLICY_INVALID, SatelliteManagerPolicyPatchV1,
        SatelliteManagerPolicyRequestV1,
    };
    use uuid::Uuid;

    fn choice(
        provider: SessionProvider,
        model: &str,
        effort: Option<&str>,
    ) -> ManagerLaunchChoiceV2 {
        ManagerLaunchChoiceV2 {
            provider,
            model: model.into(),
            effort: effort.map(str::to_owned),
        }
    }

    fn sonnet() -> ManagerLaunchChoiceV2 {
        choice(SessionProvider::Claude, "claude-sonnet-5", None)
    }

    fn opus() -> ManagerLaunchChoiceV2 {
        choice(SessionProvider::Claude, "claude-opus-5", Some("high"))
    }

    fn router() -> ManagerLaunchChoiceV2 {
        choice(SessionProvider::OpenRouter, "vendor/model", None)
    }

    fn codex() -> ManagerLaunchChoiceV2 {
        choice(SessionProvider::Codex, "gpt-6-astra", Some("high"))
    }

    fn host(providers: &[SessionProvider]) -> String {
        serde_json::to_string(providers).unwrap()
    }

    /// A push's journal row as the satellite writes it: the receipt, whose
    /// config holds the saved (pushed) list, with the ceiling beside it.
    fn journal(
        pushed: &[ManagerLaunchChoiceV2],
        ceiling: Option<&[ManagerLaunchChoiceV2]>,
    ) -> String {
        let receipt = serde_json::json!({
            "hub_installation_id": Uuid::new_v4(),
            "sender_session_id": Uuid::new_v4(),
            "config": {"row_version": 2, "policy": {"allowed_launches": pushed}},
            "deduplicated": false,
        });
        journal_with_ceiling(&receipt, ceiling).to_string()
    }

    fn wire(launch_ceiling: Option<Vec<ManagerLaunchChoiceV2>>) -> SatelliteManagerPolicyRequestV1 {
        SatelliteManagerPolicyRequestV1 {
            wire_version: crate::satellite::SATELLITE_WIRE_VERSION_V1,
            hub_installation_id: crate::satellite::SatelliteUuidV1(Uuid::new_v4()),
            sender_session_id: Uuid::new_v4(),
            request: AgentPushSatelliteManagerPolicyRequestV1 {
                project_id: None,
                peer_id: crate::satellite::SatelliteUuidV1(Uuid::new_v4()),
                remote_session_id: crate::satellite::SatelliteUuidV1(Uuid::new_v4()),
                expected_scope_version: 1,
                expected_policy_version: 1,
                idempotency_key: "push".into(),
                policy: SatelliteManagerPolicyPatchV1 {
                    allowed_launches: vec![opus()],
                    max_created_sessions: Some(1),
                    created_sessions_window_hours: Some(24),
                    max_active_sessions: 1,
                    provider_limits: Vec::new(),
                    max_effort: None,
                },
            },
            launch_ceiling,
        }
    }

    /// The operator's case: the hub pushed a list, the ceiling it recorded
    /// excludes Codex, and the list was cleared. Claude is inherited from the
    /// whole ceiling (not only the pushed list); Codex stays out although the
    /// host is logged in to it.
    #[test]
    fn a_cleared_list_inherits_the_usable_providers_inside_the_operator_ceiling() {
        let ceiling = [opus(), sonnet(), router()];
        let row = journal(&[opus()], Some(&ceiling));
        let usable = host(&[SessionProvider::Claude, SessionProvider::Codex]);
        let inherited = SatelliteInheritanceV1::resolve(Some(&usable), Some(&row));
        assert_eq!(inherited.bound, SatelliteInheritBoundV1::OperatorCeiling);
        assert_eq!(inherited.launches, vec![opus(), sonnet()]);
        assert!(inherited.host_usable);
        let hint = SatelliteInheritanceV1::refusal_hint(Some(&inherited), false);
        assert_eq!(hint, format!("; {OPERATOR_CEILING_HINT}"));
        // A later login is inherited only where the ceiling lists it.
        let wider = host(&[
            SessionProvider::Claude,
            SessionProvider::Codex,
            SessionProvider::OpenRouter,
        ]);
        assert_eq!(
            SatelliteInheritanceV1::resolve(Some(&wider), Some(&row)).launches,
            vec![opus(), sonnet(), router()]
        );
    }

    /// A push from a hub built before the ceiling records none: the seat is
    /// bounded by the pushed list, and the hint names the newer hub push.
    #[test]
    fn a_push_without_a_ceiling_bounds_the_seat_by_the_pushed_list() {
        let row = journal(&[opus(), router()], None);
        assert!(!row.contains(LAUNCH_CEILING_FIELD));
        let usable = host(&[SessionProvider::Claude, SessionProvider::Codex]);
        let inherited = SatelliteInheritanceV1::resolve(Some(&usable), Some(&row));
        assert_eq!(inherited.bound, SatelliteInheritBoundV1::LastHubPush);
        assert_eq!(inherited.launches, vec![opus()]);
        let hint = SatelliteInheritanceV1::refusal_hint(Some(&inherited), false);
        assert_eq!(hint, format!("; {HUB_PUSH_BOUND_HINT}"));
        assert!(HUB_PUSH_BOUND_HINT.contains("newer hub"));
        // A journal row that cannot be read proves no bound: nothing is
        // inherited, and the seat is still treated as hub-pushed.
        let unreadable = SatelliteInheritanceV1::resolve(Some(&usable), Some("not json"));
        assert_eq!(unreadable.bound, SatelliteInheritBoundV1::LastHubPush);
        assert_eq!(unreadable.launches, vec![]);
    }

    /// A satellite no hub ever pushed to has nothing above its own operator:
    /// every usable provider is inherited as before (#7605).
    #[test]
    fn a_seat_no_hub_pushed_to_inherits_every_usable_provider() {
        let usable = host(&[SessionProvider::Claude, SessionProvider::Codex]);
        let inherited = SatelliteInheritanceV1::resolve(Some(&usable), None);
        assert_eq!(inherited.bound, SatelliteInheritBoundV1::Host);
        assert_eq!(
            inherited.launches,
            satellite_host_launches([SessionProvider::Claude, SessionProvider::Codex])
        );
        assert_eq!(
            SatelliteInheritanceV1::refusal_hint(Some(&inherited), false),
            ""
        );
        // No usable provider names the fix on the satellite, under any bound.
        for push in [None, Some(journal(&[opus()], Some(&[opus()])))] {
            let none = SatelliteInheritanceV1::resolve(None, push.as_deref());
            assert_eq!(none.launches, vec![]);
            assert_eq!(
                SatelliteInheritanceV1::refusal_hint(Some(&none), true),
                format!("; {NO_USABLE_PROVIDER_HINT}")
            );
        }
        // A seat that inherits no host keeps the general hint.
        assert_eq!(
            SatelliteInheritanceV1::refusal_hint(None, true),
            format!("; {NO_LAUNCH_CHOICES_HINT}")
        );
        assert_eq!(SatelliteInheritanceV1::refusal_hint(None, false), "");
    }

    /// The hub sends its grant as exact tuples; a grant it cannot send whole
    /// or cannot bound by effort sends no ceiling at all.
    #[test]
    fn the_hub_sends_its_exact_grant_or_no_ceiling() {
        let any_claude = satellite_host_launches([SessionProvider::Claude]);
        let mut grant = vec![opus(), sonnet(), opus()];
        grant.extend(any_claude.clone());
        assert_eq!(
            pushed_launch_ceiling(&grant, Some("high")),
            Some(vec![opus(), sonnet()])
        );
        assert_eq!(
            pushed_launch_ceiling(&grant, None),
            Some(vec![opus(), sonnet()])
        );
        assert_eq!(pushed_launch_ceiling(&grant, Some("unranked-effort")), None);
        assert_eq!(pushed_launch_ceiling(&any_claude, None), None);
        let many: Vec<_> = (0..=LAUNCH_CEILING_MAX_ENTRIES)
            .map(|n| choice(SessionProvider::Claude, &format!("model-{n}"), None))
            .collect();
        assert_eq!(pushed_launch_ceiling(&many, None), None);
        assert!(valid_launch_ceiling(&many[1..]));
        assert!(!valid_launch_ceiling(&[]));
        assert!(!valid_launch_ceiling(&any_claude));
    }

    /// Mixed fleet. A push from a hub built before the ceiling still reads,
    /// with no ceiling. A hub's push without one is byte-identical to the old
    /// wire, and one with a ceiling is refused by a satellite built before
    /// the field (every wire struct denies unknown fields), which is why the
    /// hub then sends the old shape.
    #[test]
    fn an_older_hubs_push_reads_without_a_ceiling_and_the_old_wire_is_unchanged() {
        #[derive(Debug, Deserialize)]
        #[serde(deny_unknown_fields)]
        #[allow(dead_code)]
        struct OldWire {
            wire_version: u16,
            hub_installation_id: crate::satellite::SatelliteUuidV1,
            sender_session_id: Uuid,
            request: AgentPushSatelliteManagerPolicyRequestV1,
        }
        let old = serde_json::to_value(wire(None)).unwrap();
        assert_eq!(old.get(LAUNCH_CEILING_FIELD), None);
        serde_json::from_value::<OldWire>(old.clone()).unwrap();
        let read: SatelliteManagerPolicyRequestV1 = serde_json::from_value(old.clone()).unwrap();
        assert_eq!(read.launch_ceiling, None);
        read.validate().unwrap();

        let carried = wire(Some(vec![opus(), sonnet()]));
        carried.validate().unwrap();
        carried.validate_shape().unwrap();
        let new = serde_json::to_value(&carried).unwrap();
        assert!(serde_json::from_value::<OldWire>(new.clone()).is_err());
        let read: SatelliteManagerPolicyRequestV1 = serde_json::from_value(new).unwrap();
        assert_eq!(read.launch_ceiling, Some(vec![opus(), sonnet()]));
        // An exact retry replays whatever ceiling the hub holds by then.
        assert_eq!(carried.replay_payload().unwrap(), {
            let mut same = carried.clone();
            same.launch_ceiling = None;
            serde_json::to_value(same).unwrap()
        });
        // A ceiling that is empty or names a provider-wide entry is refused.
        for bad in [vec![], satellite_host_launches([SessionProvider::Codex])] {
            let bad = wire(Some(bad));
            assert_eq!(bad.validate(), Err(POLICY_INVALID));
            assert_eq!(bad.validate_shape(), Err(POLICY_INVALID));
        }
    }

    /// The hub stamps its grant on the wire and, when that grant has a
    /// model-only entry, the effort ceiling that bounds it on the satellite.
    #[test]
    fn the_stamped_wire_carries_the_ceiling_and_the_effort_that_bounds_it() {
        let grant = [opus(), sonnet(), codex()];
        let stamped = wire(None).with_operator_ceiling(&grant, Some("high"));
        assert_eq!(stamped.launch_ceiling.as_deref(), Some(&grant[..]));
        assert_eq!(stamped.request.policy.max_effort.as_deref(), Some("high"));
        // Every entry pins its effort, or the hub ceiling bounds nothing: the
        // seat keeps its own "Max effort".
        let pinned = wire(None).with_operator_ceiling(&[opus(), codex()], Some("high"));
        assert_eq!(pinned.request.policy.max_effort, None);
        let unbounded = wire(None).with_operator_ceiling(&grant, None);
        assert_eq!(unbounded.request.policy.max_effort, None);
        assert!(unbounded.launch_ceiling.is_some());
        // A grant that cannot be sent leaves the old wire exactly.
        let unsent = wire(None).with_operator_ceiling(&grant, Some("unranked-effort"));
        assert_eq!(unsent.launch_ceiling, None);
        assert_eq!(unsent.request.policy.max_effort, None);
    }

    /// The journal row keeps the receipt readable and drops a ceiling that
    /// would pass the event payload limit rather than fail the push.
    #[test]
    fn the_journal_row_keeps_the_receipt_and_never_passes_the_payload_limit() {
        let receipt = serde_json::json!({"config": {"policy": {"allowed_launches": [opus()]}}});
        let row = journal_with_ceiling(&receipt, Some(&[sonnet()]));
        assert_eq!(row["config"], receipt["config"]);
        assert_eq!(row[LAUNCH_CEILING_FIELD], serde_json::json!([sonnet()]));
        assert_eq!(journal_with_ceiling(&receipt, None), receipt);
        let huge: Vec<_> = (0..LAUNCH_CEILING_MAX_ENTRIES)
            .map(|n| {
                choice(
                    SessionProvider::Claude,
                    &format!("{n}{}", "m".repeat(250)),
                    None,
                )
            })
            .collect();
        assert!(valid_launch_ceiling(&huge));
        assert_eq!(journal_with_ceiling(&receipt, Some(&huge)), receipt);
    }
}
