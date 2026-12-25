//! #6285: the live Harness model catalog against fake list servers. No test
//! reaches a real provider endpoint.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use serde_json::json;
use std::sync::Arc;
use wiremock::matchers::{header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const INCEPTION_KEY: &str = "inception-fake-key-6285";
const ANTHROPIC_KEY: &str = "sk-ant-api03-fake-key-6285";
const OPENAI_KEY: &str = "sk-openai-fake-key-6285";

fn vault_with(keys: &[(Slot, &str)]) -> (tempfile::TempDir, VaultHandle) {
    let root = tempfile::tempdir().unwrap();
    let vault =
        crate::vault::VaultHandleBuilder::new(Arc::new(crate::vault::VaultSettings::default()))
            .dir(root.path().join("vault"))
            .env(|_| None)
            .open()
            .unwrap();
    for (slot, key) in keys {
        vault.set(*slot, key).unwrap();
    }
    (root, vault)
}

fn endpoints(uri: &str) -> Endpoints {
    Endpoints {
        inception: format!("{uri}/v1"),
        anthropic: uri.to_string(),
        openai: format!("{uri}/v1"),
        ollama: uri.to_string(),
    }
}

/// Inception's documented `GET /v1/models` example (2026-11-07), trimmed:
/// three chat models with tools, the decisions-only preview and the FIM/edit
/// model.
fn inception_models_body() -> Value {
    let chat = |id: &str, name: &str, context: u64| {
        json!({
            "id": id, "name": name, "created": 1_745_798_400,
            "input_modalities": ["text"], "output_modalities": ["text"],
            "context_length": context, "max_output_length": 50_000,
            "pricing": {"prompt": "0", "completion": "0"},
            "supported_sampling_parameters": ["temperature", "stop"],
            "supported_features": ["tools", "json_mode", "structured_outputs"],
            "supported_endpoints": ["chat.completions"],
        })
    };
    json!({"data": [
        chat("mercury-2", "Inception: Mercury 2", 128_000),
        chat("mercury-2.5", "Inception: Mercury 2.5", 260_000),
        chat("mercury-3", "Inception: Mercury 3", 1_000_000),
        {
            "id": "mercury-decide", "name": "Inception: Mercury Decide",
            "context_length": 65_536, "supported_features": [],
            "supported_endpoints": ["decisions"],
        },
        {
            "id": "mercury-edit-2", "name": "Inception: Mercury Edit 2",
            "context_length": 32_000, "supported_features": [],
            "supported_endpoints": ["edit.completions", "fim.completions"],
        },
    ]})
}

fn ids(models: &[(String, String)]) -> Vec<&str> {
    models.iter().map(|(id, _)| id.as_str()).collect()
}

/// Read the snapshot until `ready` holds (the background fetch finished).
async fn settled(
    catalog: &Arc<LiveCatalog>,
    vault: &VaultHandle,
    ready: impl Fn(&HarnessCatalog) -> bool,
) -> HarnessCatalog {
    for _ in 0..200 {
        let snapshot = catalog.snapshot(vault, false);
        if ready(&snapshot) {
            return snapshot;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("the background fetch never settled");
}

/// #6285 acceptance 1, 2, 4: an Inception key lists Inception's live models
/// (mercury-3 included, non-chat models dropped) with their reported windows;
/// the first read returns at once, unavailable, while the fetch runs.
#[tokio::test]
async fn an_inception_key_lists_the_live_chat_models_without_blocking_the_read() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .and(header("authorization", format!("Bearer {INCEPTION_KEY}")))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(inception_models_body())
                .set_delay(Duration::from_millis(300)),
        )
        .expect(1)
        .mount(&server)
        .await;
    let (_root, vault) = vault_with(&[(Slot::Inception, INCEPTION_KEY)]);
    let catalog = LiveCatalog::new(endpoints(&server.uri()));

    let started = Instant::now();
    let first = catalog.snapshot(&vault, false);
    assert!(started.elapsed() < Duration::from_millis(200));
    let inception = first.view(Backend::Inception).unwrap();
    assert_eq!(inception.source, CatalogSource::Unavailable);
    assert_eq!(inception.degraded_reason, Some(REASON_PENDING));
    assert!(first.menu().is_empty());

    let ready = settled(&catalog, &vault, |c| c.source() == CatalogSource::Live).await;
    assert_eq!(
        ids(&ready.menu()),
        ["mercury-2", "mercury-2.5", "mercury-3"]
    );
    assert_eq!(
        ready.menu()[2],
        (
            "mercury-3".to_string(),
            "Mercury 3 (Inception Direct)".to_string()
        )
    );
    assert!(!ready.degraded());
    assert!(ready.fetched_at().is_some());
    let (backend, tokens, _) = catalog.cached_context_window("mercury-3").unwrap();
    assert_eq!((backend, tokens), (Backend::Inception, 1_000_000));
    // A fresh list is not fetched again (`expect(1)`).
    let _ = catalog.snapshot(&vault, false);
}

/// #6285 acceptance 2: a failed refresh keeps the last good list, typed stale
/// and degraded; the reason never carries the key.
#[tokio::test]
async fn a_failed_refresh_keeps_the_last_good_list_as_stale() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(inception_models_body()))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(503).set_body_string(INCEPTION_KEY))
        .mount(&server)
        .await;
    let catalog = LiveCatalog::new(endpoints(&server.uri()));
    let secret = SecretString::new(INCEPTION_KEY.into());
    catalog
        .refresh(Backend::Inception, Some(secret.clone()))
        .await;
    catalog.refresh(Backend::Inception, Some(secret)).await;

    let (_root, vault) = vault_with(&[(Slot::Inception, INCEPTION_KEY)]);
    let snapshot = catalog.snapshot(&vault, false);
    let view = snapshot.view(Backend::Inception).unwrap();
    assert_eq!(view.source, CatalogSource::Stale);
    assert_eq!(view.degraded_reason, Some(REASON_HTTP_STATUS));
    assert_eq!(
        snapshot.degraded_reason().as_deref(),
        Some("inception:list_http_error")
    );
    assert!(ids(&snapshot.menu()).contains(&"mercury-3"));
    assert!(!format!("{snapshot:?}").contains(INCEPTION_KEY));
}

