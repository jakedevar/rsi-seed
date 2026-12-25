//! #7605: an empty launch list on a satellite manager seat is no restriction
//! of its own. With no grant above it, the seat inherits the providers its
//! host last proved usable (the list the daemon publishes at each CLI login
//! probe: logged-in CLIs and configured credentials). An explicit list still
//! restricts, a host with no usable provider still refuses and names the
//! fix, and the fallback never widens a restriction the operator set
//! elsewhere. Child of the delegation tests for the node fixtures.

use super::*;
use rsi_common::harness_manager::HarnessManagerConfigV1;
use rsi_common::harness_manager_v2::ConfigureHarnessManagerPolicyRequestV2;
use rsi_common::provider_grant::ManagerProviderGrantV2;
use rsi_common::satellite::SatelliteUuidV1;
use rsi_common::satellite_dispatch::SatelliteInboundPolicyV1;
use rsi_common::satellite_manager_policy::{
    HOST_LAUNCH_PROVIDERS_KEY, NO_LAUNCH_CHOICES_HINT, NO_USABLE_PROVIDER_HINT,
    satellite_host_launches,
};

/// Publish the providers this host can launch, as the daemon's login probe
/// does.
fn publish(store: &Store, providers: &[SessionProvider]) {
    store
        .set_daemon_setting(
            HOST_LAUNCH_PROVIDERS_KEY,
            &serde_json::to_string(providers).unwrap(),
        )
        .unwrap();
}

fn codex() -> ManagerLaunchChoiceV2 {
    ManagerLaunchChoiceV2 {
        provider: SessionProvider::Codex,
        model: "gpt-6-astra".into(),
        effort: Some("high".into()),
    }
}

fn openrouter() -> ManagerLaunchChoiceV2 {
    ManagerLaunchChoiceV2 {
        provider: SessionProvider::OpenRouter,
        model: "vendor/some-model".into(),
        effort: None,
    }
}

/// The operator of this host allows one hub to deliver: a paired satellite.
fn pair_with_a_hub(store: &Store) {
    store
        .put_satellite_inbound_policy(&SatelliteInboundPolicyV1 {
            allowed_hub_installations: vec![SatelliteUuidV1(Uuid::new_v4())],
            ..Default::default()
        })
        .unwrap();
}

/// A project with an operator-appointed manager seat and no portfolio above.
fn independent_seat(store: &Store) -> HarnessManagerConfigV1 {
    let a = project(store, "A");
    let seat = session(store, Some(a));
    store
        .configure_harness_manager(&ConfigureHarnessManagerRequestV1 {
            project_id: a,
            session_id: seat,
            group_ids: vec![],
            epic_ids: None,
            expected_row_version: 0,
        })
        .unwrap()
}

fn save_policy(store: &Store, config: &HarnessManagerConfigV1, policy: ManagerPolicyV2) {
    let version = store
        .get_harness_manager_policy(config.project_id)
        .unwrap()
        .map_or(0, |saved| saved.row_version);
    store
        .configure_harness_manager_policy(&ConfigureHarnessManagerPolicyRequestV2 {
            project_id: config.project_id,
            expected_scope_version: config.row_version,
            expected_policy_version: version,
            idempotency_key: format!("save-{version}"),
            policy,
        })
        .unwrap();
}

/// The hub's health row for the seat: (effective launches, saved launches).
fn health_row(store: &Store, config: &HarnessManagerConfigV1) -> (u32, Option<u32>) {
    let row = store
        .satellite_manager_launches()
        .unwrap()
        .into_iter()
        .find(|row| row.project_id == config.project_id)
        .unwrap();
    (row.launches, row.allowed_launches)
}

fn not_granted(allowed: &[ManagerLaunchChoiceV2]) -> String {
    format!(
        "manager_v2_launch_not_granted: allowed_launches={}",
        serde_json::to_string(allowed).unwrap()
    )
}

