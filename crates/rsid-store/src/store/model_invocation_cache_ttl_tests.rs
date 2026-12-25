use super::*;
use crate::model_control::call_control::ModelCallUsage;
use crate::model_control::registry;
use rsi_common::model_control::{InvocationOwner, ModelInvocationPurpose};
use rsi_common::types::SessionProvider;

const BEDROCK_OPUS: &str = "us.anthropic.claude-opus-5-5-v1:0";

fn claude_request(
    purpose: ModelInvocationPurpose,
    session_id: Uuid,
    baseline_cache_creation_tokens: u64,
) -> ModelAdmissionRequest {
    ModelAdmissionRequest {
        explicit_endpoint: false,
        purpose,
        provider: Some("Claude".to_string()),
        model: Some(BEDROCK_OPUS.to_string()),
        backend: Some("Claude".to_string()),
        effort: None,
        trigger: "test".to_string(),
        owner: InvocationOwner {
            session_id: Some(session_id),
            ..Default::default()
        },
        dedup_key: Some(format!("cache-ttl-7763-{}", Uuid::new_v4())),
        request_fingerprint: None,
        parent_invocation_id: None,
        retry_of_invocation_id: None,
        expected_usage: Some(ExpectedUsage {
            input_tokens: 1_000_000,
            output_tokens: 1_000_000,
            cache_creation_tokens: 1_000_000,
            cache_read_tokens: 1_000_000,
            reasoning_tokens: 0,
            embedding_input_count: 0,
            wall_time_ms: 1_000_000,
        }),
        baseline_input_tokens: if baseline_cache_creation_tokens > 0 {
            50_000
        } else {
            0
        },
        baseline_output_tokens: 0,
        baseline_cache_creation_tokens,
        baseline_cache_read_tokens: 0,
        baseline_reasoning_tokens: 0,
        baseline_embedding_input_count: 0,
        baseline_wall_time_ms: 0,
    }
}

fn admit(store: &Store, request: &ModelAdmissionRequest) -> Uuid {
    let invocation = Uuid::new_v4();
    let outcome = store
        .admit_model_invocation(
            invocation,
            *registry::lookup(request.purpose).unwrap(),
            ModelTier::Premium,
            request,
        )
        .unwrap();
    assert_eq!(outcome, StoreAdmissionOutcome::Admitted(invocation));
    invocation
}

type TtlRow = (
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<f64>,
);