/// An unreachable endpoint with no last good list is unavailable and
/// degraded: nothing is invented in its place.
#[tokio::test]
async fn an_unreachable_backend_is_degraded_with_no_invented_models() {
    // A listener that hangs up on every connection: a transport failure on
    // a port nothing else can take while the test runs.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let uri = format!("http://{}", listener.local_addr().unwrap());
    let hang_up = tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            drop(socket);
        }
    });
    let catalog = LiveCatalog::new(endpoints(&uri));
    let (_root, vault) = vault_with(&[(Slot::Openai, OPENAI_KEY)]);
    let snapshot = settled(&catalog, &vault, |c| {
        c.view(Backend::Openai)
            .is_some_and(|view| view.degraded_reason != Some(REASON_PENDING))
    })
    .await;
    let view = snapshot.view(Backend::Openai).unwrap();
    assert_eq!(view.source, CatalogSource::Unavailable);
    assert_eq!(view.degraded_reason, Some(REASON_TRANSPORT));
    assert!(snapshot.menu().is_empty());
    // The keyless local server that never answered is not offered.
    assert!(snapshot.view(Backend::Ollama).is_none());
    hang_up.abort();
}

/// Offline (#130), no fetch starts and the view says why.
#[tokio::test]
async fn offline_starts_no_fetch() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(inception_models_body()))
        .expect(0)
        .mount(&server)
        .await;
    let catalog = LiveCatalog::new(endpoints(&server.uri()));
    let (_root, vault) = vault_with(&[(Slot::Inception, INCEPTION_KEY)]);
    let snapshot = catalog.snapshot(&vault, true);
    assert_eq!(
        snapshot.degraded_reason().as_deref(),
        Some("inception:offline")
    );
    tokio::time::sleep(Duration::from_millis(100)).await;
}

