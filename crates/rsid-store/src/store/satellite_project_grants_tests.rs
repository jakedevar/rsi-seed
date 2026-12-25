use super::SatelliteProjectLaunchDecision;
use crate::store::Store;
use crate::store::tests::make_test_session;
use chrono::Utc;
use rsi_common::harness_manager::ConfigureHarnessManagerRequestV1;
use rsi_common::satellite::SatelliteUuidV1;
use rsi_common::satellite_dispatch::SatelliteInboundPolicyV1;
use rsi_common::satellite_host_tuning::SatelliteHostTuningEditV1;
use rsi_common::satellite_project_grant::{
    SatelliteGrantStarterV1, SatelliteLaunchTupleV1, SatelliteProjectGrantV1,
    SatelliteProjectLaunchRefusalV1,
};
use rsi_common::types::{SessionProvider, SessionStatus};
use uuid::Uuid;

struct Rig {
    store: Store,
    hub: Uuid,
    hub_project: Uuid,
    local_project: Uuid,
}

fn rig() -> Rig {
    Rig {
        store: Store::open_in_memory().expect("in-memory store"),
        hub: Uuid::new_v4(),
        hub_project: Uuid::new_v4(),
        local_project: crate::store::d04_test_project_id(),
    }
}

impl Rig {
    fn grant(&self, enabled: bool) -> SatelliteProjectGrantV1 {
        SatelliteProjectGrantV1 {
            name: "rsi".into(),
            hub_installation_id: SatelliteUuidV1(self.hub),
            hub_project_id: SatelliteUuidV1(self.hub_project),
            local_project_id: SatelliteUuidV1(self.local_project),
            enabled,
            revision: 0,
            launch_tuples: vec![SatelliteLaunchTupleV1 {
                provider: SessionProvider::Claude,
                model: "claude-opus-5-5".into(),
                effort: Some("high".into()),
            }],
            starters: vec![SatelliteGrantStarterV1::IssuePipeline],
            max_concurrent_sessions: 1,
            budget_cents: 500,
            expires_at: None,
        }
    }

    fn put(&self, hubs: Vec<Uuid>, grants: Option<Vec<SatelliteProjectGrantV1>>) {
        self.store
            .put_satellite_inbound_policy(&SatelliteInboundPolicyV1 {
                allowed_hub_installations: hubs.into_iter().map(SatelliteUuidV1).collect(),
                scope_projects: vec![SatelliteUuidV1(self.local_project)],
                project_grants: grants,
                ..Default::default()
            })
            .unwrap();
    }

    fn appoint_seat(&self) -> Uuid {
        let mut session = make_test_session();
        session.status = SessionStatus::Running;
        self.store.insert_session(&session).unwrap();
        self.store
            .configure_harness_manager(&ConfigureHarnessManagerRequestV1 {
                project_id: self.local_project,
                session_id: session.id,
                epic_ids: None,
                group_ids: Vec::new(),
                expected_row_version: 0,
            })
            .unwrap();
        session.id
    }

    fn decide(&self, hub: Uuid, hub_project: Uuid) -> SatelliteProjectLaunchDecision {
        self.store
            .satellite_project_launch_decision(hub, hub_project, Utc::now())
            .unwrap()
    }

    fn decision(&self) -> SatelliteProjectLaunchDecision {
        self.decide(self.hub, self.hub_project)
    }

    fn stored_grants(&self) -> Vec<SatelliteProjectGrantV1> {
        self.store
            .satellite_inbound_policy()
            .unwrap()
            .project_grants
            .unwrap_or_default()
    }
}

fn refused(refusal: SatelliteProjectLaunchRefusalV1) -> SatelliteProjectLaunchDecision {
    SatelliteProjectLaunchDecision::Refused(refusal)
}

