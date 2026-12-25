//! #5939: a Harness session running a Bedrock OpenAI GPT model with no
//! explicit endpoint is dispatched to AWS Bedrock, so every resource fact
//! (own cap, active count, release, plan window) bills Bedrock. An explicit
//! endpoint keeps precedence and bills Harness. Child of the Bedrock alias
//! tests for their manager fixture.

use super::*;

const BEDROCK_GPT: &str = "global.openai.gpt-5.6-sol";
const NATIVE_GPT: &str = "gpt-5.5";
const ENDPOINT: &str = "https://endpoint.example.test/v1";

fn gpt_launch(provider: SessionProvider, model: &str) -> ManagerLaunchChoiceV2 {
    ManagerLaunchChoiceV2 {
        provider,
        model: model.into(),
        effort: None,
    }
}

/// The alias fixture (Bedrock capped at one) plus a Harness cap of one and the
/// GPT launches under test.
fn gpt_world() -> (Store, HarnessManagerConfigV1, Session, tempfile::TempDir) {
    let (store, config, lead, repo) = world();
    update_policy(&store, &config, |policy| {
        policy.allowed_launches.extend([
            gpt_launch(SessionProvider::Harness, BEDROCK_GPT),
            gpt_launch(SessionProvider::Bedrock, BEDROCK_GPT),
            gpt_launch(SessionProvider::Harness, NATIVE_GPT),
        ]);
        policy.provider_limits.push(ManagerProviderLimitV2 {
            provider: SessionProvider::Harness,
            max_active: 1,
        });
    });
    (store, config, lead, repo)
}

fn run_harness_gpt(store: &Store, session: Uuid, endpoint: Option<&str>) {
    store
        .conn
        .execute(
            "UPDATE sessions SET provider='Harness',model=?2,effort=NULL,status='Running' WHERE id=?1",
            params![session.to_string(), BEDROCK_GPT],
        )
        .unwrap();
    store
        .freeze_session_resource_provider(
            session,
            SessionProvider::Harness,
            Some(BEDROCK_GPT),
            endpoint,
        )
        .unwrap();
}