/// The operator's case: the list is cleared on a satellite seat, and the
/// seat launches a model of a provider its host can launch.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn an_empty_list_on_a_satellite_seat_inherits_the_hosts_usable_providers() {
    let store = Store::open_in_memory().unwrap();
    let seat = independent_seat(&store);
    publish(&store, &[SessionProvider::Claude]);
    // Not a satellite yet: a seat with nothing to inherit launches nothing.
    assert_eq!(
        store.manager_effective_launches(&seat, &[]).unwrap(),
        vec![]
    );
    assert_eq!(
        refusal(store.manager_launch_policy_gate(&seat, &[], None, &launch())),
        format!("{}; {NO_LAUNCH_CHOICES_HINT}", not_granted(&[]))
    );

    pair_with_a_hub(&store);
    let inherited = satellite_host_launches([SessionProvider::Claude]);
    assert_eq!(
        store.manager_effective_launches(&seat, &[]).unwrap(),
        inherited
    );
    store
        .manager_launch_policy_gate(&seat, &[], None, &launch())
        .unwrap();
    // A provider the host cannot launch is not inherited, and the refusal
    // lists what is.
    assert!(
        refusal(store.manager_launch_policy_gate(&seat, &[], None, &codex()))
            .starts_with(&not_granted(&inherited))
    );

    // The list follows the host: a later login adds a provider, a logout or
    // a removed credential takes it away again.
    publish(
        &store,
        &[SessionProvider::Codex, SessionProvider::OpenRouter],
    );
    for admitted in [codex(), openrouter()] {
        store
            .manager_launch_policy_gate(&seat, &[], None, &admitted)
            .unwrap();
    }
    assert!(
        refusal(store.manager_launch_policy_gate(&seat, &[], None, &launch())).starts_with(
            &not_granted(&satellite_host_launches([
                SessionProvider::Codex,
                SessionProvider::OpenRouter
            ]))
        )
    );
}

/// An explicit list on a satellite seat is resolved exactly as before: only
/// its entries launch, whatever the host could run. This is also what a hub
/// push saves, so a push still narrows.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn an_explicit_list_on_a_satellite_seat_still_restricts() {
    let store = Store::open_in_memory().unwrap();
    let seat = independent_seat(&store);
    pair_with_a_hub(&store);
    publish(
        &store,
        &[
            SessionProvider::Claude,
            SessionProvider::Codex,
            SessionProvider::OpenRouter,
        ],
    );
    let own = vec![launch()];
    assert_eq!(store.manager_effective_launches(&seat, &own).unwrap(), own);
    store
        .manager_launch_policy_gate(&seat, &own, None, &launch())
        .unwrap();
    for refused in [
        codex(),
        openrouter(),
        ManagerLaunchChoiceV2 {
            model: "claude-sonnet-5-5".into(),
            ..launch()
        },
    ] {
        assert!(
            refusal(store.manager_launch_policy_gate(&seat, &own, None, &refused))
                .starts_with(&not_granted(&own)),
            "{refused:?}"
        );
    }
    // The saved list is what the hub reads back: one explicit choice.
    save_policy(
        &store,
        &seat,
        ManagerPolicyV2 {
            allowed_launches: own,
            ..tier_policy(1)
        },
    );
    assert_eq!(health_row(&store, &seat), (1, Some(1)));
}

/// The seat's own "Max effort" still bounds what it inherits: the inherited
/// entries name no effort, so the ceiling decides.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn the_seats_effort_ceiling_bounds_what_it_inherits() {
    let store = Store::open_in_memory().unwrap();
    let seat = independent_seat(&store);
    pair_with_a_hub(&store);
    publish(&store, &[SessionProvider::Claude]);
    store
        .manager_launch_policy_gate(&seat, &[], Some("high"), &launch())
        .unwrap();
    assert!(
        refusal(store.manager_launch_policy_gate(&seat, &[], Some("low"), &launch()))
            .starts_with(rsi_common::harness_manager_v2::MANAGER_LAUNCH_EFFORT_ABOVE_CEILING)
    );
}