fn allowed_seat(decision: &SatelliteProjectLaunchDecision) -> Option<Uuid> {
    match decision {
        SatelliteProjectLaunchDecision::Allowed {
            seat_session_id, ..
        } => Some(*seat_session_id),
        SatelliteProjectLaunchDecision::Refused(_) => None,
    }
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_fresh_store_grants_nothing_and_a_saved_grant_defaults_off() {
    let rig = rig();
    assert_eq!(
        rig.store.satellite_inbound_policy().unwrap(),
        SatelliteInboundPolicyV1::default()
    );
    assert_eq!(
        rig.decision(),
        refused(SatelliteProjectLaunchRefusalV1::NotGranted)
    );
    rig.appoint_seat();
    let unset: SatelliteProjectGrantV1 = serde_json::from_str(&format!(
        r#"{{"name":"rsi","hub_installation_id":"{}","hub_project_id":"{}","local_project_id":"{}"}}"#,
        rig.hub, rig.hub_project, rig.local_project
    ))
    .unwrap();
    rig.put(vec![rig.hub], Some(vec![unset]));
    let stored = rig.stored_grants();
    assert_eq!(stored.len(), 1);
    assert!(!stored[0].enabled);
    assert_eq!(stored[0].revision, 1);
    assert_eq!(
        rig.decision(),
        refused(SatelliteProjectLaunchRefusalV1::Disabled)
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn pairing_message_scope_and_qa_alone_allow_zero_launches() {
    let rig = rig();
    let seat = rig.appoint_seat();
    rig.put(vec![rig.hub], None);
    let scope = rig.store.satellite_scope_status().unwrap();
    assert_eq!(
        scope.inbound[0].seat_session_id,
        Some(SatelliteUuidV1(seat))
    );
    assert_eq!(
        rig.decision(),
        refused(SatelliteProjectLaunchRefusalV1::NotGranted)
    );
    rig.put(vec![rig.hub], Some(vec![rig.grant(true)]));
    assert_eq!(allowed_seat(&rig.decision()), Some(seat));
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn revocation_takes_effect_on_the_next_decision() {
    let rig = rig();
    let seat = rig.appoint_seat();
    rig.put(vec![rig.hub], Some(vec![rig.grant(true)]));
    assert_eq!(allowed_seat(&rig.decision()), Some(seat));
    let first_revision = rig.stored_grants()[0].revision;

    rig.put(vec![rig.hub], Some(vec![rig.grant(false)]));
    assert_eq!(
        rig.decision(),
        refused(SatelliteProjectLaunchRefusalV1::Disabled)
    );
    let disabled_revision = rig.stored_grants()[0].revision;
    assert!(disabled_revision > first_revision);

    rig.put(vec![rig.hub], Some(vec![rig.grant(true)]));
    assert_eq!(allowed_seat(&rig.decision()), Some(seat));
    assert!(rig.stored_grants()[0].revision > disabled_revision);

    rig.put(Vec::new(), None);
    assert_eq!(
        rig.decision(),
        refused(SatelliteProjectLaunchRefusalV1::HubNotAllowed)
    );

    rig.put(vec![rig.hub], Some(Vec::new()));
    assert_eq!(
        rig.decision(),
        refused(SatelliteProjectLaunchRefusalV1::NotGranted)
    );
    assert_eq!(
        rig.store.satellite_inbound_policy().unwrap().project_grants,
        None
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_wrong_hub_project_or_installation_is_refused() {
    let rig = rig();
    let seat = rig.appoint_seat();
    let other_hub = Uuid::new_v4();
    rig.put(vec![rig.hub, other_hub], Some(vec![rig.grant(true)]));
    assert_eq!(allowed_seat(&rig.decision()), Some(seat));
    assert_eq!(
        rig.decide(other_hub, rig.hub_project),
        refused(SatelliteProjectLaunchRefusalV1::NotGranted)
    );
    assert_eq!(
        rig.decide(rig.hub, Uuid::new_v4()),
        refused(SatelliteProjectLaunchRefusalV1::NotGranted)
    );
    assert_eq!(
        rig.decide(rig.hub, rig.local_project),
        refused(SatelliteProjectLaunchRefusalV1::NotGranted)
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn an_allowed_project_without_an_appointed_seat_allows_nothing() {
    let rig = rig();
    rig.put(vec![rig.hub], Some(vec![rig.grant(true)]));
    assert_eq!(
        rig.decision(),
        refused(SatelliteProjectLaunchRefusalV1::NoAppointedSeat)
    );
    let status = rig.store.satellite_scope_status().unwrap().project_grants;
    assert_eq!(status.len(), 1);
    assert_eq!(
        status[0].refusal,
        Some(SatelliteProjectLaunchRefusalV1::NoAppointedSeat)
    );
    let seat = rig.appoint_seat();
    assert_eq!(allowed_seat(&rig.decision()), Some(seat));
    let status = rig.store.satellite_scope_status().unwrap().project_grants;
    assert_eq!(status[0].refusal, None);
    assert_eq!(status[0].seat_session_id, Some(SatelliteUuidV1(seat)));
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn an_old_shaped_put_keeps_the_grants_and_an_old_store_reads_back_unchanged() {
    let rig = rig();
    let old = SatelliteInboundPolicyV1 {
        allowed_hub_installations: vec![SatelliteUuidV1(rig.hub)],
        scope_projects: vec![SatelliteUuidV1(rig.local_project)],
        ..Default::default()
    };
    rig.store.put_satellite_inbound_policy(&old).unwrap();
    let read = rig.store.satellite_inbound_policy().unwrap();
    assert_eq!(read.project_grants_generation, Some(1));
    assert_eq!(read.project_grants, None);
    let without_generation = SatelliteInboundPolicyV1 {
        project_grants_generation: None,
        ..read
    };
    assert_eq!(
        serde_json::to_string(&without_generation).unwrap(),
        serde_json::to_string(&old).unwrap()
    );
    rig.store.put_satellite_inbound_policy(&old).unwrap();
    assert_eq!(
        rig.generation(),
        Some(1),
        "an unchanged hub list never advances"
    );

    rig.put(vec![rig.hub], Some(vec![rig.grant(true)]));
    let granted = rig.stored_grants();
    rig.store.put_satellite_inbound_policy(&old).unwrap();
    assert_eq!(rig.stored_grants(), granted);
    assert_eq!(granted[0].name, "rsi");
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn grant_revisions_are_daemon_assigned_and_never_reused() {
    let rig = rig();
    let mut forged = rig.grant(true);
    forged.revision = 99;
    rig.put(vec![rig.hub], Some(vec![forged]));
    assert_eq!(rig.stored_grants()[0].revision, 1);
    rig.put(vec![rig.hub], Some(vec![rig.grant(true)]));
    assert_eq!(rig.stored_grants()[0].revision, 1);
    rig.put(vec![rig.hub], Some(Vec::new()));
    rig.put(vec![rig.hub], Some(vec![rig.grant(true)]));
    assert_eq!(rig.stored_grants()[0].revision, 2);
    let mut too_many = rig.grant(true);
    too_many.max_concurrent_sessions = 5;
    assert!(
        rig.store
            .put_satellite_inbound_policy(&SatelliteInboundPolicyV1 {
                project_grants: Some(vec![too_many]),
                ..Default::default()
            })
            .is_err()
    );
    assert_eq!(rig.stored_grants()[0].revision, 2);
}

impl Rig {
    fn try_put(
        &self,
        hubs: Vec<Uuid>,
        grants: Option<Vec<SatelliteProjectGrantV1>>,
        generation: Option<u64>,
    ) -> crate::error::Result<()> {
        self.store
            .put_satellite_inbound_policy(&SatelliteInboundPolicyV1 {
                allowed_hub_installations: hubs.into_iter().map(SatelliteUuidV1).collect(),
                scope_projects: vec![SatelliteUuidV1(self.local_project)],
                project_grants: grants,
                project_grants_generation: generation,
                ..Default::default()
            })
    }

    fn try_local_put(
        &self,
        hubs: Vec<Uuid>,
        grants: Option<Vec<SatelliteProjectGrantV1>>,
    ) -> crate::error::Result<()> {
        self.store.put_satellite_inbound_policy_as_local_operator(
            &SatelliteInboundPolicyV1 {
                allowed_hub_installations: hubs.into_iter().map(SatelliteUuidV1).collect(),
                scope_projects: vec![SatelliteUuidV1(self.local_project)],
                project_grants: grants,
                ..Default::default()
            },
            &SatelliteHostTuningEditV1::default(),
        )
    }

    fn raw_grants_row(&self) -> Option<String> {
        use rusqlite::OptionalExtension;
        self.store
            .conn
            .query_row(
                "SELECT value FROM daemon_settings WHERE key=?1",
                [super::SATELLITE_PROJECT_GRANTS_KEY],
                |row| row.get(0),
            )
            .optional()
            .unwrap()
    }

    fn generation(&self) -> Option<u64> {
        self.store
            .satellite_inbound_policy()
            .unwrap()
            .project_grants_generation
    }
}

fn refusal_text(result: crate::error::Result<()>) -> String {
    result.expect_err("the put is refused").to_string()
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn re_adding_an_allowed_hub_does_not_reactivate_its_dormant_enabled_grant_k2() {
    let rig = rig();
    rig.appoint_seat();
    rig.put(vec![rig.hub], Some(vec![rig.grant(true)]));
    assert!(allowed_seat(&rig.decision()).is_some());
    rig.put(Vec::new(), None);
    assert_eq!(
        rig.decision(),
        refused(SatelliteProjectLaunchRefusalV1::HubNotAllowed)
    );

    let without_grants = refusal_text(rig.try_local_put(vec![rig.hub], None));
    assert!(without_grants.contains("rsi"), "{without_grants}");
    assert!(
        without_grants.contains("satellite_project_grant_reactivation"),
        "{without_grants}"
    );

    let unchanged = rig.stored_grants();
    let with_same_grants = refusal_text(rig.try_local_put(vec![rig.hub], Some(unchanged)));
    assert!(
        with_same_grants.contains("satellite_project_grant_reactivation"),
        "{with_same_grants}"
    );

    assert!(
        rig.store
            .satellite_inbound_policy()
            .unwrap()
            .allowed_hub_installations
            .is_empty()
    );
    assert_eq!(
        rig.decision(),
        refused(SatelliteProjectLaunchRefusalV1::HubNotAllowed)
    );

    let mut edited = rig.grant(true);
    edited.budget_cents = 400;
    rig.try_local_put(vec![rig.hub], Some(vec![edited]))
        .expect("an explicit edit of the grant is accepted");
    assert!(allowed_seat(&rig.decision()).is_some());
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_non_local_re_add_succeeds_and_leaves_every_dormant_grant_off_8568() {
    let rig = rig();
    let seat = rig.appoint_seat();
    let other_project = Uuid::new_v4();
    let mut second = rig.grant(true);
    second.name = "second".into();
    second.hub_project_id = SatelliteUuidV1(other_project);
    second.local_project_id = SatelliteUuidV1(Uuid::new_v4());
    rig.put(vec![rig.hub], Some(vec![rig.grant(true), second]));
    rig.put(Vec::new(), None);
    let before = rig.generation();

    rig.try_put(vec![rig.hub], None, None)
        .expect("the re-pair put succeeds while a dormant grant exists");

    for hub_project in [rig.hub_project, other_project] {
        assert_eq!(
            rig.decide(rig.hub, hub_project),
            refused(SatelliteProjectLaunchRefusalV1::Disabled)
        );
    }
    assert_ne!(rig.generation(), before);
    rig.put(Vec::new(), None);
    rig.put(vec![rig.hub], None);
    assert_eq!(
        rig.decision(),
        refused(SatelliteProjectLaunchRefusalV1::Disabled)
    );

    let mut edited = rig.stored_grants();
    edited[0].enabled = true;
    rig.try_local_put(vec![rig.hub], Some(edited))
        .expect("a local edit reactivates the grant");
    assert_eq!(allowed_seat(&rig.decision()), Some(seat));
    assert_eq!(
        rig.decide(rig.hub, other_project),
        refused(SatelliteProjectLaunchRefusalV1::Disabled)
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn an_unreadable_prior_grants_row_fails_the_put_and_keeps_the_counter_k3() {
    let rig = rig();
    rig.put(vec![rig.hub], Some(vec![rig.grant(true)]));
    rig.put(vec![rig.hub], Some(vec![rig.grant(false)]));
    let good = rig.raw_grants_row().expect("a stored row");
    assert!(good.contains("\"revision_counter\":2"), "{good}");
    let corrupt = good.replace("\"budget_cents\":500", "\"budget_cents\":99999");
    assert_ne!(corrupt, good);
    crate::store::daemon_settings::upsert_daemon_setting_on(
        &rig.store.conn,
        super::SATELLITE_PROJECT_GRANTS_KEY,
        &corrupt,
        "2026-01-01T00:00:00.000000000Z",
    )
    .unwrap();

    let replaced = rig.try_put(vec![rig.hub], Some(vec![rig.grant(true)]), None);
    assert!(replaced.is_err(), "a corrupt prior row must fail the put");
    let revoked = rig.try_put(vec![rig.hub], Some(Vec::new()), None);
    assert!(revoked.is_err(), "a revoke-all must not reset the counter");
    assert_eq!(rig.raw_grants_row().as_deref(), Some(corrupt.as_str()));
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_stale_form_cannot_restore_a_concurrent_revocation_k4() {
    let rig = rig();
    rig.put(vec![rig.hub], Some(vec![rig.grant(true)]));
    let opened = rig.store.satellite_inbound_policy().unwrap();
    let seen = opened.project_grants_generation;
    assert!(seen.is_some(), "a reader is told the grants generation");

    rig.put(vec![rig.hub], Some(Vec::new()));
    assert!(rig.stored_grants().is_empty());
    assert_ne!(rig.generation(), seen);

    let stale = rig.try_put(vec![rig.hub], opened.project_grants.clone(), seen);
    let text = refusal_text(stale);
    assert!(text.contains("satellite_project_grants_stale"), "{text}");
    assert!(rig.stored_grants().is_empty());

    let current = rig.generation();
    rig.try_put(vec![rig.hub], opened.project_grants, current)
        .expect("a form that read the current generation saves");
    assert_eq!(rig.stored_grants().len(), 1);
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_put_without_a_generation_keeps_the_previous_behaviour_and_never_wipes_grants_k4() {
    let rig = rig();
    rig.put(vec![rig.hub], Some(vec![rig.grant(true)]));
    let before = rig.stored_grants();
    rig.try_put(vec![rig.hub], None, None)
        .expect("an old client put without grants or generation");
    assert_eq!(rig.stored_grants(), before);
    rig.try_put(vec![rig.hub], Some(before.clone()), None)
        .expect("an old client put with grants and no generation");
    assert_eq!(rig.stored_grants(), before);
}

impl Rig {
    fn corrupt_grants_row(&self) -> String {
        let good = self.raw_grants_row().expect("a stored row");
        let corrupt = good.replace("\"budget_cents\":500", "\"budget_cents\":99999");
        assert_ne!(corrupt, good);
        crate::store::daemon_settings::upsert_daemon_setting_on(
            &self.store.conn,
            super::SATELLITE_PROJECT_GRANTS_KEY,
            &corrupt,
            "2026-01-01T00:00:00.000000000Z",
        )
        .unwrap();
        corrupt
    }
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_legacy_put_fails_on_an_unreadable_grants_row_and_leaves_it_byte_identical_m2() {
    let rig = rig();
    rig.put(vec![rig.hub], Some(vec![rig.grant(true)]));
    let corrupt = rig.corrupt_grants_row();
    let other_hub = Uuid::new_v4();

    let legacy = rig.try_put(vec![rig.hub, other_hub], None, None);
    assert!(
        legacy.is_err(),
        "a legacy put must fail on an unreadable row"
    );
    assert_eq!(rig.raw_grants_row().as_deref(), Some(corrupt.as_str()));
    assert_eq!(
        rig.store
            .satellite_inbound_policy()
            .unwrap()
            .allowed_hub_installations,
        vec![SatelliteUuidV1(rig.hub)],
        "the failed put leaves the hub list as it was"
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_legacy_put_never_changes_the_stored_grants_m2() {
    let rig = rig();
    rig.put(vec![rig.hub], Some(vec![rig.grant(true)]));
    let before = rig.stored_grants();
    rig.try_put(vec![rig.hub, Uuid::new_v4()], None, None)
        .expect("a legacy put that adds a hub");
    assert_eq!(rig.stored_grants(), before);
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn any_change_to_the_hub_list_advances_the_generation_m4() {
    let rig = rig();
    let other = Uuid::new_v4();
    rig.put(vec![rig.hub], Some(vec![rig.grant(true)]));
    let base = rig.generation().expect("a generation");

    rig.try_put(vec![rig.hub], None, None).unwrap();
    assert_eq!(
        rig.generation(),
        Some(base),
        "an unchanged put does not advance"
    );
    rig.try_put(vec![rig.hub], Some(rig.stored_grants()), None)
        .unwrap();
    assert_eq!(
        rig.generation(),
        Some(base),
        "an unchanged put does not advance"
    );

    rig.try_put(vec![rig.hub, other], None, None).unwrap();
    let added = rig.generation().expect("a generation");
    assert!(added > base, "adding a hub advances the generation");

    rig.try_put(vec![other, rig.hub], None, None).unwrap();
    assert_eq!(
        rig.generation(),
        Some(added),
        "the hub list is a set: reordering is not a change"
    );

    rig.try_put(vec![other], None, None).unwrap();
    let removed = rig.generation().expect("a generation");
    assert!(removed > added, "removing a hub advances the generation");
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_form_opened_before_a_hub_list_change_is_stale_m4() {
    let rig = rig();
    rig.put(vec![rig.hub], Some(vec![rig.grant(true)]));
    let opened = rig.store.satellite_inbound_policy().unwrap();
    let seen = opened.project_grants_generation;

    rig.try_put(vec![rig.hub], None, None).unwrap();
    rig.try_put(vec![rig.hub, Uuid::new_v4()], None, None)
        .unwrap();
    let removal = rig.try_put(vec![rig.hub], opened.project_grants.clone(), seen);
    assert!(refusal_text(removal).contains("satellite_project_grants_stale"));

    let after_removal = rig.store.satellite_inbound_policy().unwrap();
    rig.try_put(Vec::new(), None, None).unwrap();
    let stale_again = rig.try_put(
        vec![rig.hub],
        after_removal.project_grants,
        after_removal.project_grants_generation,
    );
    assert!(refusal_text(stale_again).contains("satellite_project_grants_stale"));
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_hub_change_before_any_grants_row_advances_the_generation_d4() {
    let rig = rig();
    rig.try_put(vec![rig.hub], None, None).unwrap();
    assert_eq!(rig.generation(), Some(1));
    let row = rig
        .raw_grants_row()
        .expect("the first hub change stores a row");
    assert!(row.contains("\"revision_counter\":0"), "{row}");
    assert!(row.contains("\"grants\":[]"), "{row}");
    assert_eq!(
        rig.store.satellite_inbound_policy().unwrap().project_grants,
        None
    );

    rig.try_put(Vec::new(), None, None).unwrap();
    assert_eq!(rig.generation(), Some(2));
    rig.try_put(Vec::new(), None, None).unwrap();
    assert_eq!(rig.generation(), Some(2), "no change, no advance");
    assert_eq!(
        rig.store.satellite_inbound_policy().unwrap().project_grants,
        None
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn a_form_opened_before_a_first_hub_removal_cannot_save_its_first_grant_d4() {
    let rig = rig();
    let other = Uuid::new_v4();
    rig.try_put(vec![rig.hub, other], None, None).unwrap();
    let opened = rig.store.satellite_inbound_policy().unwrap();
    let seen = opened.project_grants_generation.unwrap_or(0);

    rig.try_put(vec![rig.hub], None, None).unwrap();
    let hubs_after_removal = rig.store.satellite_inbound_policy().unwrap();

    let first_grant = rig.try_put(
        vec![rig.hub, other],
        Some(vec![rig.grant(true)]),
        Some(seen),
    );
    assert!(refusal_text(first_grant).contains("satellite_project_grants_stale"));
    let after = rig.store.satellite_inbound_policy().unwrap();
    assert_eq!(
        after.allowed_hub_installations,
        hubs_after_removal.allowed_hub_installations
    );
    assert_eq!(after.project_grants, None);

    let blank_form = rig.try_put(vec![rig.hub, other], Some(vec![rig.grant(true)]), Some(0));
    assert!(refusal_text(blank_form).contains("satellite_project_grants_stale"));

    let current = after.project_grants_generation;
    rig.try_put(vec![rig.hub], Some(vec![rig.grant(true)]), current)
        .expect("a form that read the current generation still saves");
    assert_eq!(rig.stored_grants().len(), 1);
    assert_eq!(rig.stored_grants()[0].revision, 1);
}
