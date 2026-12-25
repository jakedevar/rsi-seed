//! hub #3039 operator configuration RPCs. Every test works in a temporary
//! directory: no test reads or writes the operator's `~/.claude/settings.json`,
//! `~/.rsi-seed/state.json` or vault. Keys are obviously fake.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use crate::config::{Config, RuntimeConfig};
use crate::vault::{VaultHandleBuilder, VaultSettings};
use rsi_common::operator_config::{
    CLAUDE_HOOKS_ABSENT_REVISION, CLAUDE_HOOKS_CONFLICT, CustomProviderKeyState,
    METHOD_DELETE_CLAUDE_HOOKS, METHOD_DELETE_CUSTOM_PROVIDER, METHOD_GET_CUSTOM_PROVIDER,
    METHOD_LIST_CLAUDE_HOOKS, METHOD_LIST_CUSTOM_PROVIDER_ROUTES, METHOD_LIST_CUSTOM_PROVIDERS,
    METHOD_PUT_CLAUDE_HOOKS, METHOD_PUT_CUSTOM_PROVIDER, METHOD_SET_CUSTOM_PROVIDER_ROUTE,
};
use std::fs;
use std::sync::Arc;
use tracing_subscriber::layer::SubscriberExt as _;
use uuid::Uuid;

pub(super) const FAKE_KEY: &str = "fake-key-3039-not-a-real-credential";
const FAKE_KEY_ROTATED: &str = "fake-key-3039-rotated-not-real";

pub(super) struct Fixture {
    _root: tempfile::TempDir,
    pub(super) vault_dir: std::path::PathBuf,
    pub(super) store: Store,
    pub(super) vault: VaultHandle,
    pub(super) runtime_config: Arc<RuntimeConfig>,
    pub(super) paths: OperatorConfigPaths,
}

impl Fixture {
    pub(super) fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let vault_dir = root.path().join("vault");
        let vault = VaultHandleBuilder::new(Arc::new(VaultSettings::default()))
            .dir(&vault_dir)
            .env(|_| None)
            .open()
            .unwrap();
        let paths = OperatorConfigPaths::under(root.path());
        Self {
            vault_dir,
            store: Store::open_in_memory().unwrap(),
            vault,
            runtime_config: RuntimeConfig::from_config(&Config::default()),
            paths,
            _root: root,
        }
    }

    pub(super) fn call(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value> {
        handle(
            &OperatorConfigContext {
                store: &self.store,
                vault: &self.vault,
                runtime_config: &self.runtime_config,
                paths: &self.paths,
            },
            method,
            false,
            &params,
        )
    }

    pub(super) fn ok(&self, method: &str, params: serde_json::Value) -> serde_json::Value {
        self.call(method, params)
            .unwrap_or_else(|error| panic!("{method} failed: {error}"))
    }
}

struct LogLayer {
    events: Arc<std::sync::Mutex<Vec<String>>>,
}

struct FieldVisitor(Vec<String>);

impl tracing::field::Visit for FieldVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0.push(format!("{}={:?}", field.name(), value));
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for LogLayer {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _context: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let mut visitor = FieldVisitor(Vec::new());
        event.record(&mut visitor);
        self.events.lock().unwrap().push(visitor.0.join(" "));
    }
}

fn mentions(haystack: &str, needle: &str) -> usize {
    haystack.matches(needle).count()
}