/// The edge the old hint described for every satellite seat: the host has
/// proved no provider usable, so there is nothing to inherit. The refusal
/// stays, and its hint names the fix on the satellite.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_satellite_with_no_usable_provider_refuses_and_names_the_fix() {
    let store = Store::open_in_memory().unwrap();
    let seat = independent_seat(&store);
    pair_with_a_hub(&store);
    let no_provider = format!("{}; {NO_USABLE_PROVIDER_HINT}", not_granted(&[]));
    // Nothing published yet, then a published empty list: both refuse.
    assert_eq!(
        refusal(store.manager_launch_policy_gate(&seat, &[], None, &launch())),
        no_provider
    );
    publish(&store, &[]);
    assert_eq!(
        store.manager_effective_launches(&seat, &[]).unwrap(),
        vec![]
    );
    assert_eq!(
        refusal(store.manager_launch_policy_gate(&seat, &[], None, &launch())),
        no_provider
    );
    // The health row the hub reads says the same, until a provider is usable.
    save_policy(&store, &seat, tier_policy(1));
    assert_eq!(health_row(&store, &seat), (0, Some(0)));
    publish(&store, &[SessionProvider::Claude]);
    assert_eq!(health_row(&store, &seat), (1, Some(0)));
}

/// A seat a portfolio grant appointed inherits that grant. When the operator
/// removes the grant the seat fails closed, on a satellite too: removing a
/// grant is a restriction the host fallback must not widen.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_delegated_seat_that_lost_its_grant_never_inherits_the_host() {
    use rsi_common::portfolio_nodes::RevokePortfolioNodeRequestV1;
    let store = Store::open_in_memory().unwrap();
    let a = project(&store, "A");
    pair_with_a_hub(&store);
    publish(&store, &[SessionProvider::Claude, SessionProvider::Codex]);
    let (node, seat) = operator_node(&store, "global", &[a], None, 0);
    appoint(
        &store,
        seat,
        &appoint_request(AppointChildTargetV1::Project { project_id: a }, "inherit"),
    )
    .unwrap();
    let pm = store.get_harness_manager(a).unwrap().unwrap();
    // Under the grant: its list, not the host's (Codex is usable here).
    assert_eq!(
        store.manager_effective_launches(&pm, &[]).unwrap(),
        vec![launch()]
    );
    assert!(
        refusal(store.manager_launch_policy_gate(&pm, &[], None, &codex()))
            .starts_with("manager_v2_launch_not_granted")
    );
    store
        .revoke_portfolio_node(&RevokePortfolioNodeRequestV1 {
            node_id: node.node_id,
            expected_grant_version: node.grant.grant_version,
            expected_authority_epoch: node.authority_epoch,
            idempotency_key: "remove-last-ancestor".into(),
        })
        .unwrap();
    assert_eq!(store.manager_effective_launches(&pm, &[]).unwrap(), vec![]);
    assert_eq!(
        refusal(store.manager_launch_policy_gate(&pm, &[], None, &launch())),
        format!("{}; {NO_LAUNCH_CHOICES_HINT}", not_granted(&[]))
    );
}

/// A policy that carries a provider grant bounds its seat to that grant
/// (#4925: spent or not), so the seat inherits nothing from the host.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_seat_bounded_by_a_provider_grant_never_inherits_the_host() {
    let store = Store::open_in_memory().unwrap();
    let seat = independent_seat(&store);
    pair_with_a_hub(&store);
    publish(
        &store,
        &[SessionProvider::Claude, SessionProvider::OpenRouter],
    );
    save_policy(&store, &seat, tier_policy(1));
    store
        .manager_launch_policy_gate(&seat, &[], None, &launch())
        .unwrap();
    save_policy(
        &store,
        &seat,
        ManagerPolicyV2 {
            provider_grants: vec![ManagerProviderGrantV2 {
                provider: SessionProvider::OpenRouter,
                budget_usd: 5.0,
                expires_at: None,
                efforts: vec!["high".into()],
                enable_bench: false,
                granted_at: None,
            }],
            ..tier_policy(1)
        },
    );
    let effective = store.manager_effective_launches(&seat, &[]).unwrap();
    assert!(
        effective
            .iter()
            .all(|choice| choice.provider == SessionProvider::OpenRouter
                && choice.effort.as_deref() == Some("high")),
        "{effective:?}"
    );
    assert_eq!(effective.len(), 1);
    assert!(
        refusal(store.manager_launch_policy_gate(&seat, &[], None, &launch()))
            .starts_with("manager_v2_launch_not_granted")
    );
}