/// No key, no backend: the menu holds only what a resolvable key lists.
#[tokio::test]
async fn a_backend_without_a_key_is_not_listed() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/tags"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"models": []})))
        .mount(&server)
        .await;
    let catalog = LiveCatalog::new(endpoints(&server.uri()));
    let (_root, vault) = vault_with(&[]);
    let snapshot = settled(&catalog, &vault, |c| c.view(Backend::Ollama).is_some()).await;
    assert_eq!(
        snapshot
            .backends
            .iter()
            .map(|view| view.backend)
            .collect::<Vec<_>>(),
        [Backend::Ollama]
    );
    assert!(snapshot.menu().is_empty());
}

/// Anthropic: every page is read with the documented headers, retired models
/// are dropped and `max_input_tokens` is kept.
#[tokio::test]
async fn anthropic_pages_are_followed_with_the_documented_headers() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .and(header("x-api-key", ANTHROPIC_KEY))
        .and(header("anthropic-version", "2023-06-01"))
        .and(query_param("after_id", "claude-opus-5-5"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [
                {"id": "claude-haiku-4-5", "display_name": "Claude Haiku 4.5",
                 "lifecycle": "deprecated", "max_input_tokens": 200_000, "type": "model"},
                {"id": "claude-2-1", "display_name": "Claude 2.1",
                 "lifecycle": "retired", "type": "model"},
            ],
            "has_more": false, "first_id": "claude-haiku-4-5", "last_id": "claude-2-1",
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .and(header("x-api-key", ANTHROPIC_KEY))
        .and(query_param("limit", "1000"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{"id": "claude-opus-5-5", "display_name": "Claude Opus 5.5",
                      "lifecycle": "active", "max_input_tokens": 1_000_000,
                      "max_tokens": 128_000, "type": "model"}],
            "has_more": true, "first_id": "claude-opus-5-5", "last_id": "claude-opus-5-5",
        })))
        .mount(&server)
        .await;
    let catalog = LiveCatalog::new(endpoints(&server.uri()));
    let secret = SecretString::new(ANTHROPIC_KEY.into());
    catalog.refresh(Backend::Anthropic, Some(secret)).await;
    let (_root, vault) = vault_with(&[(Slot::Anthropic, ANTHROPIC_KEY)]);
    let menu = catalog.snapshot(&vault, false).menu();
    assert_eq!(
        menu,
        [
            ("claude-opus-5-5".into(), "Claude Opus 5.5 (Direct)".into()),
            (
                "claude-haiku-4-5".into(),
                "Claude Haiku 4.5 (Direct, deprecated)".into()
            ),
        ]
    );
    assert_eq!(
        catalog.cached_context_window("claude-opus-5-5").unwrap().1,
        1_000_000
    );
}

/// OpenAI reports no capability: the menu keeps the ids the Harness routes
/// to OpenAI and drops non-chat families; it never adds one.
#[test]
fn openai_keeps_routable_chat_ids_newest_first() {
    let body = json!({"object": "list", "data": [
        {"id": "gpt-4o", "created": 10, "object": "model", "owned_by": "system"},
        {"id": "gpt-6", "created": 30, "object": "model", "owned_by": "system"},
        {"id": "o4-mini", "created": 20, "object": "model", "owned_by": "system"},
        {"id": "o3", "created": 25, "object": "model", "owned_by": "system"},
        {"id": "text-embedding-3-large", "created": 5, "object": "model", "owned_by": "system"},
        {"id": "gpt-4o-mini-tts", "created": 6, "object": "model", "owned_by": "system"},
        {"id": "gpt-4o-realtime-preview", "created": 7, "object": "model", "owned_by": "system"},
        {"id": "gpt-image-1", "created": 8, "object": "model", "owned_by": "system"},
        {"id": "o1-pro", "created": 9, "object": "model", "owned_by": "system"},
        {"id": "gpt-5-codex", "created": 11, "object": "model", "owned_by": "system"},
        {"id": "whisper-1", "created": 1, "object": "model", "owned_by": "system"},
    ]});
    let models = parse_openai(&body).unwrap();
    let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids, ["gpt-6", "o4-mini", "gpt-4o"]);
    assert_eq!(models[0].label, "gpt-6 (Direct)");
    assert_eq!(models[0].context_window, None);
}

