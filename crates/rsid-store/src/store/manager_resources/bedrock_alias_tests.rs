use super::*;

const MODEL: &str = "us.anthropic.claude-opus-5-5";

fn choice(provider: SessionProvider) -> ManagerLaunchChoiceV2 {
    ManagerLaunchChoiceV2 {
        provider,
        model: MODEL.into(),
        effort: Some("xhigh".into()),
    }
}

fn world() -> (Store, HarnessManagerConfigV1, Session, tempfile::TempDir) {
    world_in(Store::open_in_memory().unwrap())
}

fn world_in(store: Store) -> (Store, HarnessManagerConfigV1, Session, tempfile::TempDir) {
    let (config, lead) = fixture(
        &store,
        ManagerPolicyV2 {
            capabilities: vec![ManagerCapabilityV2::SessionCreate],
            allowed_launches: vec![choice(SessionProvider::Bedrock)],
            max_created_sessions: 10,
            max_active_sessions: 10,
            provider_limits: vec![ManagerProviderLimitV2 {
                provider: SessionProvider::Bedrock,
                max_active: 1,
            }],
            ..Default::default()
        },
    );
    let repo = tempfile::tempdir().unwrap();
    for args in [
        vec!["init", "--quiet"],
        vec![
            "-c",
            "user.name=Resource Test",
            "-c",
            "user.email=resource@example.test",
            "-c",
            "core.hooksPath=/dev/null",
            "commit",
            "--quiet",
            "--allow-empty",
            "-m",
            "fixture",
        ],
    ] {
        let result = std::process::Command::new("git")
            .args(args)
            .current_dir(repo.path())
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
    store
        .conn
        .execute(
            "UPDATE projects SET path=?1 WHERE id=?2",
            params![repo.path().to_str().unwrap(), config.project_id.to_string()],
        )
        .unwrap();
    (store, config, lead, repo)
}

fn set_tuple(store: &Store, session: Uuid, provider: SessionProvider, status: SessionStatus) {
    store
        .conn
        .execute(
            "UPDATE sessions SET provider=?2,model=?3,effort='xhigh',status=?4 WHERE id=?1",
            params![
                session.to_string(),
                format!("{provider:?}"),
                MODEL,
                format!("{status:?}")
            ],
        )
        .unwrap();
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn ordinary_create_aliases_obey_bedrock_capacity_and_count_active_aliases() {
    for active_provider in [
        SessionProvider::Bedrock,
        SessionProvider::Claude,
        SessionProvider::Harness,
    ] {
        let (store, config, lead, _repo) = world();
        set_tuple(&store, lead.id, active_provider, SessionStatus::Running);
        assert_eq!(
            store.manager_v2_resource_snapshot(&config).unwrap()["active_by_provider"]["Bedrock"],
            1
        );
        for requested in [
            SessionProvider::Claude,
            SessionProvider::Harness,
            SessionProvider::Bedrock,
        ] {
            let error = create_action(&store, &config, choice(requested))
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("manager_v2_provider_capacity"),
                "{active_provider:?} -> {requested:?}: {error}"
            );
        }
        // This is a worker, so only its own continuation replaces its slot.
        let mut session = store.get_session(lead.id).unwrap().unwrap();
        attribute(&store, &config, &session);
        let mut request = admission_request(&session);
        request.model = session.model.take();
        request.effort = Some("xhigh".into());
        request.purpose = ModelInvocationPurpose::SessionContinueResume;
        let id = Uuid::new_v4();
        assert_eq!(
            store
                .admit_model_invocation(
                    id,
                    *crate::model_control::registry::entry(request.purpose),
                    ModelTier::Standard,
                    &request
                )
                .unwrap(),
            StoreAdmissionOutcome::Admitted(id)
        );
    }
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn aliases_under_cap_queue_and_bedrock_usage_holds_bind_both_runtimes() {
    for runtime in [SessionProvider::Claude, SessionProvider::Harness] {
        let (store, config, _lead, _repo) = world();
        assert_eq!(
            create_action(&store, &config, choice(runtime))
                .unwrap()
                .state,
            ManagerActionStateV2::Queued
        );
        store
            .upsert_provider_rate_limit_snapshot(
                &ProviderRateLimitSnapshot {
                    provider: SessionProvider::Bedrock,
                    status: None,
                    rate_limit_type: None,
                    overage_status: None,
                    is_using_overage: false,
                    observed_at: Utc::now(),
                    windows: vec![ProviderRateLimitWindow {
                        window_key: "five_hour".into(),
                        utilization: 1.0,
                        resets_at_epoch: Some(Utc::now().timestamp() + 3600),
                    }],
                    stale_reason: None,
                },
                None,
            )
            .unwrap();
        let error = create_action(&store, &config, choice(runtime))
            .unwrap_err()
            .to_string();
        assert!(error.contains("manager_v2_provider_usage_limit"), "{error}");
    }
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn alias_rotation_reserves_bedrock_capacity_before_session_row() {
    for (runtime, endpoint) in [
        (SessionProvider::Claude, None),
        (SessionProvider::Harness, None),
        (
            SessionProvider::Harness,
            Some("https://endpoint.example.test"),
        ),
    ] {
        let (store, config, lead, _repo) = world();
        update_policy(&store, &config, |policy| {
            policy.provider_limits.push(ManagerProviderLimitV2 {
                provider: SessionProvider::Harness,
                max_active: 1,
            })
        });
        set_tuple(&store, lead.id, runtime, SessionStatus::Completed);
        store
            .freeze_session_resource_provider(lead.id, runtime, Some(MODEL), endpoint)
            .unwrap();
        let source = store.get_session(lead.id).unwrap().unwrap();
        attribute(&store, &config, &source);
        let mut parent_request = admission_request(&source);
        parent_request.model = source.model.clone();
        parent_request.effort = source.effort.clone();
        let registry = *crate::model_control::registry::entry(parent_request.purpose);
        let parent = Uuid::new_v4();
        assert_eq!(
            store
                .admit_model_invocation(parent, registry, ModelTier::Standard, &parent_request)
                .unwrap(),
            StoreAdmissionOutcome::Admitted(parent)
        );
        complete(&store, parent, 0.0);
        let mut candidate = source.clone();
        candidate.id = Uuid::new_v4();
        store
            .freeze_session_resource_provider(
                candidate.id,
                runtime,
                candidate.model.as_deref(),
                endpoint,
            )
            .unwrap();
        let mut request = admission_request(&candidate);
        request.model = candidate.model.clone();
        request.effort = candidate.effort.clone();
        request.purpose = ModelInvocationPurpose::SessionRotateChild;
        request.parent_invocation_id = Some(parent);
        let id = Uuid::new_v4();
        assert_eq!(
            store
                .admit_model_invocation(
                    id,
                    *crate::model_control::registry::entry(request.purpose),
                    ModelTier::Standard,
                    &request
                )
                .unwrap(),
            StoreAdmissionOutcome::Admitted(id)
        );
        assert!(store.get_session(candidate.id).unwrap().is_none());
        let billing = if endpoint.is_some() {
            SessionProvider::Harness
        } else {
            SessionProvider::Bedrock
        };
        assert_eq!(
            store.manager_v2_resource_snapshot(&config).unwrap()["active_by_provider"]
                [format!("{billing:?}")],
            1
        );
        let error = store
            .manager_v2_resource_gate(&config, None, billing, None)
            .unwrap_err()
            .to_string();
        assert!(error.contains("manager_v2_provider_capacity"), "{error}");
        if endpoint.is_some() {
            create_action(&store, &config, choice(SessionProvider::Bedrock)).unwrap();
        }
    }
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn own_alias_seat_resume_and_cap_succession_keep_concurrency_exemption() {
    for runtime in [SessionProvider::Claude, SessionProvider::Harness] {
        let (store, config, lead, _repo) = world();
        set_tuple(
            &store,
            lead.id,
            SessionProvider::Bedrock,
            SessionStatus::Running,
        );
        set_tuple(
            &store,
            config.manager_session_id,
            runtime,
            SessionStatus::Running,
        );
        let seat = store
            .get_session(config.manager_session_id)
            .unwrap()
            .unwrap();
        let mut request = admission_request(&seat);
        request.model = seat.model.clone();
        request.effort = seat.effort.clone();
        request.purpose = ModelInvocationPurpose::SessionContinueResume;
        let parent = Uuid::new_v4();
        assert_eq!(
            store
                .admit_model_invocation(
                    parent,
                    *crate::model_control::registry::entry(request.purpose),
                    ModelTier::Standard,
                    &request
                )
                .unwrap(),
            StoreAdmissionOutcome::Admitted(parent)
        );
        complete(&store, parent, 0.0);
        request.owner.session_id = Some(Uuid::new_v4());
        request.dedup_key = Some(Uuid::new_v4().to_string());
        request.purpose = ModelInvocationPurpose::SessionRotateChild;
        request.parent_invocation_id = Some(parent);
        let child = Uuid::new_v4();
        assert_eq!(
            store
                .admit_model_invocation(
                    child,
                    *crate::model_control::registry::entry(request.purpose),
                    ModelTier::Standard,
                    &request
                )
                .unwrap(),
            StoreAdmissionOutcome::Admitted(child)
        );
        assert_eq!(
            store.manager_v2_resource_snapshot(&config).unwrap()["active_by_provider"]["Bedrock"],
            1
        );
    }
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn admitted_route_survives_model_reports_and_legacy_endpoints_5916_5917() {
    // Frozen route, saved legacy endpoint, unknown legacy inline endpoint,
    // and the reverse model-report controls all exercise the real cap gate.
    for runtime in [SessionProvider::Claude, SessionProvider::Harness] {
        for original_bedrock in [false, true] {
            for route in ["frozen", "legacy", "custom", "saved_custom"] {
                if runtime != SessionProvider::Harness && route.contains("custom") {
                    continue;
                }
                let (store, config, lead, _repo) = world();
                let original = if original_bedrock {
                    MODEL
                } else {
                    "claude-opus-5-5"
                };
                update_policy(&store, &config, |policy| {
                    policy.allowed_launches.push(ManagerLaunchChoiceV2 {
                        provider: runtime,
                        model: original.into(),
                        effort: Some("xhigh".into()),
                    });
                    if original_bedrock {
                        policy.allowed_launches.push(ManagerLaunchChoiceV2 {
                            provider: runtime,
                            model: "claude-opus-5-5".into(),
                            effort: Some("xhigh".into()),
                        });
                    }
                    policy.provider_limits.push(ManagerProviderLimitV2 {
                        provider: runtime,
                        max_active: 1,
                    });
                });
                set_tuple(&store, lead.id, runtime, SessionStatus::Completed);
                store
                    .conn
                    .execute(
                        "UPDATE sessions SET model=?2 WHERE id=?1",
                        params![lead.id.to_string(), original],
                    )
                    .unwrap();
                let custom = route.contains("custom");
                let endpoint = custom.then_some("https://endpoint.example.test/v1");
                if route == "frozen" || route == "custom" {
                    store
                        .freeze_session_resource_provider(
                            lead.id,
                            runtime,
                            Some(original),
                            endpoint,
                        )
                        .unwrap();
                }
                if route == "saved_custom" {
                    store
                        .set_session_custom_provider_binding(
                            lead.id,
                            &crate::store::operator_settings::SessionCustomProviderBinding {
                                requires_endpoint_credential: false,
                                custom_provider_id: Some(Uuid::new_v4()),
                                base_url: endpoint.unwrap().into(),
                                provider: runtime,
                                uses_saved_credential: true,
                                requires_credential: false,
                                uses_saved_endpoint: true,
                            },
                        )
                        .unwrap();
                }
                let session = store.get_session(lead.id).unwrap().unwrap();
                attribute(&store, &config, &session);
                let mut request = admission_request(&session);
                request.model = Some(original.into());
                request.effort = Some("xhigh".into());
                let invocation = Uuid::new_v4();
                assert_eq!(
                    store
                        .admit_model_invocation(
                            invocation,
                            *crate::model_control::registry::entry(request.purpose),
                            ModelTier::Standard,
                            &request
                        )
                        .unwrap(),
                    StoreAdmissionOutcome::Admitted(invocation)
                );
                // This is the mutation performed by the system/init handshake.
                let reported = if original_bedrock {
                    "claude-opus-5-5"
                } else {
                    MODEL
                };
                store
                    .conn
                    .execute(
                        "UPDATE sessions SET model=?2,status='Running' WHERE id=?1",
                        params![lead.id.to_string(), reported],
                    )
                    .unwrap();
                let billing = if original_bedrock && !custom {
                    SessionProvider::Bedrock
                } else {
                    runtime
                };
                let snapshot = store.manager_v2_resource_snapshot(&config).unwrap();
                assert_eq!(snapshot["active_by_provider"][format!("{billing:?}")], 1);
                let error = store
                    .manager_v2_resource_gate(&config, None, billing, None)
                    .unwrap_err()
                    .to_string();
                assert!(
                    error.contains("manager_v2_provider_capacity"),
                    "{runtime:?} {original} {route}: {error}"
                );
                if billing == SessionProvider::Harness {
                    let error = create_action(
                        &store,
                        &config,
                        ManagerLaunchChoiceV2 {
                            provider: SessionProvider::Harness,
                            model: "claude-opus-5-5".into(),
                            effort: Some("xhigh".into()),
                        },
                    )
                    .unwrap_err()
                    .to_string();
                    assert!(error.contains("manager_v2_provider_capacity"), "{error}");
                }
                // One total session and one continuation credit, even when an
                // unknown pre-upgrade Harness route conservatively holds both.
                assert_eq!(snapshot["active_sessions"], 1);
                store
                    .manager_v2_resource_gate(&config, None, billing, Some(lead.id))
                    .unwrap();
                let opposite = if billing == SessionProvider::Bedrock {
                    runtime
                } else {
                    SessionProvider::Bedrock
                };
                if runtime == SessionProvider::Harness && original_bedrock && route == "legacy" {
                    assert!(
                        store
                            .manager_v2_resource_gate(&config, None, opposite, None)
                            .is_err()
                    );
                } else {
                    store
                        .manager_v2_resource_gate(&config, None, opposite, None)
                        .unwrap();
                }
                // Reconstruct accounting with no runtime object (as at restart).
                complete(&store, invocation, 0.0);
                request.purpose = ModelInvocationPurpose::SessionContinueResume;
                request.model = Some(reported.into());
                request.dedup_key = Some(Uuid::new_v4().to_string());
                let continuation = Uuid::new_v4();
                assert_eq!(
                    store
                        .admit_model_invocation(
                            continuation,
                            *crate::model_control::registry::entry(request.purpose),
                            ModelTier::Standard,
                            &request
                        )
                        .unwrap(),
                    StoreAdmissionOutcome::Admitted(continuation)
                );
                let cohort = store.manager_v2_cohort(&config).unwrap();
                let counted = store
                    .manager_v2_active_members(&cohort, &BTreeMap::new())
                    .unwrap();
                assert!(counted[&lead.id].contains(billing));
            }
        }
    }
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn legacy_inline_harness_route_holds_the_deployed_cap_without_invocation_5916() {
    for runtime in [SessionProvider::Claude, SessionProvider::Harness] {
        let (store, config, lead, _repo) = world();
        update_policy(&store, &config, |policy| {
            policy.provider_limits.push(ManagerProviderLimitV2 {
                provider: runtime,
                max_active: 1,
            });
        });
        set_tuple(&store, lead.id, runtime, SessionStatus::Running);
        for provider in [runtime, SessionProvider::Bedrock] {
            let error = store
                .manager_v2_resource_gate(&config, None, provider, None)
                .unwrap_err()
                .to_string();
            assert!(error.contains("manager_v2_provider_capacity"), "{error}");
        }
    }
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn legacy_native_model_report_retains_all_holds_until_release_after_reopen_5929() {
    for runtime in [SessionProvider::Claude, SessionProvider::Harness] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("legacy.db");
        let (store, config, lead, _repo) = world_in(Store::open(&path).unwrap());
        update_policy(&store, &config, |policy| {
            policy.provider_limits.push(ManagerProviderLimitV2 {
                provider: runtime,
                max_active: 1,
            });
            policy.allowed_launches.push(ManagerLaunchChoiceV2 {
                provider: runtime,
                model: "claude-opus-5-5".into(),
                effort: Some("xhigh".into()),
            });
        });
        set_tuple(&store, lead.id, runtime, SessionStatus::Running);
        store
            .conn
            .execute(
                "UPDATE sessions SET model='claude-opus-5-5' WHERE id=?1",
                [lead.id.to_string()],
            )
            .unwrap();
        drop(store);
        let store = Store::open(&path).unwrap();
        // Reopen's V73 repair fabricates a stale tuple from sessions.model;
        // this is not evidence of the original admission or endpoint.
        let synthetic: i64 = store.conn.query_row("SELECT count(*) FROM model_invocations WHERE session_id=?1 AND trigger_source='legacy_backfill'", [lead.id.to_string()], |row| row.get(0)).unwrap();
        assert_eq!(synthetic, 1);
        let snapshot = store.manager_v2_resource_snapshot(&config).unwrap();
        assert_eq!(snapshot["active_sessions"], 1);
        for provider in [runtime, SessionProvider::Bedrock] {
            assert_eq!(
                snapshot["active_by_provider"][format!("{provider:?}")],
                1,
                "runtime={runtime:?}, provider={provider:?}, snapshot={snapshot}"
            );
            assert!(
                store
                    .manager_v2_resource_gate(&config, None, provider, None)
                    .unwrap_err()
                    .to_string()
                    .contains("manager_v2_provider_capacity")
            );
            store
                .manager_v2_resource_gate(&config, None, provider, Some(lead.id))
                .unwrap();
        }
        let route = store
            .session_resource_launch_route(lead.id, runtime)
            .unwrap()
            .unwrap();
        assert!(route.legacy_ambiguous);
        route
            .validate(runtime, Some("claude-opus-5-5"), None)
            .unwrap();
        let mut request = admission_request(&store.get_session(lead.id).unwrap().unwrap());
        request.purpose = rsi_common::model_control::ModelInvocationPurpose::SessionContinueResume;
        request.model = Some("claude-opus-5-5".into());
        request.effort = Some("xhigh".into());
        let continued = store
            .admit_model_invocation(
                Uuid::new_v4(),
                *crate::model_control::registry::entry(request.purpose),
                rsi_common::model_control::ModelTier::Standard,
                &request,
            )
            .unwrap();
        let StoreAdmissionOutcome::Admitted(continued) = continued else {
            panic!("legacy continuation refused: {continued:?}");
        };
        drop(store);
        let store = Store::open(&path).unwrap();
        let snapshot = store.manager_v2_resource_snapshot(&config).unwrap();
        assert_eq!(snapshot["active_sessions"], 1);
        for provider in [runtime, SessionProvider::Bedrock] {
            assert_eq!(snapshot["active_by_provider"][format!("{provider:?}")], 1);
            store
                .manager_v2_resource_gate(&config, None, provider, Some(lead.id))
                .unwrap();
        }
        let now = Utc::now();
        let mut window = ProviderRateLimitSnapshot {
            provider: SessionProvider::Bedrock,
            status: None,
            rate_limit_type: None,
            overage_status: None,
            is_using_overage: false,
            observed_at: now,
            windows: vec![ProviderRateLimitWindow {
                window_key: "five_hour".into(),
                utilization: 1.0,
                resets_at_epoch: Some(now.timestamp() + 3600),
            }],
            stale_reason: None,
        };
        store
            .upsert_provider_rate_limit_snapshot(&window, None)
            .unwrap();
        let row = store.get_session(lead.id).unwrap().unwrap();
        assert_eq!(
            store
                .session_resource_window_hold(&row, now)
                .unwrap()
                .unwrap()
                .0,
            SessionProvider::Bedrock
        );
        assert!(
            store
                .manager_v2_resource_gate(&config, None, SessionProvider::Bedrock, Some(lead.id))
                .unwrap_err()
                .to_string()
                .contains("manager_v2_provider_usage_limit")
        );
        window.windows[0].utilization = 0.0;
        window.observed_at = now + chrono::Duration::nanoseconds(1);
        store
            .upsert_provider_rate_limit_snapshot(&window, None)
            .unwrap();
        store
            .update_session_status(lead.id, SessionStatus::Completed)
            .unwrap();
        complete(&store, continued, 0.0);
        let snapshot = store.manager_v2_resource_snapshot(&config).unwrap();
        assert_eq!(snapshot["active_sessions"], 0);
        for provider in [runtime, SessionProvider::Bedrock] {
            store
                .manager_v2_resource_gate(&config, None, provider, None)
                .unwrap();
        }
    }
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn frozen_resource_route_persists_across_store_reopen_5916() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("route.db");
    let id = Uuid::new_v4();
    {
        let store = Store::open(&path).unwrap();
        store
            .freeze_session_resource_provider(
                id,
                SessionProvider::Harness,
                Some(MODEL),
                Some("https://endpoint.example.test"),
            )
            .unwrap();
    }
    let store = Store::open(&path).unwrap();
    // A replay cannot replace the admitted route with a model-derived bucket.
    store
        .freeze_session_resource_provider(id, SessionProvider::Harness, Some(MODEL), None)
        .unwrap();
    let identity = store
        .session_resource_providers(id, SessionProvider::Harness, Some(MODEL))
        .unwrap();
    assert_eq!(identity.primary, SessionProvider::Harness);
    assert_eq!(
        identity.iter().collect::<Vec<_>>(),
        vec![SessionProvider::Harness]
    );
    let route = store
        .session_resource_launch_route(id, SessionProvider::Harness)
        .unwrap()
        .unwrap();
    assert_eq!(route.model.as_deref(), Some(MODEL));
    assert_eq!(
        route.base_url.as_deref(),
        Some("https://endpoint.example.test/")
    );
    route
        .validate(route.runtime, Some(MODEL), route.base_url.as_deref())
        .unwrap();
    assert!(
        route
            .validate(route.runtime, Some(MODEL), None)
            .unwrap_err()
            .contains("session_resource_route_unavailable")
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn route_windows_and_reset_notices_share_admission_identity_5916() {
    for custom in [false, true] {
        let (store, config, lead, _repo) = world();
        set_tuple(
            &store,
            lead.id,
            SessionProvider::Harness,
            SessionStatus::Completed,
        );
        let billing = if custom {
            SessionProvider::Harness
        } else {
            SessionProvider::Bedrock
        };
        store
            .freeze_session_resource_provider(
                lead.id,
                SessionProvider::Harness,
                Some(MODEL),
                custom.then_some("https://endpoint.example.test"),
            )
            .unwrap();
        let session = store.get_session(lead.id).unwrap().unwrap();
        let other = if custom {
            SessionProvider::Bedrock
        } else {
            SessionProvider::Harness
        };
        let now = Utc::now();
        for provider in [other, billing] {
            store
                .upsert_provider_rate_limit_snapshot(
                    &ProviderRateLimitSnapshot {
                        provider,
                        status: None,
                        rate_limit_type: None,
                        overage_status: None,
                        is_using_overage: false,
                        observed_at: now,
                        windows: vec![ProviderRateLimitWindow {
                            window_key: "five_hour".into(),
                            utilization: 1.0,
                            resets_at_epoch: Some(now.timestamp() + 3600),
                        }],
                        stale_reason: None,
                    },
                    None,
                )
                .unwrap();
            let mut request = admission_request(&session);
            request.model = session.model.clone();
            request.effort = session.effort.clone();
            let result = store.manager_v2_resource_admission(&request, session.provider);
            if provider == other {
                result.unwrap();
            } else {
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("manager_v2_provider_usage_limit")
                );
                let (notice_provider, hold) = store
                    .session_resource_window_hold(&session, now)
                    .unwrap()
                    .unwrap();
                assert_eq!(notice_provider, billing);
                assert_eq!(hold.until.timestamp(), now.timestamp() + 3600);
            }
        }
        // The common precheck sees the same billed window before a sandbox
        // allocation as transactional admission does after it.
        let error = store
            .manager_v2_resource_gate_for_parent(config.epic_ids[0], billing, None)
            .unwrap_err()
            .to_string();
        assert!(error.contains("manager_v2_provider_usage_limit"), "{error}");
    }
}

// #5939: the same facts for a Harness Bedrock GPT route.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[path = "bedrock_gpt_route_tests.rs"]
mod bedrock_gpt_route;
