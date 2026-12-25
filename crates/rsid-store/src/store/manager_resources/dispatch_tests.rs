use super::*;
use crate::model_control::AdmissionPermit;
use crate::store::manager_actions::ManagerActionClaimV2;
use crate::store::manager_resources::tests::{admitted, create_action, fixture, update_policy};
use rsi_common::harness_manager::HarnessManagerConfigV1;
use rsi_common::harness_manager_v2::{ManagerActionStateV2, ManagerCapabilityV2, ManagerPolicyV2};
use rsi_common::types::SessionProvider;
use rusqlite::params;

/// Replay the Harness checkpoint after the manager's create action settles.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn settled_manager_create_keeps_dispatch_authority_6084() {
    with_settled_create(|store, _, claim, permit, stamp| {
        store.revalidate_model_request_dispatch(permit).unwrap();
        store.revalidate_dispatch_authority(stamp).unwrap();
        // A successful create is no authority to start the provider again.
        assert!(store.manager_launch_fence(claim, false).is_err());
    });
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn settled_manager_create_still_obeys_real_revocations_6084() {
    for revocation in [
        "policy",
        "seat",
        "cancelled",
        "reclaimed",
        "version",
        "outcome",
    ] {
        with_settled_create(|store, config, claim, permit, _| {
            match revocation {
                "policy" => update_policy(store, config, |policy| policy.allowed_launches.clear()),
                "seat" => {
                    let mut manager = crate::test_support::make_test_session();
                    manager.project_id = Some(config.project_id);
                    store.insert_session(&manager).unwrap();
                    store
                        .configure_harness_manager(
                            &rsi_common::harness_manager::ConfigureHarnessManagerRequestV1 {
                                project_id: config.project_id,
                                session_id: manager.id,
                                epic_ids: Some(config.epic_ids.clone()),
                                group_ids: config.group_ids.clone(),
                                expected_row_version: config.row_version,
                            },
                        )
                        .unwrap();
                }
                "reclaimed" => {
                    store
                        .conn
                        .execute(
                            "UPDATE harness_manager_v2_operations SET claim_boot_id=?2 WHERE id=?1",
                            params![claim.id().to_string(), Uuid::new_v4().to_string()],
                        )
                        .unwrap();
                }
                _ => {
                    let mut receipt = store
                        .manager_action_operation(claim.id())
                        .unwrap()
                        .unwrap()
                        .receipt;
                    match revocation {
                        "cancelled" => receipt.state = ManagerActionStateV2::Revoked,
                        "version" => receipt.row_version += 1,
                        "outcome" => receipt.outcome = Some("other_outcome".into()),
                        _ => unreachable!(),
                    }
                    let state = serde_json::to_value(receipt.state).unwrap();
                    store.conn.execute("UPDATE harness_manager_v2_operations SET state=?2,row_version=?3,outcome_json=?4 WHERE id=?1",
                        params![claim.id().to_string(), state.as_str().unwrap(), receipt.row_version, serde_json::to_string(&receipt).unwrap()]).unwrap();
                }
            }
            let error = store.revalidate_model_request_dispatch(permit).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("launch_dispatch_authority_revoked"),
                "{revocation}: {error}"
            );
        });
    }
}