fn ttl_row(store: &Store, invocation: Uuid) -> TtlRow {
    store
        .conn
        .query_row(
            "SELECT cache_creation_tokens, cache_creation_5m_tokens, cache_creation_1h_tokens,
                    baseline_cache_creation_5m_tokens, baseline_cache_creation_1h_tokens,
                    estimated_cost_usd
             FROM model_invocations WHERE id = ?1",
            params![invocation.to_string()],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .unwrap()
}

fn claude_session(store: &Store, five_minute: Option<u64>, one_hour: Option<u64>) -> Uuid {
    let id = Uuid::new_v4();
    let mut session = crate::test_support::test_session(id, std::path::PathBuf::from("/tmp"));
    session.provider = SessionProvider::Claude;
    session.model = Some(BEDROCK_OPUS.to_string());
    session.total_cache_creation_tokens = Some(five_minute.unwrap_or(0) + one_hour.unwrap_or(0));
    session.cache_creation_5m_tokens = five_minute;
    session.cache_creation_1h_tokens = one_hour;
    store.insert_session(&session).unwrap();
    id
}

fn price(usage: &ModelCallUsage) -> f64 {
    crate::model_control::cost::resolve_cost(
        "Claude",
        Some(BEDROCK_OPUS),
        Some("session.continue.resume"),
        usage,
    )
    .usd()
    .unwrap()
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn a_resume_records_its_own_cache_writes_by_ttl_and_prices_each_at_its_rate_7763() {
    let store = Store::open_in_memory().unwrap();
    let session = claude_session(&store, Some(100), Some(1_000));
    let invocation = admit(
        &store,
        &claude_request(
            ModelInvocationPurpose::SessionContinueResume,
            session,
            1_100,
        ),
    );
    let admitted = ttl_row(&store, invocation);
    assert_eq!((admitted.3, admitted.4), (Some(100), Some(1_000)));

    let completion = InvocationCompletion {
        input_tokens: Some(60_000),
        output_tokens: Some(500),
        cache_creation_tokens: Some(4_100),
        cache_creation_5m_tokens: Some(1_100),
        cache_creation_1h_tokens: Some(3_000),
        cache_read_tokens: Some(0),
        confidence: Some(ModelUsageConfidence::Measured),
        ..InvocationCompletion::default()
    };
    store
        .complete_model_invocation(invocation, &completion)
        .unwrap();
    let settled = ttl_row(&store, invocation);
    assert_eq!(
        (settled.0, settled.1, settled.2),
        (Some(3_000), Some(1_000), Some(2_000)),
        "the resume's own writes: the session totals net of the admission baselines"
    );

    let opus = crate::model_control::price_for_model(BEDROCK_OPUS).unwrap();
    let expected = (7_000.0 * opus.input_per_mtok
        + 500.0 * opus.output_per_mtok
        + 1_000.0 * opus.cache_write_per_mtok.unwrap()
        + 2_000.0 * opus.cache_write_1h_per_mtok.unwrap())
        / 1_000_000.0;
    let cost = settled.5.unwrap();
    assert!((cost - expected).abs() < 1e-12, "{cost} vs {expected}");
    assert!((opus.cache_write_1h_per_mtok.unwrap() - 8.0 * 1.1).abs() < 1e-12);
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn undivided_cache_writes_settle_unsplit_at_the_five_minute_rate_7763() {
    let store = Store::open_in_memory().unwrap();
    let session = claude_session(&store, None, None);
    let invocation = admit(
        &store,
        &claude_request(ModelInvocationPurpose::SessionLaunchFresh, session, 0),
    );
    store
        .complete_model_invocation(
            invocation,
            &InvocationCompletion {
                input_tokens: Some(10_000),
                output_tokens: Some(500),
                cache_creation_tokens: Some(3_000),
                cache_read_tokens: Some(0),
                confidence: Some(ModelUsageConfidence::Measured),
                ..InvocationCompletion::default()
            },
        )
        .unwrap();
    let settled = ttl_row(&store, invocation);
    assert_eq!(
        (settled.0, settled.1, settled.2, settled.3, settled.4),
        (Some(3_000), None, None, None, None)
    );
    let opus = crate::model_control::price_for_model(BEDROCK_OPUS).unwrap();
    let expected = (7_000.0 * opus.input_per_mtok
        + 500.0 * opus.output_per_mtok
        + 3_000.0 * opus.cache_write_per_mtok.unwrap())
        / 1_000_000.0;
    let cost = settled.5.unwrap();
    assert!((cost - expected).abs() < 1e-12, "{cost} vs {expected}");
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn cache_writes_no_split_names_are_five_minute_writes_7763() {
    let usage = |total: Option<u64>, five: Option<u64>, hour: Option<u64>| ModelCallUsage {
        input_tokens: Some(10_000),
        output_tokens: Some(0),
        cache_creation_tokens: total,
        cache_creation_5m_tokens: five,
        cache_creation_1h_tokens: hour,
        ..ModelCallUsage::default()
    };
    let split = |u: &ModelCallUsage| {
        let writes = rsid_config::model_control::cost::CacheWritesByTtl::of(u);
        (writes.five_minute, writes.one_hour)
    };
    assert_eq!(split(&usage(Some(3_000), None, None)), (3_000, 0));
    assert_eq!(
        split(&usage(Some(3_000), Some(0), Some(2_000))),
        (1_000, 2_000)
    );
    assert_eq!(split(&usage(None, Some(100), Some(200))), (100, 200));
    assert_eq!(split(&usage(Some(100), None, Some(400))), (0, 400));

    let opus = crate::model_control::price_for_model(BEDROCK_OPUS).unwrap();
    let premium = 2_000.0
        * (opus.cache_write_1h_per_mtok.unwrap() - opus.cache_write_per_mtok.unwrap())
        / 1_000_000.0;
    let undivided = price(&usage(Some(3_000), None, None));
    let divided = price(&usage(Some(3_000), Some(1_000), Some(2_000)));
    assert!((divided - undivided - premium).abs() < 1e-12);
    for model in [
        "claude-opus-5-5",
        "claude-sonnet-5-5",
        "claude-haiku-5-5",
        "claude-opus-4-8",
    ] {
        let price = crate::model_control::price_for_model(model).unwrap();
        assert!(
            (price.cache_write_1h_per_mtok.unwrap() - 2.0 * price.input_per_mtok).abs() < 1e-12,
            "{model}: a 1-hour write is twice the input rate"
        );
    }
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn the_cache_ttl_migration_upgrades_an_existing_ledger_7763() {
    let version = crate::store::tests::MODEL_INVOCATION_CACHE_TTL_SCHEMA_VERSION;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("cache-ttl-upgrade.sqlite");
    let store = Store::open_test_fixture(&path).unwrap();
    crate::store::tests::rewind_post_v121_tail_to(&store.conn, version - 1);
    let legacy = Uuid::new_v4();
    store
        .conn
        .execute(
            "INSERT INTO model_invocations
               (id,purpose,invocation_kind,foreground,paid_risk,admission_status,status,
                trigger_source,provider,model,cache_creation_tokens,estimated_cost_usd,created_at)
             VALUES (?1,'session.launch.fresh','session_lifecycle','foreground','paid',
                     'admitted','completed','test','Claude',?2,3000,0.25,
                     '2026-11-24T00:00:00.000000000Z')",
            params![legacy.to_string(), BEDROCK_OPUS],
        )
        .unwrap();
    let catalog = crate::store::catalog_sql_by_name(&store.conn);
    drop(store);

    let store = Store::open(&path).unwrap();
    crate::store::assert_catalog_preserved_across_replay(&catalog, &store.conn, version - 1);
    assert_eq!(
        ttl_row(&store, legacy),
        (Some(3_000), None, None, None, None, Some(0.25)),
        "an existing row keeps its figures and reads as undivided"
    );
    let session = claude_session(&store, Some(0), Some(500));
    let invocation = admit(
        &store,
        &claude_request(ModelInvocationPurpose::SessionContinueResume, session, 500),
    );
    store
        .complete_model_invocation(
            invocation,
            &InvocationCompletion {
                input_tokens: Some(51_000),
                output_tokens: Some(10),
                cache_creation_tokens: Some(900),
                cache_creation_5m_tokens: Some(0),
                cache_creation_1h_tokens: Some(900),
                confidence: Some(ModelUsageConfidence::Measured),
                ..InvocationCompletion::default()
            },
        )
        .unwrap();
    let settled = ttl_row(&store, invocation);
    assert_eq!(
        (settled.0, settled.1, settled.2),
        (Some(400), Some(0), Some(400))
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn a_resume_after_a_result_only_run_nets_out_the_sessions_split_7763() {
    let store = Store::open_in_memory().unwrap();
    let session = claude_session(&store, Some(0), Some(1_000));
    store
        .conn
        .execute(
            "UPDATE sessions SET total_cache_creation_tokens = NULL WHERE id = ?1",
            params![session.to_string()],
        )
        .unwrap();
    let mut request = claude_request(ModelInvocationPurpose::SessionContinueResume, session, 0);
    request.baseline_output_tokens = 200;
    let invocation = admit(&store, &request);
    let admitted = ttl_row(&store, invocation);
    assert_eq!((admitted.3, admitted.4), (Some(0), Some(1_000)));

    store
        .complete_model_invocation(
            invocation,
            &InvocationCompletion {
                input_tokens: Some(10_000),
                output_tokens: Some(300),
                cache_creation_tokens: Some(500),
                cache_creation_5m_tokens: Some(0),
                cache_creation_1h_tokens: Some(1_500),
                cache_read_tokens: Some(0),
                confidence: Some(ModelUsageConfidence::Measured),
                ..InvocationCompletion::default()
            },
        )
        .unwrap();
    let settled = ttl_row(&store, invocation);
    assert_eq!(
        (settled.0, settled.1, settled.2),
        (Some(500), Some(0), Some(500)),
        "the earlier run's 1-hour writes stay with the earlier run"
    );

    let unsplit = claude_session(&store, None, None);
    let mut request = claude_request(ModelInvocationPurpose::SessionContinueResume, unsplit, 0);
    request.baseline_output_tokens = 200;
    let invocation = admit(&store, &request);
    let admitted = ttl_row(&store, invocation);
    assert_eq!((admitted.3, admitted.4), (Some(0), Some(0)));
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn startup_recovery_settles_the_sessions_cache_writes_by_ttl_7763() {
    let store = Store::open_in_memory().unwrap();
    let session = claude_session(&store, Some(1_000), Some(2_000));
    store
        .conn
        .execute(
            "UPDATE sessions SET status = 'Running', total_input_tokens = 10000,
                    total_output_tokens = 500, total_cache_read_tokens = 0
             WHERE id = ?1",
            params![session.to_string()],
        )
        .unwrap();
    let invocation = admit(
        &store,
        &claude_request(ModelInvocationPurpose::SessionLaunchFresh, session, 0),
    );

    assert_eq!(store.reconcile_running_model_invocations().unwrap(), 1);
    let settled = ttl_row(&store, invocation);
    assert_eq!(
        (settled.0, settled.1, settled.2),
        (Some(3_000), Some(1_000), Some(2_000))
    );
    let opus = crate::model_control::price_for_model(BEDROCK_OPUS).unwrap();
    let expected = (7_000.0 * opus.input_per_mtok
        + 500.0 * opus.output_per_mtok
        + 1_000.0 * opus.cache_write_per_mtok.unwrap()
        + 2_000.0 * opus.cache_write_1h_per_mtok.unwrap())
        / 1_000_000.0;
    let cost = settled.5.unwrap();
    assert!((cost - expected).abs() < 1e-12, "{cost} vs {expected}");
}

// #7763: a resume admitted before the cache TTL migration and still running after it has no TTL baseline, so recovery keeps the earlier launch's split off it.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn an_in_flight_resume_from_before_the_ttl_migration_recovers_without_its_predecessors_split_7763()
{
    let version = crate::store::tests::MODEL_INVOCATION_CACHE_TTL_SCHEMA_VERSION;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("cache-ttl-in-flight.sqlite");
    let store = Store::open_test_fixture(&path).unwrap();
    let session = claude_session(&store, Some(0), Some(100));
    store
        .conn
        .execute(
            "UPDATE sessions SET status = 'Running', total_input_tokens = 60000,
                    total_output_tokens = 500, total_cache_read_tokens = 0
             WHERE id = ?1",
            params![session.to_string()],
        )
        .unwrap();
    let legacy_resume = admit(
        &store,
        &claude_request(ModelInvocationPurpose::SessionContinueResume, session, 100),
    );
    crate::store::tests::rewind_post_v121_tail_to(&store.conn, version - 1);
    drop(store);

    let store = Store::open(&path).unwrap();
    let admitted = ttl_row(&store, legacy_resume);
    assert_eq!((admitted.3, admitted.4), (None, None));
    let floor = store
        .invocation_usage_floor(legacy_resume)
        .unwrap()
        .unwrap();
    assert_eq!(
        (
            floor.cache_creation_tokens,
            floor.cache_creation_5m_tokens,
            floor.cache_creation_1h_tokens
        ),
        (100, None, None),
        "a resume with no TTL baseline has an unknown split floor"
    );

    assert_eq!(store.reconcile_running_model_invocations().unwrap(), 1);
    let settled = ttl_row(&store, legacy_resume);
    assert_eq!(
        (settled.0, settled.1, settled.2),
        (Some(0), None, None),
        "the earlier launch's 100 1-hour writes are not charged to this resume"
    );
    let opus = crate::model_control::price_for_model(BEDROCK_OPUS).unwrap();
    let expected = (10_000.0 * opus.input_per_mtok + 500.0 * opus.output_per_mtok) / 1_000_000.0;
    let cost = settled.5.unwrap();
    assert!((cost - expected).abs() < 1e-12, "{cost} vs {expected}");

    let fresh_session = claude_session(&store, Some(0), Some(100));
    let fresh = admit(
        &store,
        &claude_request(ModelInvocationPurpose::SessionLaunchFresh, fresh_session, 0),
    );
    let floor = store.invocation_usage_floor(fresh).unwrap().unwrap();
    assert_eq!(
        (
            floor.cache_creation_5m_tokens,
            floor.cache_creation_1h_tokens
        ),
        (Some(0), Some(0)),
        "a fresh launch starts its split from zero"
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn fable_5_2_prices_at_its_published_rates_on_every_route_7797() {
    let rates = |model: &str| {
        let price = crate::model_control::price_for_model(model).unwrap();
        [
            price.input_per_mtok,
            price.output_per_mtok,
            price.cache_read_per_mtok.unwrap(),
            price.cache_write_per_mtok.unwrap(),
            price.cache_write_1h_per_mtok.unwrap(),
        ]
    };
    let published = [8.0, 40.0, 0.2, 10.0, 16.0];
    for (model, factor) in [
        ("claude-fable-5-2", 1.0),
        ("global.anthropic.claude-fable-5-2", 1.0),
        ("us.anthropic.claude-fable-5-2", 1.1),
        ("anthropic.claude-fable-5-2", 1.1),
    ] {
        for (rate, list) in rates(model).iter().zip(published) {
            assert!(
                (rate - list * factor).abs() < 1e-9,
                "{model}: {rate} vs {list} x {factor}"
            );
        }
    }
}