fn capacity_refused(result: Result<ManagerActionReceiptV2>) -> bool {
    result.is_err_and(|error| error.to_string().contains("manager_v2_provider_capacity"))
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn harness_bedrock_gpt_holds_and_releases_bedrock_capacity_5939() {
    for endpoint in [None, Some(ENDPOINT)] {
        let (store, config, lead, _repo) = gpt_world();
        run_harness_gpt(&store, lead.id, endpoint);
        let (billing, other) = if endpoint.is_some() {
            (SessionProvider::Harness, SessionProvider::Bedrock)
        } else {
            (SessionProvider::Bedrock, SessionProvider::Harness)
        };
        let context = format!("endpoint={endpoint:?}");
        let snapshot = store.manager_v2_resource_snapshot(&config).unwrap();
        assert_eq!(snapshot["active_sessions"], 1, "{context}");
        assert_eq!(
            snapshot["active_by_provider"][format!("{billing:?}")],
            1,
            "{context}: {snapshot}"
        );
        assert!(
            snapshot["active_by_provider"]
                .get(format!("{other:?}"))
                .is_none_or(|count| count == 0),
            "{context}: {snapshot}"
        );
        let error = store
            .manager_v2_resource_gate(&config, None, billing, None)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("manager_v2_provider_capacity"),
            "{context}: {error}"
        );
        store
            .manager_v2_resource_gate(&config, None, other, None)
            .unwrap();
        // The session's own continuation is credited in the cap it holds.
        store
            .manager_v2_resource_gate(&config, None, billing, Some(lead.id))
            .unwrap();
        // Own cap on the real create path: a Harness Bedrock GPT launch and an
        // exact Bedrock launch share the Bedrock bucket; a native GPT launch
        // is the Harness bucket.
        let held: Vec<_> = if billing == SessionProvider::Bedrock {
            vec![
                gpt_launch(SessionProvider::Harness, BEDROCK_GPT),
                gpt_launch(SessionProvider::Bedrock, BEDROCK_GPT),
            ]
        } else {
            vec![gpt_launch(SessionProvider::Harness, NATIVE_GPT)]
        };
        for launch in &held {
            assert!(
                capacity_refused(create_action(&store, &config, launch.clone())),
                "{context}: {launch:?}"
            );
        }
        // Release returns the slot to the bucket it was charged in.
        store
            .update_session_status(lead.id, SessionStatus::Completed)
            .unwrap();
        let snapshot = store.manager_v2_resource_snapshot(&config).unwrap();
        assert_eq!(snapshot["active_sessions"], 0, "{context}: {snapshot}");
        store
            .manager_v2_resource_gate(&config, None, billing, None)
            .unwrap();
        create_action(&store, &config, held[0].clone()).unwrap();
    }
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn harness_bedrock_gpt_admission_obeys_the_bedrock_window_5939() {
    for endpoint in [None, Some(ENDPOINT)] {
        let (store, config, lead, _repo) = gpt_world();
        run_harness_gpt(&store, lead.id, endpoint);
        store
            .update_session_status(lead.id, SessionStatus::Completed)
            .unwrap();
        let (billing, other) = if endpoint.is_some() {
            (SessionProvider::Harness, SessionProvider::Bedrock)
        } else {
            (SessionProvider::Bedrock, SessionProvider::Harness)
        };
        let session = store.get_session(lead.id).unwrap().unwrap();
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
            request.model = Some(BEDROCK_GPT.into());
            let result = store.manager_v2_resource_admission(&request, session.provider);
            if provider == other {
                result.unwrap();
                continue;
            }
            let error = result.unwrap_err().to_string();
            assert!(
                error.contains("manager_v2_provider_usage_limit"),
                "endpoint={endpoint:?}: {error}"
            );
            let (held_by, hold) = store
                .session_resource_window_hold(&session, now)
                .unwrap()
                .unwrap();
            assert_eq!(held_by, billing);
            assert_eq!(hold.until.timestamp(), now.timestamp() + 3600);
        }
        // A new Harness Bedrock GPT launch (no endpoint) is held by the
        // Bedrock window whichever route the running session had.
        let error = create_action(
            &store,
            &config,
            gpt_launch(SessionProvider::Harness, BEDROCK_GPT),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("manager_v2_provider_usage_limit"), "{error}");
    }
}

/// #6984: a background helper whose call goes to an explicit endpoint is held
/// by that endpoint's (Harness) window even when its model is spelled as a
/// Bedrock ID; without an endpoint the same model is dispatched to Bedrock
/// and held by the Bedrock window.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[test]
fn helper_admission_bills_the_endpoint_it_dispatches_to_6984() {
    for explicit_endpoint in [false, true] {
        let (store, _config, lead, _repo) = gpt_world();
        run_harness_gpt(&store, lead.id, None);
        store
            .update_session_status(lead.id, SessionStatus::Completed)
            .unwrap();
        let session = store.get_session(lead.id).unwrap().unwrap();
        let (billing, other) = if explicit_endpoint {
            (SessionProvider::Harness, SessionProvider::Bedrock)
        } else {
            (SessionProvider::Bedrock, SessionProvider::Harness)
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
            request.purpose = ModelInvocationPurpose::SessionTitle;
            request.model = Some(BEDROCK_GPT.into());
            request.explicit_endpoint = explicit_endpoint;
            let result = store.manager_v2_resource_admission(&request, SessionProvider::Harness);
            if provider == other {
                result.unwrap();
            } else {
                let error = result.unwrap_err().to_string();
                assert!(
                    error.contains("manager_v2_provider_usage_limit"),
                    "endpoint={explicit_endpoint}: {error}"
                );
            }
        }
    }
}