/// Ollama: installed models as `ollama/<name>`, embeddings dropped.
#[test]
fn ollama_lists_installed_models_under_its_route_prefix() {
    let body = json!({"models": [
        {"name": "qwen3:8b", "model": "qwen3:8b", "details": {"family": "qwen3"}},
        {"name": "nomic-embed-text:latest", "model": "nomic-embed-text:latest"},
        {"name": "gemma4", "model": "gemma4"},
    ]});
    let models = parse_ollama(&body).unwrap();
    let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids, ["ollama/gemma4", "ollama/qwen3:8b"]);
    assert_eq!(models[1].label, "qwen3:8b (Ollama)");
    assert_eq!(Backend::for_model("ollama/qwen3:8b"), Some(Backend::Ollama));
    assert_eq!(ollama_wire_model("ollama/qwen3:8b"), Some("qwen3:8b"));
    assert_eq!(ollama_wire_model("ollama/"), None);
}

/// The route rule the verdict and context lookup share.
#[test]
fn models_map_to_the_backend_their_launch_runs_on() {
    assert_eq!(Backend::for_model("mercury-3"), Some(Backend::Inception));
    assert_eq!(
        Backend::for_model("claude-opus-5-5"),
        Some(Backend::Anthropic)
    );
    assert_eq!(Backend::for_model("gpt-6"), Some(Backend::Openai));
    assert_eq!(Backend::for_model("deepseek-chat"), None);
}

/// A malformed or oversized body is a typed failure, not a partial list.
#[tokio::test]
async fn malformed_and_oversized_bodies_are_typed_failures() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{\"data\": 7}"))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/tags"))
        .respond_with(
            ResponseTemplate::new(200).set_body_string("x".repeat(MAX_LIST_BODY_BYTES + 1)),
        )
        .mount(&server)
        .await;
    let endpoints = endpoints(&server.uri());
    let secret = SecretString::new(INCEPTION_KEY.into());
    assert_eq!(
        fetch(&endpoints, Backend::Inception, Some(&secret)).await,
        Err(REASON_MALFORMED)
    );
    assert_eq!(
        fetch(&endpoints, Backend::Ollama, None).await,
        Err(REASON_OVERSIZE)
    );
}

/// A refused key is typed `list_unauthorized`.
#[tokio::test]
async fn a_refused_key_is_typed_unauthorized() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(401).set_body_string("bad key"))
        .mount(&server)
        .await;
    let secret = SecretString::new(OPENAI_KEY.into());
    assert_eq!(
        fetch(&endpoints(&server.uri()), Backend::Openai, Some(&secret)).await,
        Err(REASON_UNAUTHORIZED)
    );
}

fn openai_body(count: usize) -> Value {
    let data: Vec<Value> = (0..count)
        .map(
            |n| json!({"id": format!("gpt-{n:04}"), "created": 1000 - n as i64, "object": "model"}),
        )
        .collect();
    json!({"object": "list", "data": data})
}