fn with_settled_create(
    check: impl FnOnce(
        &Store,
        &HarnessManagerConfigV1,
        &ManagerActionClaimV2,
        &AdmissionPermit,
        &DispatchStamp,
    ),
) {
    let store = Store::open_in_memory().unwrap();
    let launch = ManagerLaunchChoiceV2 {
        provider: SessionProvider::OpenRouter,
        model: "deepseek/deepseek-v4.1-flash".into(),
        effort: None,
    };
    let (config, lead) = fixture(
        &store,
        ManagerPolicyV2 {
            capabilities: vec![ManagerCapabilityV2::SessionCreate],
            max_created_sessions: 10,
            allowed_launches: vec![launch.clone()],
            ..Default::default()
        },
    );
    let repo = tempfile::tempdir().unwrap();
    for args in [
        vec!["init", "--quiet"],
        vec![
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.test",
            "-c",
            "core.hooksPath=/dev/null",
            "commit",
            "--quiet",
            "--allow-empty",
            "-m",
            "fixture",
        ],
    ] {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(repo.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    store
        .conn
        .execute(
            "UPDATE projects SET path=?1 WHERE id=?2",
            params![repo.path().to_str().unwrap(), config.project_id.to_string()],
        )
        .unwrap();
    create_action(&store, &config, launch.clone()).unwrap();
    let claim = store.claim_manager_action(Uuid::new_v4()).unwrap().unwrap();
    let permit =
        crate::model_control::AdmissionPermit::for_invocation_test(admitted(&store, &lead));
    let stamp = store
        .check_dispatch_authority(
            permit.invocation_id(),
            &launch,
            Some(DispatchFence::ManagerAction(Box::new(claim.clone()))),
        )
        .unwrap();
    permit.record_dispatch(stamp.clone(), None);
    store.revalidate_model_request_dispatch(&permit).unwrap();
    store
        .finish_manager_action(
            &claim,
            ManagerActionStateV2::Succeeded,
            "session_established",
        )
        .unwrap();
    // The same root permit is used by the Harness engine's first request;
    // later requests revalidate the same stamp. Neither performs a new create.
    check(&store, &config, &claim, &permit, &stamp);
}

/// Appoint a fresh session over `config`'s seat with `epics` as its scope
/// (an appointment, not a rotation: the new seat is outside the old seat's
/// lineage) and return the new scope.
fn appoint_over(
    store: &Store,
    config: &HarnessManagerConfigV1,
    epics: Vec<Uuid>,
) -> HarnessManagerConfigV1 {
    let mut seat = crate::test_support::make_test_session();
    seat.project_id = Some(config.project_id);
    store.insert_session(&seat).unwrap();
    let appointed = store
        .configure_harness_manager(
            &rsi_common::harness_manager::ConfigureHarnessManagerRequestV1 {
                project_id: config.project_id,
                session_id: seat.id,
                epic_ids: Some(epics),
                group_ids: config.group_ids.clone(),
                expected_row_version: config.row_version,
            },
        )
        .unwrap();
    assert_eq!(appointed.current_session_id, Some(seat.id));
    appointed
}

/// #6228 (Mac #1148): the operator appoints a new seat over the manager that
/// launched a running in-process worker, and grants it the same policy. The
/// worker's next model-request checkpoint re-proves the launch against the
/// scope's current seat and passes; before the fix it was stopped with
/// `manager_v2_actor_seat_replaced`.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn a_running_worker_survives_a_seat_appointed_over_its_launcher_6228() {
    with_settled_create(|store, config, claim, permit, stamp| {
        let appointed = appoint_over(store, config, config.epic_ids.clone());
        update_policy(store, &appointed, |_| {});
        store.revalidate_model_request_dispatch(permit).unwrap();
        store.revalidate_dispatch_authority(stamp).unwrap();
        // The handover is only for a running session: the create's own
        // pre-effect fence never inherits a replaced seat (#1716).
        assert!(store.manager_launch_fence(claim, false).is_err());
    });
}

/// #6228: after an appointment over the launcher, the current seat's own
/// authority is what a running worker needs: every real tightening of it
/// still stops the worker at its next checkpoint.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn a_seat_appointed_over_the_launcher_still_stops_a_worker_it_does_not_cover_6228() {
    for (tightening, refusal) in [
        ("no_grant", "manager_v2_policy_changed"),
        ("revoked_grant", "manager_v2_policy_changed"),
        ("narrowed_launches", "manager_v2_launch_not_granted"),
        ("paused", "manager_v2_policy_paused"),
        ("paused_epic", "manager_v2_policy_paused"),
        ("capability", "manager_v2_capability_denied"),
        ("scope", "manager_v2_container_out_of_scope"),
    ] {
        with_settled_create(|store, config, _, permit, _| {
            let epic = config.epic_ids[0];
            let epics = if tightening == "scope" {
                let mut other = store.get_session(epic).unwrap().unwrap();
                other.id = Uuid::new_v4();
                other.lead_session_id = None;
                store.insert_session(&other).unwrap();
                vec![other.id]
            } else {
                config.epic_ids.clone()
            };
            let appointed = appoint_over(store, config, epics);
            match tightening {
                // An appointment alone never inherits the saved grant (#1145).
                "no_grant" => {}
                "revoked_grant" => {
                    update_policy(store, &appointed, |_| {});
                    store
                        .configure_harness_manager(
                            &rsi_common::harness_manager::ConfigureHarnessManagerRequestV1 {
                                project_id: config.project_id,
                                session_id: appointed.current_session_id.unwrap(),
                                epic_ids: Some(Vec::new()),
                                group_ids: Vec::new(),
                                expected_row_version: appointed.row_version,
                            },
                        )
                        .unwrap();
                }
                "narrowed_launches" => update_policy(store, &appointed, |policy| {
                    policy.allowed_launches = vec![ManagerLaunchChoiceV2 {
                        provider: SessionProvider::OpenRouter,
                        model: "deepseek/deepseek-v4.1-pro".into(),
                        effort: None,
                    }];
                }),
                "paused" => update_policy(store, &appointed, |policy| policy.paused = true),
                "paused_epic" => update_policy(store, &appointed, |policy| {
                    policy.paused_epic_ids = vec![epic];
                }),
                "capability" => update_policy(store, &appointed, |policy| {
                    policy.capabilities = vec![ManagerCapabilityV2::LeadControl];
                }),
                "scope" => update_policy(store, &appointed, |_| {}),
                _ => unreachable!(),
            }
            let error = store.revalidate_model_request_dispatch(permit).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains(&format!("launch_dispatch_authority_revoked: {refusal}")),
                "{tightening}: {error}"
            );
        });
    }
}
