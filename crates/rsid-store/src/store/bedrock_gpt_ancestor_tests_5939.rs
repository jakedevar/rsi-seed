//! #5939: an ancestor portfolio node's Bedrock cap counts a Harness session
//! that runs a Bedrock OpenAI GPT model with no explicit endpoint (Harness
//! dispatches it to AWS Bedrock), and an explicit endpoint keeps it in the
//! Harness bucket. Child of the delegation tests for the node fixtures.

use super::*;
use rsi_common::harness_manager_v2::ManagerProviderLimitV2;

const BEDROCK_GPT: &str = "global.openai.gpt-5.6-sol";

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn harness_bedrock_gpt_obeys_ancestor_bedrock_capacity_5939() {
    let store = Store::open_in_memory().unwrap();
    let project = project(&store, "Bedrock GPT ancestor capacity");
    let launch_of = |provider, model: &str| ManagerLaunchChoiceV2 {
        provider,
        model: model.into(),
        effort: None,
    };
    let harness_bedrock = launch_of(SessionProvider::Harness, BEDROCK_GPT);
    let exact = launch_of(SessionProvider::Bedrock, BEDROCK_GPT);
    let native = launch_of(SessionProvider::Harness, "gpt-5.5");
    let allowed = vec![harness_bedrock.clone(), exact.clone(), native.clone()];
    let limits = |max_active| {
        [SessionProvider::Bedrock, SessionProvider::Harness]
            .map(|provider| ManagerProviderLimitV2 {
                provider,
                max_active,
            })
            .to_vec()
    };
    let top_seat = session(&store, None);
    let mut top = root("top-bedrock-gpt", top_seat, &[project], "top-bedrock-gpt");
    top.allowed_launches = allowed.clone();
    top.policy = tier_policy(0);
    top.policy.provider_limits = limits(2);
    let top = create(&store, &top).unwrap();
    let low_seat = session(&store, None);
    let mut low = root("low-bedrock-gpt", low_seat, &[project], "low-bedrock-gpt");
    low.parent_node_id = Some(top.node_id);
    low.allowed_launches = allowed;
    low.policy = tier_policy(1);
    low.policy.provider_limits = limits(1);
    create(&store, &low).unwrap();
    let authority = node_authority(&store, low_seat, project);
    for endpoint in [None, Some("https://endpoint.example.test/v1")] {
        // Only the ancestor's ledger owns these workers; the child's own cap
        // is empty, so any refusal is the ancestor's.
        let workers = [
            node_worker(&store, project, Some(top_seat), 0.0),
            node_worker(&store, project, Some(top_seat), 0.0),
        ];
        for worker in workers {
            store
                .conn
                .execute(
                    "UPDATE sessions SET provider='Harness',model=?2,effort=NULL WHERE id=?1",
                    params![worker.to_string(), BEDROCK_GPT],
                )
                .unwrap();
            store
                .freeze_session_resource_provider(
                    worker,
                    SessionProvider::Harness,
                    Some(BEDROCK_GPT),
                    endpoint,
                )
                .unwrap();
        }
        let (full, free) = if endpoint.is_some() {
            (vec![&native], vec![&harness_bedrock, &exact])
        } else {
            (vec![&harness_bedrock, &exact], vec![&native])
        };
        for launch in full {
            assert_eq!(
                refusal(store.manager_action_resources(&authority, launch, None)),
                "manager_v2_provider_capacity",
                "endpoint={endpoint:?}: {launch:?}"
            );
        }
        for launch in free {
            store
                .manager_action_resources(&authority, launch, None)
                .unwrap_or_else(|error| panic!("endpoint={endpoint:?}: {launch:?}: {error}"));
        }
        // Release frees the ancestor's bucket again.
        for worker in workers {
            store
                .update_session_status(worker, SessionStatus::Completed)
                .unwrap();
        }
        for launch in [&harness_bedrock, &exact, &native] {
            store
                .manager_action_resources(&authority, launch, None)
                .unwrap();
        }
    }
}