/// #6295: a list cut by the size cap reads stale with `list_truncated`, so a
/// valid model the cap dropped is admitted, not refused.
#[tokio::test]
async fn a_size_capped_list_is_stale_and_never_refuses_a_model() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(openai_body(MAX_MODELS_PER_BACKEND + 4)),
        )
        .mount(&server)
        .await;
    let catalog = LiveCatalog::new(endpoints(&server.uri()));
    let secret = SecretString::new(OPENAI_KEY.into());
    catalog.refresh(Backend::Openai, Some(secret)).await;
    let (_root, vault) = vault_with(&[(Slot::Openai, OPENAI_KEY)]);
    let snapshot = catalog.snapshot(&vault, false);
    let view = snapshot.view(Backend::Openai).unwrap();
    assert_eq!(view.models.len(), MAX_MODELS_PER_BACKEND);
    assert_eq!(view.source, CatalogSource::Stale);
    assert_eq!(view.degraded_reason, Some(REASON_TRUNCATED));
    // `gpt-0259` is a real model the cap dropped.
    assert!(!view.models.iter().any(|m| m.id == "gpt-0259"));
    assert_eq!(
        crate::harness_api::models::verdict_in(&snapshot, "gpt-0259"),
        crate::harness_api::models::HarnessModelVerdict::Admit
    );
}

/// #6295: a list exactly at the cap is complete and stays live and
/// authoritative.
#[tokio::test]
async fn a_list_at_the_cap_is_still_live() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(openai_body(MAX_MODELS_PER_BACKEND)))
        .mount(&server)
        .await;
    let catalog = LiveCatalog::new(endpoints(&server.uri()));
    let secret = SecretString::new(OPENAI_KEY.into());
    catalog.refresh(Backend::Openai, Some(secret)).await;
    let (_root, vault) = vault_with(&[(Slot::Openai, OPENAI_KEY)]);
    let snapshot = catalog.snapshot(&vault, false);
    let view = snapshot.view(Backend::Openai).unwrap();
    assert_eq!(view.source, CatalogSource::Live);
    assert_eq!(view.degraded_reason, None);
}

/// #6295: an Anthropic list that stops with pages unread is truncated.
#[tokio::test]
async fn an_anthropic_list_with_unread_pages_is_truncated() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{"id": "claude-opus-5-5", "display_name": "Claude Opus 5.5",
                      "lifecycle": "active", "type": "model"}],
            "has_more": true, "last_id": "claude-opus-5-5",
        })))
        .mount(&server)
        .await;
    let secret = SecretString::new(ANTHROPIC_KEY.into());
    let fetched = fetch(&endpoints(&server.uri()), Backend::Anthropic, Some(&secret))
        .await
        .unwrap();
    // Every page repeats the same model: after the page bound the provider
    // still reports `has_more`, so the list is incomplete.
    assert!(fetched.truncated);
    assert_eq!(fetched.models.len(), 1);
}

/// #6296: a refresh future dropped mid-fetch clears `in_flight`, so the cell
/// fetches again instead of wedging until restart.
#[tokio::test]
async fn a_dropped_refresh_clears_in_flight() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(inception_models_body())
                .set_delay(Duration::from_secs(30)),
        )
        .mount(&server)
        .await;
    let catalog = LiveCatalog::new(endpoints(&server.uri()));
    let secret = SecretString::new(INCEPTION_KEY.into());
    let key = catalog.credential_key(Some(&secret)).unwrap();
    catalog
        .cells()
        .entry((Backend::Inception, key.clone()))
        .or_default()
        .in_flight = true;
    let dropped = tokio::time::timeout(
        Duration::from_millis(100),
        Arc::clone(&catalog).refresh_tracked(Backend::Inception, key.clone(), Some(secret)),
    )
    .await;
    assert!(dropped.is_err(), "the fetch must still be running");
    assert!(
        !catalog.cells()[&(Backend::Inception, key)].in_flight,
        "a dropped refresh leaves the cell in flight"
    );
}

fn peppered(uri: &str, byte: u8) -> Arc<LiveCatalog> {
    LiveCatalog::with_pepper(
        endpoints(uri),
        Some(Pepper::from_bytes(zeroize::Zeroizing::new([byte; 32]))),
    )
}

fn cell_keys(catalog: &LiveCatalog, backend: Backend) -> Vec<String> {
    catalog
        .cells()
        .keys()
        .filter(|(cached, _)| *cached == backend)
        .map(|(_, key)| key.clone())
        .collect()
}