// #7659: the operator's restriction on the hub bounds what a hub-pushed seat
// inherits. Nothing on a satellite keeps a logged-in provider out, so the
// push records the hub caller's whole grant (the ceiling) and a cleared list
// inherits inside it.

fn sonnet() -> ManagerLaunchChoiceV2 {
    ManagerLaunchChoiceV2 {
        model: "claude-sonnet-5-5".into(),
        ..launch()
    }
}

/// This host's operator allows `hub` to deliver to the seat.
fn pair_seat_with(store: &Store, seat: &HarnessManagerConfigV1, hub: Uuid) {
    store
        .put_satellite_inbound_policy(&SatelliteInboundPolicyV1 {
            allowed_hub_installations: vec![SatelliteUuidV1(hub)],
            scope_roots: vec![SatelliteUuidV1(seat.manager_session_id)],
            ..Default::default()
        })
        .unwrap();
}

/// The real receiving entry point of `AgentPushSatelliteManagerPolicy`: the
/// hub saves `list` on the seat and, from #7659 on, carries its `ceiling`.
fn hub_push(
    store: &Store,
    seat: &HarnessManagerConfigV1,
    hub: Uuid,
    list: Vec<ManagerLaunchChoiceV2>,
    ceiling: Option<Vec<ManagerLaunchChoiceV2>>,
) {
    use rsi_common::satellite_manager_policy::{
        AgentPushSatelliteManagerPolicyRequestV1, SatelliteManagerPolicyPatchV1,
        SatelliteManagerPolicyRequestV1,
    };
    let version = store
        .get_harness_manager_policy(seat.project_id)
        .unwrap()
        .map_or(0, |saved| saved.row_version);
    store
        .apply_hub_manager_policy(&SatelliteManagerPolicyRequestV1 {
            wire_version: rsi_common::satellite::SATELLITE_WIRE_VERSION_V1,
            hub_installation_id: SatelliteUuidV1(hub),
            sender_session_id: Uuid::new_v4(),
            request: AgentPushSatelliteManagerPolicyRequestV1 {
                project_id: None,
                peer_id: SatelliteUuidV1(Uuid::new_v4()),
                remote_session_id: SatelliteUuidV1(seat.manager_session_id),
                expected_scope_version: seat.row_version,
                expected_policy_version: version,
                idempotency_key: format!("push-{version}"),
                policy: SatelliteManagerPolicyPatchV1 {
                    allowed_launches: list,
                    max_created_sessions: Some(4),
                    created_sessions_window_hours: Some(24),
                    max_active_sessions: 2,
                    provider_limits: Vec::new(),
                    max_effort: None,
                },
            },
            launch_ceiling: ceiling,
        })
        .unwrap();
}

/// The operator clears the seat's saved list; returns the saved (empty) list.
fn clear_list(store: &Store, seat: &HarnessManagerConfigV1) -> Vec<ManagerLaunchChoiceV2> {
    let saved = store
        .get_harness_manager_policy(seat.project_id)
        .unwrap()
        .unwrap();
    save_policy(
        store,
        seat,
        ManagerPolicyV2 {
            allowed_launches: Vec::new(),
            ..saved.policy
        },
    );
    let cleared = store
        .get_harness_manager_policy(seat.project_id)
        .unwrap()
        .unwrap();
    cleared.policy.allowed_launches
}