#[test]
fn put_key_round_trips_to_the_vault_and_no_response_row_or_log_carries_it() {
    let fixture = Fixture::new();
    let logs = Arc::new(std::sync::Mutex::new(Vec::new()));
    let subscriber = tracing_subscriber::registry().with(LogLayer {
        events: Arc::clone(&logs),
    });
    let mut responses = Vec::new();
    let id = rsid_core::test_tracing::with_default(subscriber, || {
        let created = fixture.ok(
            METHOD_PUT_CUSTOM_PROVIDER,
            serde_json::json!({
                "name": "Groq",
                "base_url": "https://api.example.invalid/openai/v1",
                "default_model": "llama-test",
                "api_key": {"action": "set", "secret": FAKE_KEY},
            }),
        );
        let id: Uuid = serde_json::from_value(created["id"].clone()).unwrap();
        responses.push(created);
        responses.push(fixture.ok(METHOD_LIST_CUSTOM_PROVIDERS, serde_json::Value::Null));
        responses.push(fixture.ok(METHOD_GET_CUSTOM_PROVIDER, serde_json::json!({"id": id})));
        responses.push(fixture.ok(
            METHOD_SET_CUSTOM_PROVIDER_ROUTE,
            serde_json::json!({"role": "title_model", "id": id}),
        ));
        // A malformed request carrying the key is refused without echoing it.
        let refused = fixture
            .call(
                METHOD_PUT_CUSTOM_PROVIDER,
                serde_json::json!({"name": "x", "api_key": {"action": "set", "secret": FAKE_KEY}, "bogus": 1}),
            )
            .unwrap_err();
        responses.push(serde_json::json!(refused.to_string()));
        id
    });

    // Positive end state: the vault holds the key and the role resolves it.
    assert_eq!(
        fixture.vault.custom_provider_key(id).unwrap().expose(),
        FAKE_KEY
    );
    let list = &responses[1]["providers"][0];
    assert_eq!(list["name"], "Groq");
    assert_eq!(list["api_key"]["state"], "set");
    assert_eq!(
        list["api_key"]["fingerprint"],
        fixture
            .vault
            .custom_provider_key_metadata(id)
            .fingerprint
            .unwrap()
    );
    assert_eq!(responses[3]["api_key_set"], true);
    assert_eq!(
        fixture.runtime_config.title_model_api_key.read().as_deref(),
        Some(FAKE_KEY)
    );
    assert_eq!(
        fixture
            .runtime_config
            .title_model_base_url
            .read()
            .as_deref(),
        Some("https://api.example.invalid/openai/v1")
    );

    // The key file is the vault's own, 0600; the provider rows are clean.
    let key_file = fixture.vault_dir.join("custom-provider-keys.json");
    assert_eq!(
        mentions(&fs::read_to_string(&key_file).unwrap(), FAKE_KEY),
        1
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            fs::metadata(&key_file).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    for response in &responses {
        assert_eq!(mentions(&response.to_string(), FAKE_KEY), 0, "{response}");
    }
    for event in logs.lock().unwrap().iter() {
        assert_eq!(mentions(event, FAKE_KEY), 0, "{event}");
    }
    for (_, value) in fixture
        .store
        .list_daemon_settings_with_prefix("custom_provider")
        .unwrap()
    {
        assert_eq!(mentions(&value, FAKE_KEY), 0, "{value}");
    }
    assert_eq!(
        mentions(&fixture.runtime_config.to_json().to_string(), FAKE_KEY),
        0
    );
}

#[test]
fn deferred_tool_loading_opt_out_persists_reads_back_and_survives_an_edit_that_omits_it_7544() {
    let fixture = Fixture::new();
    let plain = fixture.ok(
        METHOD_PUT_CUSTOM_PROVIDER,
        serde_json::json!({
            "name": "Plain",
            "base_url": "http://127.0.0.1:8081/v1/messages",
            "api_key": {"action": "set", "secret": FAKE_KEY},
        }),
    );
    let plain_id: Uuid = serde_json::from_value(plain["id"].clone()).unwrap();
    assert!(plain.get("disable_deferred_tool_loading").is_none());
    assert!(!custom_providers::disables_deferred_tool_loading(&fixture.store, plain_id).unwrap());

    let flagged = fixture.ok(
        METHOD_PUT_CUSTOM_PROVIDER,
        serde_json::json!({
            "name": "Flagged",
            "base_url": "http://127.0.0.1:8082/v1/messages",
            "api_key": {"action": "set", "secret": FAKE_KEY},
            "disable_deferred_tool_loading": true,
        }),
    );
    let id: Uuid = serde_json::from_value(flagged["id"].clone()).unwrap();
    assert_eq!(flagged["disable_deferred_tool_loading"], true);
    assert!(custom_providers::disables_deferred_tool_loading(&fixture.store, id).unwrap());
    let read = fixture.ok(METHOD_GET_CUSTOM_PROVIDER, serde_json::json!({"id": id}));
    assert_eq!(read["disable_deferred_tool_loading"], true);

    let kept = fixture.ok(
        METHOD_PUT_CUSTOM_PROVIDER,
        serde_json::json!({"id": id, "name": "Flagged 2", "base_url": "http://127.0.0.1:8082/v1/messages"}),
    );
    assert_eq!(kept["disable_deferred_tool_loading"], true);

    let cleared = fixture.ok(
        METHOD_PUT_CUSTOM_PROVIDER,
        serde_json::json!({
            "id": id, "name": "Flagged 2", "base_url": "http://127.0.0.1:8082/v1/messages",
            "disable_deferred_tool_loading": false,
        }),
    );
    assert!(cleared.get("disable_deferred_tool_loading").is_none());
    assert!(!custom_providers::disables_deferred_tool_loading(&fixture.store, id).unwrap());
}

#[test]
fn edit_keeps_or_replaces_the_key_and_delete_tombstones_and_clears_roles() {
    let fixture = Fixture::new();
    let created = fixture.ok(
        METHOD_PUT_CUSTOM_PROVIDER,
        serde_json::json!({
            "name": "Local",
            "base_url": "http://127.0.0.1:8080/v1",
            "api_key": {"action": "set", "secret": FAKE_KEY},
        }),
    );
    let id: Uuid = serde_json::from_value(created["id"].clone()).unwrap();
    let first = fixture.vault.custom_provider_key_metadata(id).fingerprint;

    // Keep (the default) leaves the key; the other fields change.
    let kept = fixture.ok(
        METHOD_PUT_CUSTOM_PROVIDER,
        serde_json::json!({"id": id, "name": "Local 2", "base_url": "http://127.0.0.1:9090/v1"}),
    );
    assert_eq!(kept["name"], "Local 2");
    assert_eq!(kept["api_key"]["state"], "set");
    assert_eq!(
        fixture.vault.custom_provider_key_metadata(id).fingerprint,
        first
    );

    fixture.ok(
        METHOD_SET_CUSTOM_PROVIDER_ROUTE,
        serde_json::json!({"role": "dream_model", "id": id}),
    );
    // A rotated key reaches the role without a new route call.
    fixture.ok(
        METHOD_PUT_CUSTOM_PROVIDER,
        serde_json::json!({
            "id": id, "name": "Local 2", "base_url": "http://127.0.0.1:9090/v1",
            "api_key": {"action": "set", "secret": FAKE_KEY_ROTATED},
        }),
    );
    assert_eq!(
        fixture.runtime_config.dream_model_api_key.read().as_deref(),
        Some(FAKE_KEY_ROTATED)
    );
    assert_eq!(
        fixture
            .runtime_config
            .dream_model_base_url
            .read()
            .as_deref(),
        Some("http://127.0.0.1:9090/v1")
    );

    // The route read shows the stored assignment (name and key metadata
    // only) for every role, in role order; a rotated key shows the new
    // fingerprint and never the key.
    let routes = fixture.ok(METHOD_LIST_CUSTOM_PROVIDER_ROUTES, serde_json::Value::Null);
    let roles: Vec<_> = routes["routes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|route| route["role"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        roles,
        [
            "title_model",
            "memory_model_fallback",
            "dream_model",
            "prompt_compile_model",
            "session_summary_model",
            "stall_classifier_model"
        ]
    );
    assert_eq!(routes["routes"][2]["id"], serde_json::json!(id));
    assert_eq!(routes["routes"][2]["name"], "Local 2");
    assert_eq!(routes["routes"][2]["api_key"]["state"], "set");
    assert_eq!(
        routes["routes"][2]["api_key"]["fingerprint"],
        serde_json::json!(fixture.vault.custom_provider_key_metadata(id).fingerprint)
    );
    assert_eq!(routes["routes"][0]["id"], serde_json::Value::Null);
    assert_eq!(routes["routes"][0]["api_key"], serde_json::Value::Null);
    let text = routes.to_string();
    assert!(!text.contains(FAKE_KEY) && !text.contains(FAKE_KEY_ROTATED));

    let deleted = fixture.ok(METHOD_DELETE_CUSTOM_PROVIDER, serde_json::json!({"id": id}));
    assert_eq!(deleted["deleted"], true);
    assert_eq!(
        deleted["cleared_routes"],
        serde_json::json!(["dream_model"])
    );
    assert_eq!(
        fixture.vault.custom_provider_key_metadata(id).state,
        CustomProviderKeyState::Absent
    );
    assert_eq!(*fixture.runtime_config.dream_model_api_key.read(), None);
    let list = fixture.ok(METHOD_LIST_CUSTOM_PROVIDERS, serde_json::Value::Null);
    assert_eq!(list["providers"], serde_json::json!([]));
    let routes = fixture.ok(METHOD_LIST_CUSTOM_PROVIDER_ROUTES, serde_json::Value::Null);
    assert!(
        routes["routes"]
            .as_array()
            .unwrap()
            .iter()
            .all(|route| route["id"].is_null())
    );
    // The row is tombstoned, not removed.
    let row = fixture
        .store
        .get_daemon_setting(&format!("custom_provider.{id}"))
        .unwrap()
        .unwrap();
    assert!(row.contains("deleted_at"), "{row}");
    assert!(
        fixture
            .call(METHOD_GET_CUSTOM_PROVIDER, serde_json::json!({"id": id}))
            .is_err()
    );
}

#[test]
fn provider_fields_are_validated_and_urls_may_not_carry_credentials() {
    let fixture = Fixture::new();
    for (name, base_url) in [
        ("", "https://example.invalid/v1"),
        ("ok", ""),
        ("ok", "ftp://example.invalid"),
        ("ok", "https://user:pass@example.invalid/v1"),
        ("bad\nname", "https://example.invalid/v1"),
    ] {
        let error = fixture
            .call(
                METHOD_PUT_CUSTOM_PROVIDER,
                serde_json::json!({"name": name, "base_url": base_url}),
            )
            .unwrap_err();
        assert!(
            matches!(error, DaemonError::InvalidParam(_)),
            "{name} {base_url}: {error}"
        );
    }
    let error = fixture
        .call(
            METHOD_PUT_CUSTOM_PROVIDER,
            serde_json::json!({"name": "a", "base_url": "https://example.invalid", "api_key": {"action": "set", "secret": "has space"}}),
        )
        .unwrap_err();
    assert!(error.to_string().contains("whitespace"), "{error}");
    assert_eq!(
        fixture.ok(METHOD_LIST_CUSTOM_PROVIDERS, serde_json::Value::Null)["providers"],
        serde_json::json!([])
    );
}

#[test]
fn saved_endpoint_credentials_are_refused_before_create_or_update() {
    let fixture = Fixture::new();
    let clean = "https://example.invalid:8443/team/v1/";
    let created = fixture.ok(
        METHOD_PUT_CUSTOM_PROVIDER,
        serde_json::json!({"name": "Clean", "base_url": clean}),
    );
    let id: Uuid = serde_json::from_value(created["id"].clone()).unwrap();
    assert_eq!(created["base_url"], clean);
    let before = fixture
        .store
        .list_daemon_settings_with_prefix("custom_provider")
        .unwrap();
    let logs = Arc::new(std::sync::Mutex::new(Vec::new()));
    let subscriber = tracing_subscriber::registry().with(LogLayer {
        events: Arc::clone(&logs),
    });
    rsid_core::test_tracing::with_default(subscriber, || {
        for url in credential_endpoint_fixtures() {
            for target in [None, Some(id)] {
                let error = fixture
                    .call(
                        METHOD_PUT_CUSTOM_PROVIDER,
                        serde_json::json!({"id": target, "name": "Refused", "base_url": url,
                        "api_key": {"action": "set", "secret": FAKE_KEY}}),
                    )
                    .unwrap_err();
                assert_endpoint_credentials_refused(error);
            }
        }
    });
    assert_eq!(
        fixture
            .store
            .list_daemon_settings_with_prefix("custom_provider")
            .unwrap(),
        before
    );
    assert_eq!(
        fixture.vault.custom_provider_key_metadata(id).state,
        CustomProviderKeyState::Absent
    );
    assert_eq!(
        fixture.ok(METHOD_GET_CUSTOM_PROVIDER, serde_json::json!({"id": id}))["base_url"],
        clean
    );
    assert_eq!(
        fixture.ok(METHOD_LIST_CUSTOM_PROVIDERS, serde_json::Value::Null)["providers"][0]["base_url"],
        clean
    );
    for event in logs.lock().unwrap().iter() {
        assert_eq!(mentions(event, "fixture-secret"), 0);
    }
}

fn credential_endpoint_fixtures() -> [&'static str; 3] {
    [
        "https://example.invalid/fixture-secret-path/v1?api_key=fixture-secret-query",
        "https://example.invalid/fixture-secret-path/v1#fixture-secret-fragment",
        "https://fixture-secret-user:fixture-secret-password@example.invalid/fixture-secret-path/v1",
    ]
}

fn assert_endpoint_credentials_refused(error: DaemonError) {
    assert!(matches!(error, DaemonError::InvalidParam(_)));
    assert_eq!(
        error.to_string(),
        "Invalid parameter: custom_provider_base_url_credentials_unsupported: base_url must not contain userinfo, query or fragment; set the key as api_key"
    );
}

#[test]
fn legacy_credential_endpoints_are_unusable_without_breaking_startup_or_repair() {
    use rsi_common::operator_config::CustomProviderRole;
    for url in credential_endpoint_fixtures() {
        let fixture = Fixture::new();
        let clean = "https://example.invalid:8443/team/v1/";
        let created = fixture.ok(
            METHOD_PUT_CUSTOM_PROVIDER,
            serde_json::json!({"name": "Repairable", "base_url": clean,
                "api_key": {"action": "set", "secret": FAKE_KEY}}),
        );
        let id: Uuid = serde_json::from_value(created["id"].clone()).unwrap();
        let healthy = fixture.ok(
            METHOD_PUT_CUSTOM_PROVIDER,
            serde_json::json!({"name": "Healthy", "base_url": clean}),
        );
        fixture.ok(
            METHOD_SET_CUSTOM_PROVIDER_ROUTE,
            serde_json::json!({"role": "title_model", "id": id}),
        );
        fixture.ok(
            METHOD_SET_CUSTOM_PROVIDER_ROUTE,
            serde_json::json!({"role": "dream_model", "id": healthy["id"]}),
        );
        let mut row = fixture
            .store
            .get_custom_provider_record(id)
            .unwrap()
            .unwrap();
        row.base_url = url.into();
        fixture.store.set_custom_provider_record(&row).unwrap();
        // Emulate a pre-upgrade role setting copied from the legacy row.
        fixture
            .runtime_config
            .update_field("title_model_base_url", &serde_json::json!(url))
            .unwrap();
        fixture
            .store
            .set_daemon_setting("title_model_base_url", &serde_json::json!(url).to_string())
            .unwrap();
        for (method, params) in [
            (METHOD_GET_CUSTOM_PROVIDER, serde_json::json!({"id": id})),
            (METHOD_LIST_CUSTOM_PROVIDERS, serde_json::Value::Null),
            (
                METHOD_SET_CUSTOM_PROVIDER_ROUTE,
                serde_json::json!({"role": "dream_model", "id": id}),
            ),
        ] {
            assert_endpoint_credentials_refused(fixture.call(method, params).unwrap_err());
        }
        assert_endpoint_credentials_refused(
            custom_providers::resolve_for_request(&fixture.store, &fixture.vault, id).unwrap_err(),
        );
        let logs = Arc::new(std::sync::Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::registry().with(LogLayer {
            events: Arc::clone(&logs),
        });
        let applied = rsid_core::test_tracing::with_default(subscriber, || {
            custom_providers::reapply_all_routes(
                &fixture.store,
                &fixture.vault,
                &fixture.runtime_config,
            )
            .unwrap()
        });
        assert_eq!(applied, 2);
        assert_eq!(*fixture.runtime_config.title_model_base_url.read(), None);
        assert_eq!(*fixture.runtime_config.title_model_api_key.read(), None);
        assert_eq!(
            fixture
                .store
                .get_daemon_setting("title_model_base_url")
                .unwrap()
                .as_deref(),
            Some("null")
        );
        assert_eq!(
            fixture
                .runtime_config
                .dream_model_base_url
                .read()
                .as_deref(),
            Some(clean)
        );
        assert_eq!(
            fixture
                .store
                .get_custom_provider_route(CustomProviderRole::DreamModel)
                .unwrap(),
            Some(serde_json::from_value(healthy["id"].clone()).unwrap())
        );
        let events = logs.lock().unwrap();
        assert!(
            events
                .iter()
                .any(|event| event.contains("custom_provider_base_url_credentials_unsupported"))
        );
        for event in events.iter() {
            assert_eq!(mentions(event, "fixture-secret"), 0);
        }
        // Retain the original row and key so a clean edit restores the route.
        assert_eq!(
            fixture
                .store
                .get_custom_provider_record(id)
                .unwrap()
                .unwrap(),
            row
        );
        fixture.ok(
            METHOD_PUT_CUSTOM_PROVIDER,
            serde_json::json!({"id": id, "name": "Repaired", "base_url": clean}),
        );
        assert_eq!(
            fixture
                .runtime_config
                .title_model_base_url
                .read()
                .as_deref(),
            Some(clean)
        );
        assert_eq!(
            fixture.runtime_config.title_model_api_key.read().as_deref(),
            Some(FAKE_KEY)
        );
    }
}

#[test]
fn hooks_put_is_atomic_preserves_other_keys_and_refuses_a_stale_revision() {
    let fixture = Fixture::new();
    let absent = fixture.ok(METHOD_LIST_CLAUDE_HOOKS, serde_json::Value::Null);
    assert_eq!(absent["exists"], false);
    assert_eq!(absent["revision"], CLAUDE_HOOKS_ABSENT_REVISION);

    let settings = &fixture.paths.claude_settings;
    fs::create_dir_all(settings.parent().unwrap()).unwrap();
    fs::write(
        settings,
        r#"{"env": {"FOO": "1"}, "permissions": {"allow": ["Bash"]}, "hooks": {"Stop": [{"hooks": [{"type": "command", "command": "echo stop"}]}]}}"#,
    )
    .unwrap();
    let listed = fixture.ok(METHOD_LIST_CLAUDE_HOOKS, serde_json::Value::Null);
    assert_eq!(listed["exists"], true);
    assert_eq!(
        listed["hooks"]["Stop"][0]["hooks"][0]["command"],
        "echo stop"
    );
    let revision = listed["revision"].as_str().unwrap().to_owned();

    // A stale revision is refused with the current one.
    let stale = fixture
        .call(
            METHOD_PUT_CLAUDE_HOOKS,
            serde_json::json!({"expected_revision": CLAUDE_HOOKS_ABSENT_REVISION, "hooks": {}}),
        )
        .unwrap_err();
    let DaemonError::StructuredRpc { message, data, .. } = stale else {
        panic!("expected a typed conflict, got {stale}");
    };
    assert!(message.starts_with(CLAUDE_HOOKS_CONFLICT), "{message}");
    assert_eq!(data["current_revision"], revision.as_str());

    let put = fixture.ok(
        METHOD_PUT_CLAUDE_HOOKS,
        serde_json::json!({
            "expected_revision": revision,
            "hooks": {
                "PreToolUse": [{"matcher": "Bash", "hooks": [{"type": "command", "command": "guard.sh", "timeout": 30}]}],
                "FutureEvent": [{"hooks": [{"type": "command", "command": "later.sh"}]}]
            }
        }),
    );
    assert_ne!(put["revision"], revision.as_str());
    let written: serde_json::Value = serde_json::from_slice(&fs::read(settings).unwrap()).unwrap();
    assert_eq!(written["env"]["FOO"], "1");
    assert_eq!(written["permissions"]["allow"][0], "Bash");
    assert_eq!(written["hooks"]["PreToolUse"][0]["matcher"], "Bash");
    assert_eq!(written["hooks"]["PreToolUse"][0]["hooks"][0]["timeout"], 30);
    assert_eq!(
        written["hooks"]["FutureEvent"][0]["hooks"][0]["command"],
        "later.sh"
    );
    assert!(written["hooks"].get("Stop").is_none());
    // No temporary file is left beside it.
    let siblings: Vec<_> = fs::read_dir(settings.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(siblings, [std::ffi::OsString::from("settings.json")]);

    // Invalid hooks are refused before any write.
    let invalid = fixture
        .call(
            METHOD_PUT_CLAUDE_HOOKS,
            serde_json::json!({
                "expected_revision": put["revision"],
                "hooks": {"Stop": [{"hooks": [{"type": "command", "command": " "}]}]}
            }),
        )
        .unwrap_err();
    assert!(matches!(invalid, DaemonError::InvalidParam(_)), "{invalid}");
}

#[test]
fn hooks_delete_removes_only_the_hooks_key_and_honours_the_revision() {
    let fixture = Fixture::new();
    // Nothing to delete: an absent file stays absent.
    let absent = fixture.ok(
        METHOD_DELETE_CLAUDE_HOOKS,
        serde_json::json!({"expected_revision": CLAUDE_HOOKS_ABSENT_REVISION}),
    );
    assert_eq!(absent["exists"], false);
    assert!(!fixture.paths.claude_settings.exists());

    let settings = &fixture.paths.claude_settings;
    fs::create_dir_all(settings.parent().unwrap()).unwrap();
    fs::write(
        settings,
        r#"{"env": {"FOO": "1"}, "hooks": {"Stop": [{"hooks": [{"type": "command", "command": "echo stop"}]}]}}"#,
    )
    .unwrap();
    let revision = fixture.ok(METHOD_LIST_CLAUDE_HOOKS, serde_json::Value::Null)["revision"]
        .as_str()
        .unwrap()
        .to_owned();

    // A stale revision is refused with the current one and changes nothing.
    let stale = fixture
        .call(
            METHOD_DELETE_CLAUDE_HOOKS,
            serde_json::json!({"expected_revision": CLAUDE_HOOKS_ABSENT_REVISION}),
        )
        .unwrap_err();
    let DaemonError::StructuredRpc { message, data, .. } = stale else {
        panic!("expected a typed conflict, got {stale}");
    };
    assert!(message.starts_with(CLAUDE_HOOKS_CONFLICT), "{message}");
    assert_eq!(data["current_revision"], revision.as_str());
    let before: serde_json::Value = serde_json::from_slice(&fs::read(settings).unwrap()).unwrap();
    assert_eq!(
        before["hooks"]["Stop"][0]["hooks"][0]["command"],
        "echo stop"
    );

    let deleted = fixture.ok(
        METHOD_DELETE_CLAUDE_HOOKS,
        serde_json::json!({"expected_revision": revision}),
    );
    assert_eq!(deleted["exists"], true);
    assert_eq!(deleted["hooks"], serde_json::json!({}));
    let written: serde_json::Value = serde_json::from_slice(&fs::read(settings).unwrap()).unwrap();
    assert!(written.get("hooks").is_none(), "{written}");
    assert_eq!(written["env"]["FOO"], "1");

    // Idempotent with the fresh revision.
    let again = fixture.ok(
        METHOD_DELETE_CLAUDE_HOOKS,
        serde_json::json!({"expected_revision": deleted["revision"]}),
    );
    assert_eq!(again["hooks"], serde_json::json!({}));
}

#[test]
fn tokened_callers_are_refused_before_parsing_for_every_method() {
    let fixture = Fixture::new();
    for method in rsi_common::operator_config::OPERATOR_METHODS {
        let error = handle(
            &OperatorConfigContext {
                store: &fixture.store,
                vault: &fixture.vault,
                runtime_config: &fixture.runtime_config,
                paths: &fixture.paths,
            },
            method,
            true,
            &serde_json::json!({"api_key": {"action": "set", "secret": FAKE_KEY}}),
        )
        .unwrap_err();
        let text = error.to_string();
        assert!(
            text.contains("not available to session-attributed callers"),
            "{method}: {text}"
        );
        assert_eq!(mentions(&text, FAKE_KEY), 0);
    }
    assert!(!fixture.paths.claude_settings.exists());
}