/// #1251: one credential is one cache cell, another credential is another, and
/// the cell key is the keyed digest, never the plain fingerprint.
#[test]
fn the_cache_key_is_per_credential_and_keyed() {
    let catalog = peppered("http://127.0.0.1:9", 3);
    let one = SecretString::new(INCEPTION_KEY.into());
    let same = SecretString::new(INCEPTION_KEY.into());
    let other = SecretString::new(OPENAI_KEY.into());
    let key = catalog.credential_key(Some(&one)).unwrap();
    assert_eq!(catalog.credential_key(Some(&same)), Some(key.clone()));
    assert_ne!(catalog.credential_key(Some(&other)), Some(key.clone()));
    assert_eq!(key.len(), 64);
    assert!(!key.starts_with(&one.fingerprint()));
    assert!(!key.contains(INCEPTION_KEY));
    // Another process (another pepper) derives another key for the same value.
    let elsewhere = peppered("http://127.0.0.1:9", 4);
    assert_ne!(elsewhere.credential_key(Some(&one)), Some(key));
    // The keyless local server keeps its empty cell key.
    assert_eq!(catalog.credential_key(None), Some(String::new()));
}

/// #1251: a rotated key still drops the old list: one cell per backend, under
/// the new credential's keyed digest.
#[tokio::test]
async fn a_rotated_key_replaces_the_cell_under_the_new_keyed_digest() {
    let catalog = peppered("http://127.0.0.1:9", 5);
    let (_root, first) = vault_with(&[(Slot::Inception, INCEPTION_KEY)]);
    let _ = catalog.snapshot(&first, true);
    let old = SecretString::new(INCEPTION_KEY.into());
    assert_eq!(
        cell_keys(&catalog, Backend::Inception),
        [catalog.credential_key(Some(&old)).unwrap()]
    );
    // Same credential again: the same single cell.
    let _ = catalog.snapshot(&first, true);
    assert_eq!(cell_keys(&catalog, Backend::Inception).len(), 1);

    let (_root, rotated) = vault_with(&[(Slot::Inception, "inception-rotated-key-1251")]);
    let _ = catalog.snapshot(&rotated, true);
    let new = SecretString::new("inception-rotated-key-1251".into());
    assert_eq!(
        cell_keys(&catalog, Backend::Inception),
        [catalog.credential_key(Some(&new)).unwrap()]
    );
}

/// #1251: with no pepper a keyed credential is neither cached nor fetched, so
/// nothing is shared across credentials and no weaker key is used.
#[tokio::test]
async fn without_a_pepper_a_keyed_backend_caches_and_fetches_nothing() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(inception_models_body()))
        .expect(0)
        .mount(&server)
        .await;
    let catalog = LiveCatalog::with_pepper(endpoints(&server.uri()), None);
    let secret = SecretString::new(INCEPTION_KEY.into());
    assert_eq!(catalog.credential_key(Some(&secret)), None);
    catalog
        .refresh(Backend::Inception, Some(secret.clone()))
        .await;
    assert!(cell_keys(&catalog, Backend::Inception).is_empty());

    for key in [INCEPTION_KEY, "inception-other-key-1251"] {
        let (_root, vault) = vault_with(&[(Slot::Inception, key)]);
        let snapshot = catalog.snapshot(&vault, false);
        let view = snapshot.view(Backend::Inception).unwrap();
        assert_eq!(view.source, CatalogSource::Unavailable);
        assert_eq!(view.degraded_reason, Some(REASON_CACHE_UNAVAILABLE));
        assert!(view.models.is_empty());
        assert!(snapshot.menu().is_empty());
    }
    assert!(cell_keys(&catalog, Backend::Inception).is_empty());
    // Give a wrongly spawned background fetch time to reach the server
    // (`expect(0)` fails the test when it does).
    tokio::time::sleep(Duration::from_millis(100)).await;
}