/// The defect: the hub pushed a list, the operator's hub grant excludes
/// Codex, and the list is cleared on a satellite that is logged in to Codex.
/// The clear is no restriction of the seat's own, so it widens the seat from
/// the pushed list to the whole ceiling; the operator's restriction binds, so
/// Codex stays refused.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_cleared_hub_pushed_list_inherits_inside_the_operator_ceiling_and_refuses_codex() {
    use rsi_common::satellite_launch_ceiling::OPERATOR_CEILING_HINT;
    let store = Store::open_in_memory().unwrap();
    let seat = independent_seat(&store);
    let hub = Uuid::new_v4();
    pair_seat_with(&store, &seat, hub);
    publish(&store, &[SessionProvider::Claude, SessionProvider::Codex]);
    let ceiling = vec![launch(), sonnet(), openrouter()];
    hub_push(&store, &seat, hub, vec![launch()], Some(ceiling));

    // The pushed list is explicit: only its entry launches.
    let pushed = vec![launch()];
    store
        .manager_launch_policy_gate(&seat, &pushed, None, &launch())
        .unwrap();
    assert!(
        refusal(store.manager_launch_policy_gate(&seat, &pushed, None, &sonnet()))
            .starts_with(&not_granted(&pushed))
    );

    let own = clear_list(&store, &seat);
    assert_eq!(own, vec![]);
    // Usable providers inside the ceiling: both Claude tuples, and neither
    // the OpenRouter tuple (no credential here) nor anything of Codex.
    let inherited = vec![launch(), sonnet()];
    assert_eq!(
        store.manager_effective_launches(&seat, &own).unwrap(),
        inherited
    );
    for admitted in [launch(), sonnet()] {
        store
            .manager_launch_policy_gate(&seat, &own, None, &admitted)
            .unwrap();
    }
    assert_eq!(
        refusal(store.manager_launch_policy_gate(&seat, &own, None, &codex())),
        format!("{}; {OPERATOR_CEILING_HINT}", not_granted(&inherited))
    );
    assert_eq!(health_row(&store, &seat), (2, Some(0)));
    // A provider that becomes usable later is inherited where the ceiling
    // lists it; Codex is still logged in and still refused.
    publish(
        &store,
        &[
            SessionProvider::Claude,
            SessionProvider::Codex,
            SessionProvider::OpenRouter,
        ],
    );
    store
        .manager_launch_policy_gate(&seat, &own, None, &openrouter())
        .unwrap();
    assert!(
        refusal(store.manager_launch_policy_gate(&seat, &own, None, &codex()))
            .starts_with(&not_granted(&[launch(), sonnet(), openrouter()]))
    );
}

/// A push from a hub built before the ceiling records none. Fail safe: the
/// cleared seat admits only the pushed tuples of usable providers, and the
/// refusal says a newer hub push widens it. The newest push decides.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_cleared_list_pushed_by_an_older_hub_admits_only_the_pushed_usable_tuples() {
    use rsi_common::satellite_launch_ceiling::HUB_PUSH_BOUND_HINT;
    let store = Store::open_in_memory().unwrap();
    let seat = independent_seat(&store);
    let hub = Uuid::new_v4();
    pair_seat_with(&store, &seat, hub);
    publish(&store, &[SessionProvider::Claude, SessionProvider::Codex]);
    hub_push(&store, &seat, hub, vec![launch(), openrouter()], None);
    let own = clear_list(&store, &seat);

    let inherited = vec![launch()];
    assert_eq!(
        store.manager_effective_launches(&seat, &own).unwrap(),
        inherited
    );
    store
        .manager_launch_policy_gate(&seat, &own, None, &launch())
        .unwrap();
    for refused in [sonnet(), codex(), openrouter()] {
        assert_eq!(
            refusal(store.manager_launch_policy_gate(&seat, &own, None, &refused)),
            format!("{}; {HUB_PUSH_BOUND_HINT}", not_granted(&inherited)),
            "{refused:?}"
        );
    }
    assert_eq!(health_row(&store, &seat), (1, Some(0)));

    // A newer hub pushes the same list with its ceiling; cleared again, the
    // seat inherits the ceiling's usable tuples.
    hub_push(
        &store,
        &seat,
        hub,
        vec![launch(), openrouter()],
        Some(vec![launch(), sonnet(), openrouter()]),
    );
    let own = clear_list(&store, &seat);
    assert_eq!(
        store.manager_effective_launches(&seat, &own).unwrap(),
        vec![launch(), sonnet()]
    );
    store
        .manager_launch_policy_gate(&seat, &own, None, &sonnet())
        .unwrap();
}
