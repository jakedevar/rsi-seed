//! The model picker and session history through the production daemon's socket.
mod support;

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};

use rsi_common::claude_catalog::CLAUDE_MODEL_MENU;
use rsi_common::model_control::ModelControlStatusReport;
use rsi_common::model_utils::{DiscoveredModels, ModelAvailability};
use rsi_common::provider_profile::{self, AWS_ONLY_MODELS, ProviderProfile};
use rsi_common::rpc::{INVALID_PARAMS, METHOD_NOT_FOUND};
use rsi_common::types::{ModelSegment, Session, SessionProvider, SessionStatus};
use rsid_store::store::Store;
use rsid_store_dag::prelude::MetricsStore;
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use support::{Client, Instance, scratch};
use uuid::Uuid;

type Menu = Vec<(String, String)>;

fn menu(entries: &[(&str, &str)]) -> Menu {
    entries
        .iter()
        .map(|&(id, name)| (id.to_owned(), name.to_owned()))
        .collect()
}

// Exercise both client decoders on the same configuration.
fn discover(client: &mut Client, provider: SessionProvider) -> DiscoveredModels {
    let legacy: Menu = client.read("DiscoverModels", json!({"provider": provider}));
    let caps: DiscoveredModels = client.read(
        "DiscoverModels",
        json!({"provider": provider, "include_capabilities": true}),
    );
    assert_eq!(legacy, caps.models, "{provider:?}");
    assert_eq!(caps.picker_models(), legacy);
    assert!(!caps.degraded);
    assert!(caps.effort_capabilities.is_empty());
    assert!(caps.fetched_at.is_none());
    caps
}

/// Include directory timestamps (even a removed temporary file matters), file
/// contents and modification times, including the database and its WAL.
fn snapshot(one: &Instance) -> BTreeMap<PathBuf, (SystemTime, Vec<u8>)> {
    let mut files = BTreeMap::new();
    let mut pending = vec![
        one.home.clone(),
        one.user_home.clone(),
        one.work.clone(),
        one.bin.clone(),
    ];
    while let Some(path) = pending.pop() {
        let meta = fs::symlink_metadata(&path).unwrap();
        if meta.is_dir() {
            pending.extend(
                fs::read_dir(&path)
                    .unwrap()
                    .map(|entry| entry.unwrap().path()),
            );
        }
        let bytes = if meta.is_file() {
            fs::read(&path).unwrap()
        } else {
            Vec::new()
        };
        files.insert(path, (meta.modified().unwrap(), bytes));
    }
    files
}

#[test]
fn discovery_reads_bundled_catalogs_without_writes_or_processes() {
    let tmp = scratch();
    let mut one = Instance::start(tmp.path(), "discovery");
    // Every CLI name resolves to a receipt-writing stand-in, including probes.
    for name in ["codex", "agy", "antigravity", "antigravity-cli"] {
        fs::hard_link(one.bin.join("claude"), one.bin.join(name)).unwrap();
    }
    for file in [
        ".claude.json",
        ".claude/.credentials.json",
        ".codex/config.toml",
        ".gemini/settings.json",
    ] {
        let path = one.user_home.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"{}").unwrap();
    }
    let mut client = one.client();
    let db =
        Connection::open_with_flags(one.home.join("seed.db"), OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    let version = || {
        db.query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0))
            .unwrap()
    };
    let initial_version = version();
    let before = snapshot(&one);

    for params in [
        Value::Null,
        json!({}),
        json!({"include_capabilities": false}),
        json!({"include_capabilities": null}),
    ] {
        let default: Menu = client.read("DiscoverModels", params);
        assert_eq!(default, menu(CLAUDE_MODEL_MENU));
    }
    for (provider, expected) in [
        (SessionProvider::Claude, menu(CLAUDE_MODEL_MENU)),
        (
            SessionProvider::Codex,
            rsid_providers::codex::codex_fallback_models(),
        ),
        (
            SessionProvider::Antigravity,
            rsid_providers::agy::fallback_models(),
        ),
    ] {
        let caps = discover(&mut client, provider);
        assert!(!expected.is_empty());
        assert_eq!(caps.models, expected);
        assert_eq!(caps.source.as_deref(), Some("bundled"));
        assert!(caps.unavailable.is_empty());
    }
    for provider in [
        SessionProvider::CodexAppServer,
        SessionProvider::Local,
        SessionProvider::Pioneer,
        SessionProvider::OpenRouter,
        SessionProvider::Bedrock,
    ] {
        let caps = discover(&mut client, provider);
        assert!(caps.models.is_empty(), "{provider:?}");
        assert!(caps.source.is_none());
        assert!(caps.unavailable.is_empty());
    }
    // #9667: with no key the Harness menu is named, unavailable, with the launch's own refusal.
    let harness = discover(&mut client, SessionProvider::Harness);
    assert!(harness.models.is_empty());
    assert_eq!(harness.source.as_deref(), Some("bundled"));
    assert_eq!(
        harness.unavailable,
        unavailable(&rsid_providers::harness_loop::approved_models(), |_| {
            "harness_credential_missing: no OpenRouter API key is configured, \
             use seed key set openrouter or press F8 in Seed"
                .to_string()
        })
    );
    for params in [
        json!({"provider":"Unknown"}),
        json!({"include_capabilities":"yes"}),
        json!(["Claude", true]),
    ] {
        assert_eq!(
            client.call("DiscoverModels", params).unwrap_err().code,
            INVALID_PARAMS
        );
    }

    let after = snapshot(&one);
    assert!(!one.bin.join("calls").exists(), "provider CLI ran");
    assert_eq!(
        before.keys().collect::<Vec<_>>(),
        after.keys().collect::<Vec<_>>()
    );
    for (path, state) in &before {
        assert!(after.get(path) == Some(state), "discovery changed {path:?}");
    }
    assert_eq!(
        version(),
        initial_version,
        "database commit during discovery"
    );
    drop(db);
    let sessions: Vec<Session> = client.read("ListSessions", Value::Null);
    assert!(sessions.is_empty());
    let status: ModelControlStatusReport = client.read("GetModelControlStatus", json!({}));
    assert!(status.recent_invocations.is_empty() && status.active_invocations.is_empty());
    assert!(one.stop().success());
}

fn set(client: &mut Client, field: &str, value: Value) {
    client
        .call("UpdateDaemonConfig", json!({"field":field, "value":value}))
        .unwrap();
}

const HAIKU: &str = "claude-haiku-4-5-20251001";

fn launch_params(one: &Instance, model: &str) -> Value {
    json!({
        "query": "model test",
        "working_dir": one.work,
        "provider": "Claude",
        "model": model,
        "tags": ["seed-test"],
    })
}

// Report exactly the model passed by the launcher and one completed turn.
// The isolated test daemon uses its plain work directory so the stand-in can
// record its argument outside the conversation.
fn turn(one: &Instance, client: &mut Client, model: &str) -> Uuid {
    one.install_provider(r#"#!/bin/sh
for arg in "$@"; do
  case "$arg" in --model=*) model="${arg#--model=}";; esac
done
printf '%s\n' "$model" >> "$(dirname "$0")/calls"
printf '{"type":"system","subtype":"init","session_id":"native-test","model":"%s","claude_code_version":"0.0.0-fake"}\n' "$model"
printf '%s\n' '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"test reply"}]}}'
printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"duration_ms":7,"num_turns":1,"total_cost_usd":0.01,"result":"test reply","session_id":"native-test"}'
"#);
    let result = client
        .call("LaunchSession", launch_params(one, model))
        .expect("launch listed model");
    let id: Uuid = serde_json::from_value(result["session_id"].clone()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let row: Session = client.read("GetSession", json!({"session_id":id}));
        if row.status.is_terminal() {
            assert_eq!(row.status, SessionStatus::Completed, "{row:?}");
            assert_eq!(row.model.as_deref(), Some(model));
            assert_eq!(row.num_turns, Some(1));
            break;
        }
        assert!(Instant::now() < deadline, "{row:?}");
        std::thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(
        fs::read_to_string(one.bin.join("calls")).unwrap(),
        format!("{model}\n")
    );
    id
}

fn unavailable(catalog: &Menu, reason: impl Fn(&str) -> String) -> Vec<ModelAvailability> {
    catalog
        .iter()
        .map(|(id, _)| ModelAvailability {
            model: id.clone(),
            available: false,
            reason: reason(id),
        })
        .collect()
}

#[test]
fn discovery_unlaunchable_options() {
    let tmp = scratch();
    let mut one = Instance::start(tmp.path(), "filter");
    let mut client = one.client();
    set(&mut client, "worker_fs_isolation", json!("off"));
    let claude = SessionProvider::Claude;
    let full = menu(CLAUDE_MODEL_MENU);
    let allow = [HAIKU.to_owned()];
    set(&mut client, "launch_model_allowlist", json!(allow));
    let caps = discover(&mut client, claude);
    let (kept, blocked): (Menu, Menu) = full.iter().cloned().partition(|(id, _)| id == HAIKU);
    assert_eq!(caps.models, kept);
    assert_eq!(caps.models.len(), 1);
    assert_eq!(
        caps.unavailable,
        unavailable(&blocked, |id| {
            rsi_common::launch_allowlist::launch_model_refusal(&allow, Some(id))
        })
    );

    let denied = &caps.unavailable[0];
    let refusal = client
        .call("LaunchSession", launch_params(&one, &denied.model))
        .unwrap_err();
    assert!(refusal.message.contains(&denied.reason), "{refusal:?}");
    assert!(!one.bin.join("calls").exists());
    turn(&one, &mut client, &caps.models[0].0);

    // The switch takes precedence over the still-active allow-list.
    set(&mut client, "provider_launch.claude", json!(false));
    let off = discover(&mut client, claude);
    assert!(off.models.is_empty());
    assert_eq!(
        off.unavailable,
        unavailable(&full, |_| rsi_common::provider_launch_switch::refusal(
            claude
        ))
    );
    let refusal = client
        .call("LaunchSession", launch_params(&one, HAIKU))
        .unwrap_err();
    assert!(
        refusal
            .message
            .contains(&rsi_common::provider_launch_switch::refusal(claude)),
        "{refusal:?}"
    );
    assert_eq!(
        fs::read_to_string(one.bin.join("calls")).unwrap(),
        format!("{HAIKU}\n")
    );
    set(&mut client, "provider_launch.claude", json!(true));
    set(&mut client, "launch_model_allowlist", json!([]));
    set(&mut client, "provider_profile", json!("aws_only"));
    let restricted = discover(&mut client, claude);
    assert_eq!(restricted.models, menu(AWS_ONLY_MODELS));
    assert!(restricted.unavailable.is_empty());
    for (provider, catalog) in [
        (
            SessionProvider::Codex,
            rsid_providers::codex::codex_fallback_models(),
        ),
        (
            SessionProvider::Antigravity,
            rsid_providers::agy::fallback_models(),
        ),
        (
            SessionProvider::Harness,
            rsid_providers::harness_loop::approved_models(),
        ),
    ] {
        let caps = discover(&mut client, provider);
        assert!(caps.models.is_empty());
        assert_eq!(
            caps.unavailable,
            unavailable(&catalog, |id| {
                provider_profile::launch_refusal(ProviderProfile::AwsOnly, provider, Some(id))
            })
        );
    }
    set(&mut client, "provider_profile", json!("all"));
    assert_eq!(discover(&mut client, claude).models, full);
    assert!(one.stop().success());
}

fn segments(client: &mut Client, session_id: Uuid) -> Vec<ModelSegment> {
    client.read("GetModelSegments", json!({"session_id":session_id}))
}

#[test]
fn model_segments_do_not_infer_history_from_a_launch() {
    let tmp = scratch();
    let mut one = Instance::start(tmp.path(), "empty");
    let mut client = one.client();
    for params in [
        Value::Null,
        json!({}),
        json!({"session_id":"bad"}),
        json!([Uuid::new_v4()]),
    ] {
        assert_eq!(
            client.call("GetModelSegments", params).unwrap_err().code,
            INVALID_PARAMS
        );
    }
    // Outside a repository the default fence refuses the launch after the
    // session is inserted, before any provider turn can begin.
    let refused = client
        .call("LaunchSession", launch_params(&one, HAIKU))
        .unwrap_err();
    assert!(
        refused.message.contains("worker_fs_isolation_"),
        "{refused:?}"
    );
    let rows: Vec<Session> = client.read("ListSessions", Value::Null);
    assert_eq!(rows.len(), 1);
    let unstarted = &rows[0];
    assert_eq!(unstarted.status, SessionStatus::Failed);
    assert_eq!(unstarted.num_turns, None);
    assert!(!one.bin.join("calls").exists());
    assert!(segments(&mut client, unstarted.id).is_empty());

    set(&mut client, "worker_fs_isolation", json!("off"));
    let completed = turn(&one, &mut client, HAIKU);
    assert_ne!(completed, unstarted.id);
    // On this line launch records the model on the session only.
    assert!(segments(&mut client, completed).is_empty());
    assert!(segments(&mut client, Uuid::new_v4()).is_empty());
    assert!(one.stop().success());
}

#[test]
fn model_segments_return_only_the_requested_sessions_ordered_rows() {
    use rsid_providers::claude::LaunchConfig;
    use rsid_providers::starting_session::build_starting_session;

    let tmp = scratch();
    let mut one = Instance::start(tmp.path(), "history");
    assert!(one.stop().success());
    let id = Uuid::new_v4();
    let other = Uuid::new_v4();
    // No switch RPC is served yet. Populate only this stopped scratch store.
    let expected = {
        let store = Store::open(&one.home.join("seed.db")).unwrap();
        for session_id in [id, other] {
            let mut row = build_starting_session(
                &LaunchConfig::for_query("selection history"),
                session_id,
                SessionProvider::Claude,
                &one.work,
                None,
                Default::default(),
                None,
                0,
                None,
                None,
                None,
            );
            row.status = SessionStatus::Completed;
            store.insert_session(&row).unwrap();
        }
        store.create_model_segment(id, HAIKU, 0).unwrap();
        store
            .create_model_segment(other, "claude-opus-5-5", 0)
            .unwrap();
        store
            .create_model_segment(id, "claude-sonnet-5", 7)
            .unwrap();
        store.load_model_segments(id).unwrap()
    };
    one.spawn();
    let mut client = one.client();
    let actual = segments(&mut client, id);
    assert_eq!(actual, expected);
    assert_eq!(actual.len(), 2);
    assert!(actual.iter().all(|s| s.session_id == id));
    assert_eq!(actual[0].model_id, HAIKU);
    assert_eq!(
        (actual[0].from_sequence, actual[0].to_sequence),
        (0, Some(6))
    );
    assert_eq!(actual[1].model_id, "claude-sonnet-5");
    assert_eq!((actual[1].from_sequence, actual[1].to_sequence), (7, None));
    let separate = segments(&mut client, other);
    assert_eq!(separate.len(), 1);
    assert_eq!(separate[0].session_id, other);
    assert_eq!(separate[0].model_id, "claude-opus-5-5");
    assert!(segments(&mut client, Uuid::new_v4()).is_empty());
    assert!(one.stop().success());
}

fn assert_roles(client: &mut Client, expected: &Value) {
    let config: Value = client.read("GetDaemonConfig", json!({}));
    assert!(config["setting_provenance"].is_object());
    for (key, value) in expected.as_object().unwrap() {
        assert_eq!(config.get(key), Some(value), "role field {key}");
    }
}

#[test]
fn model_roles_persist_via_config_and_later_methods_stay_unserved() {
    let tmp = scratch();
    let mut one = Instance::start(tmp.path(), "roles");
    let mut client = one.client();
    let mut roles = json!({
        "title_model_local": HAIKU,
        "title_model_provider": "Claude",
        "title_model_base_url": "http://localhost:11434/v1",
        "title_model_fallback": "claude-sonnet-5",
        "prompt_compile_model_local": "gemma4:12b",
        "prompt_compile_model_provider": "Local",
        "prompt_compile_model_base_url": "http://127.0.0.1:11434/v1",
        "memory_model_local": "gemma4:e4b",
        "memory_model_fallback": "claude-sonnet-5",
        "memory_model_fallback_provider": "Claude",
        "memory_model_fallback_base_url": null,
        "dream_model": "gpt-6-astra",
        "dream_model_provider": "Codex",
        "dream_model_base_url": null,
        "stall_classifier_model": "gemini-4-neon-low",
        "stall_classifier_model_provider": "Antigravity",
        "stall_classifier_model_base_url": null,
        "session_summary_model": "claude-sonnet-5",
        "session_summary_model_provider": "Claude",
        "session_summary_model_base_url": null,
    });
    let initial: Value = client.read("GetDaemonConfig", json!({}));
    let mut updates = Vec::new();
    for (field, value) in roles.as_object().unwrap() {
        assert!(initial.get(field).is_some(), "missing role field {field}");
        updates.push(json!({"field":field, "value":value}));
    }
    client
        .call("UpdateDaemonConfig", json!({"updates":updates}))
        .unwrap();
    assert_roles(&mut client, &roles);

    let old_root = ["/srv/", "rsi", "-build"].concat();
    for (field, value) in [
        ("title_model_provider", "NotAProvider".to_owned()),
        ("stall_classifier_model", "   ".to_owned()),
        ("title_model_base_url", format!("file://{old_root}/v1")),
    ] {
        let error = client
            .call("UpdateDaemonConfig", json!({"field":field, "value":value}))
            .unwrap_err();
        assert_eq!(error.code, INVALID_PARAMS, "{field}: {error:?}");
    }
    assert_roles(&mut client, &roles);
    for (field, value) in [
        ("title_model_base_url", Value::Null),
        ("session_summary_model", json!("")),
    ] {
        set(&mut client, field, value.clone());
        roles[field] = value;
    }
    assert_roles(&mut client, &roles);
    assert!(one.stop().success());
    one.spawn();
    let mut client = one.client();
    assert_roles(&mut client, &roles);
    for method in [
        "GetSessionModelSwitchOptions",
        "QueueSessionModelUpdate",
        "CancelModelInvocation",
        "SetCustomProviderRoute",
        "ListCustomProviderRoutes",
        "ListCustomProviders",
        "GetCustomProvider",
        "PutCustomProvider",
        "DeleteCustomProvider",
    ] {
        let error = client.call(method, json!({})).unwrap_err();
        assert_eq!(error.code, METHOD_NOT_FOUND, "{method}: {error:?}");
    }
    assert!(one.stop().success());
}

#[test]
fn discovery_uses_one_configuration_during_batch_updates() {
    let tmp = scratch();
    let mut one = Instance::start(tmp.path(), "config");
    let mut reader = one.client();
    let mut writer = one.client();
    // These menus are disjoint. Either half of one batch mixed with the
    // other would leave no selectable model or supply the wrong refusals.
    let update = |client: &mut Client, profile: &str, id: &str| {
        client
            .call(
                "UpdateDaemonConfig",
                json!({"updates":[
                    {"field":"provider_profile","value":profile},
                    {"field":"launch_model_allowlist","value":[id]},
                ]}),
            )
            .unwrap();
    };
    let read = |client: &mut Client| {
        client
            .call("DiscoverModels", json!({"include_capabilities":true}))
            .unwrap()
    };
    let aws = provider_profile::AWS_ONLY_DEFAULT_MODEL;
    update(&mut writer, "all", HAIKU);
    let normal = read(&mut reader);
    assert_eq!(normal["models"][0][0], HAIKU);
    update(&mut writer, "aws_only", aws);
    let restricted = read(&mut reader);
    assert_eq!(restricted["models"][0][0], aws);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            for _ in 0..8 {
                update(&mut writer, "all", HAIKU);
                update(&mut writer, "aws_only", aws);
            }
        });
        for _ in 0..32 {
            let answer = read(&mut reader);
            assert!(
                answer == normal || answer == restricted,
                "mixed menu: {answer}"
            );
        }
    });
    assert_eq!(read(&mut reader), restricted);
    assert!(one.stop().success());
}

// A turn stays open until the test reads its live admission. Settlement can
// fill an omitted effort, so looking at the completed record alone is weaker.
// Record argv in the fenced checkout, never beside the provider executable.
const CHOICE_PROVIDER: &str = r#"#!/bin/sh
set -eu
case "${1:-}" in
  --help) echo '--output-format --input-format --dangerously-skip-permissions --print-timeout --model --effort --conversation'; exit;;
  --version) echo 'codex-cli 0.1.0'; exit;;
esac
model=unnamed
for arg in "$@"; do
  case "$arg" in --model=*) model="${arg#--model=}";; esac
done
printf '%s\n' "$@" > turn.argv
n=0
while [ ! -f release-turn ]; do
  n=$((n + 1))
  [ "$n" -lt 600 ] || exit 1
  sleep 0.05
done
case "$0" in
  */agy)
    IFS= read -r prompt
    printf '{"event":"init","conversation_id":"agy-test","init":{"model":"%s"}}\n' "$model"
    echo '{"event":"step_update","step_update":{"step_index":0,"step_type":"agent_response","state":"DONE","text_delta":"reply"}}'
    echo '{"event":"result","result":{"conversation_id":"agy-test","status":"SUCCESS","response":"reply","num_turns":1}}';;
  */codex)
    cat >/dev/null
    thread=c637e97a-e1da-4004-8e2a-ff4b63abfa40
    if [ "${2:-}" != resume ]; then
      printf '{"type":"session_meta","payload":{"id":"%s","cwd":"%s"}}\n' "$thread" "$PWD" \
        > "$CODEX_HOME/sessions/rollout-$thread.jsonl"
    fi
    printf '{"type":"thread.started","thread_id":"%s"}\n' "$thread"
    echo '{"type":"turn.started"}'
    echo '{"type":"item.completed","item":{"type":"agent_message","text":"reply"}}'
    echo '{"type":"turn.completed","usage":{"input_tokens":5,"output_tokens":2}}';;
  */claude)
    echo '{"type":"rate_limit_event","rate_limit_info":{"status":"allowed"}}'
    printf '{"type":"system","subtype":"init","session_id":"native-test","model":"%s"}\n' "$model"
    echo '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"reply"}]}}'
    echo '{"type":"result","subtype":"success","is_error":false,"num_turns":1,"result":"reply","session_id":"native-test"}';;
esac
"#;

fn choice_instance(root: &std::path::Path) -> Instance {
    let one = Instance::start(root, "choice");
    support::repository(&one.work);
    one.install_provider(CHOICE_PROVIDER);
    for name in ["agy", "codex"] {
        fs::copy(one.bin.join("claude"), one.bin.join(name)).unwrap();
        support::staged::ready(&one.bin.join(name));
    }
    // Synthetic, scratch-only login files for the enforced CLI adapters.
    let agy = one.user_home.join(".gemini/antigravity-cli");
    fs::create_dir_all(&agy).unwrap();
    fs::write(
        agy.join("antigravity-oauth-token"),
        r#"{"token":{"access_token":"stand-in","expiry":"2099-01-01T00:00:00Z"}}"#,
    )
    .unwrap();
    let codex = one.user_home.join(".codex");
    fs::create_dir_all(&codex).unwrap();
    fs::write(codex.join("auth.json"), "{}").unwrap();
    fs::write(
        codex.join("config.toml"),
        "model_reasoning_effort = \"high\"\n",
    )
    .unwrap();
    let health: Value = one.client().read("GetHealthStatus", Value::Null);
    assert_eq!(health["worker_fs_isolation"]["mode"], "enforce");
    one
}

fn choice(
    one: &Instance,
    provider: SessionProvider,
    model: Option<&str>,
    effort: Option<&str>,
) -> Value {
    json!({"query":"first", "tags":["seed-test"], "working_dir":one.work,
           "provider":provider, "model":model, "effort":effort})
}

fn start_choice(client: &mut Client, params: Value) -> Uuid {
    let result: Value = client.read("LaunchSession", params);
    serde_json::from_value(result["session_id"].clone()).unwrap()
}

fn follow(id: Uuid) -> Value {
    json!({"session_id":id,"query":"second"})
}

fn check_turn(
    client: &mut Client,
    id: Uuid,
    model: Option<&str>,
    effort: Option<&str>,
    resumed: bool,
) {
    use rsi_common::model_control::ModelInvocationPurpose;

    let row: Session = client.read("GetSession", json!({"session_id":id}));
    let root = row.sandbox_root.as_ref().expect("fenced checkout");
    let status: ModelControlStatusReport = client.read("GetModelControlStatus", json!({}));
    let active = status
        .active_invocations
        .iter()
        .map(|v| &v.record)
        .find(|r| r.owner.session_id == Some(id))
        .expect("live admission");
    assert_eq!(
        active.purpose,
        if resumed {
            ModelInvocationPurpose::SessionContinueResume
        } else {
            ModelInvocationPurpose::SessionLaunchFresh
        }
    );
    assert_eq!(
        (active.model.as_deref(), active.effort.as_deref()),
        (model, effort)
    );
    assert_eq!(
        (row.model.as_deref(), row.effort.as_deref()),
        (model, effort)
    );
    fs::write(root.join("release-turn"), "").unwrap();
    let deadline = Instant::now() + Duration::from_secs(45);
    loop {
        let settled: Session = client.read("GetSession", json!({"session_id":id}));
        if settled.status.is_terminal() {
            assert_eq!(settled.status, SessionStatus::Completed, "{settled:?}");
            assert_eq!(
                (settled.model.as_deref(), settled.effort.as_deref()),
                (model, effort)
            );
            break;
        }
        assert!(Instant::now() < deadline, "{settled:?}");
        std::thread::sleep(Duration::from_millis(25));
    }
    let events: Vec<rsi_common::types::ConversationEvent> =
        client.read("GetConversation", json!({"session_id":id}));
    assert!(!events.iter().any(|event| {
        event
            .content
            .contains("unrecognized stream event type \"rate_limit_event\"")
    }));
    fs::remove_file(root.join("release-turn")).unwrap();
    let receipt = root.join("turn.argv");
    let argv = fs::read_to_string(&receipt).unwrap();
    fs::remove_file(receipt).unwrap();
    let args: Vec<_> = argv.lines().collect();
    let has_resume = args
        .iter()
        .any(|a| *a == "resume" || a.starts_with("--resume=") || a.starts_with("--conversation="));
    assert_eq!(has_resume, resumed, "{args:?}");
    if row.provider == SessionProvider::Codex {
        let selected = args.windows(2).find(|a| a[0] == "-m").map(|a| a[1]);
        let reasoning = args
            .windows(2)
            .filter(|a| a[0] == "-c")
            .find_map(|a| a[1].strip_prefix("model_reasoning_effort="));
        assert_eq!(selected, model);
        assert_eq!(
            reasoning,
            effort.map(|level| format!("\"{level}\"")).as_deref()
        );
    } else {
        assert_eq!(args.iter().find_map(|a| a.strip_prefix("--model=")), model);
        let flags: Vec<_> = args
            .iter()
            .filter_map(|a| a.strip_prefix("--effort="))
            .collect();
        // Agy requires the suffix alone, with no second --effort flag.
        if row.provider == SessionProvider::Antigravity && model == Some("gemini-4-neon-xhigh") {
            assert!(flags.is_empty());
        } else {
            assert_eq!(flags, effort.as_slice());
        }
    }
}

// Policy edits are not served yet. Seed a stopped scratch store, then use
// only the production socket for all launches, admissions and refusals.
fn budget(one: &mut Instance, policy: Value) -> Client {
    assert!(one.stop().success());
    let policy = serde_json::from_value(policy).unwrap();
    Store::open(&one.home.join("seed.db"))
        .unwrap()
        .update_model_budget_policies(&[policy], true)
        .unwrap();
    one.spawn();
    one.client()
}

#[test]
fn agy_effort_budget_enforced_for_suffixed_models_and_conflicts_refused() {
    if support::skip_if_already_seatbelt_confined(
        "agy_effort_budget_enforced_for_suffixed_models_and_conflicts_refused",
    ) {
        return;
    }
    let tmp = support::disk_scratch();
    let mut one = choice_instance(tmp.path());
    let mut client = budget(
        &mut one,
        json!({"scope_kind":"global","ceiling_effort":"low","max_calls":100}),
    );
    let pinned = "gemini-4-neon-xhigh";
    let agy = SessionProvider::Antigravity;
    let conflict = client
        .call(
            "LaunchSession",
            choice(&one, agy, Some(pinned), Some("low")),
        )
        .unwrap_err();
    assert_eq!(conflict.code, INVALID_PARAMS);
    assert_eq!(conflict.data.unwrap()["code"], "model_effort_conflict");
    let status: ModelControlStatusReport = client.read("GetModelControlStatus", json!({}));
    assert!(status.recent_invocations.is_empty() && status.active_invocations.is_empty());

    let denied = client
        .call("LaunchSession", choice(&one, agy, Some(pinned), None))
        .unwrap_err();
    assert!(
        denied.message.contains("effort xhigh exceeds ceiling low"),
        "{denied:?}"
    );
    let sessions: Vec<Session> = client.read("ListSessions", Value::Null);
    assert!(sessions.is_empty());

    client = budget(
        &mut one,
        json!({"scope_kind":"global","effort":"xhigh","max_calls":2}),
    );
    let id = start_choice(&mut client, choice(&one, agy, Some(pinned), None));
    check_turn(&mut client, id, Some(pinned), Some("xhigh"), false);

    // An older session stored only the suffix. Its continue must still pay
    // the xhigh counter and make the normalized pair visible for later edits.
    assert!(one.stop().success());
    let changed = Store::open(&one.home.join("seed.db"))
        .unwrap()
        .conn
        .execute(
            "UPDATE sessions SET effort = NULL WHERE id = ?1",
            [id.to_string()],
        )
        .unwrap();
    assert_eq!(changed, 1);
    one.spawn();
    client = one.client();
    client.call("ContinueSession", follow(id)).unwrap();
    check_turn(&mut client, id, Some(pinned), Some("xhigh"), true);
    let denied = client.call("ContinueSession", follow(id)).unwrap_err();
    assert!(denied.message.contains("call count 3 > 2"), "{denied:?}");
    let base = Some("gemini-4-neon");
    let id = start_choice(&mut client, choice(&one, agy, base, Some("max")));
    check_turn(&mut client, id, base, Some("max"), false);
    assert!(one.stop().success());
}

#[test]
fn named_effort_and_explicit_defaults_reach_the_cli_and_both_rows_on_each_turn() {
    if support::skip_if_already_seatbelt_confined(
        "named_effort_and_explicit_defaults_reach_the_cli_and_both_rows_on_each_turn",
    ) {
        return;
    }
    use SessionProvider::{Claude, Codex};
    let tmp = support::disk_scratch();
    let mut one = choice_instance(tmp.path());
    let mut client = one.client();
    for (provider, model, requested, expected) in [
        (Claude, "claude-opus-4-6", None, "max"),
        (Claude, "claude-sonnet-4-6", Some("low"), "low"),
        (Codex, "gpt-6-astra", None, "low"),
    ] {
        let id = start_choice(&mut client, choice(&one, provider, Some(model), requested));
        check_turn(&mut client, id, Some(model), Some(expected), false);
        client.call("ContinueSession", follow(id)).unwrap();
        check_turn(&mut client, id, Some(model), Some(expected), true);
    }
    for provider in [Claude, Codex, SessionProvider::Antigravity] {
        let id = start_choice(&mut client, choice(&one, provider, None, None));
        check_turn(&mut client, id, None, None, false);
    }
    assert!(one.stop().success());
}

#[test]
fn invalid_ladders_and_indeterminate_efforts_are_refused_before_admission() {
    if support::skip_if_already_seatbelt_confined(
        "invalid_ladders_and_indeterminate_efforts_are_refused_before_admission",
    ) {
        return;
    }
    use SessionProvider::{Antigravity, Claude, Codex};
    let tmp = support::disk_scratch();
    let mut one = choice_instance(tmp.path());
    let mut client = budget(
        &mut one,
        json!({"scope_kind":"provider","scope_id":"claude","effort":"high","max_calls":1}),
    );
    for (provider, model, effort, code) in [
        (
            Claude,
            Some("claude-opus-4-6"),
            Some("xhigh"),
            "unsupported_effort",
        ),
        (
            Codex,
            Some("gpt-6-luna"),
            Some("ultra"),
            "unsupported_effort",
        ),
        (
            Antigravity,
            Some("gemini-4-neon"),
            Some("ultra"),
            "unsupported_effort",
        ),
        (Claude, Some(HAIKU), None, "effort_required"),
        (Claude, None, None, "effort_required"),
    ] {
        let error = client
            .call("LaunchSession", choice(&one, provider, model, effort))
            .unwrap_err();
        assert_eq!(error.code, INVALID_PARAMS);
        assert_eq!(error.data.unwrap()["code"], code, "{}", error.message);
    }
    let status: ModelControlStatusReport = client.read("GetModelControlStatus", json!({}));
    assert!(status.recent_invocations.is_empty() && status.active_invocations.is_empty());
    let sessions: Vec<Session> = client.read("ListSessions", Value::Null);
    assert!(sessions.is_empty());

    // Claude's selector does not apply to Codex. A global ceiling does.
    let id = start_choice(&mut client, choice(&one, Codex, None, None));
    check_turn(&mut client, id, None, None, false);
    client = budget(
        &mut one,
        json!({"scope_kind":"global","ceiling_effort":"low","max_calls":100}),
    );
    let error = client.call("ContinueSession", follow(id)).unwrap_err();
    assert_eq!(error.data.unwrap()["code"], "effort_required");
    assert!(one.stop().success());
}

// #9667: the daemon this file drives is the production one: it holds no way to point the Harness elsewhere.
#[test]
#[cfg(not(feature = "harness-fixture"))]
fn the_production_daemon_knows_one_harness_endpoint_9667() {
    let binary = fs::read(env!("CARGO_BIN_EXE_seedd")).unwrap();
    let holds = |text: &str| {
        binary
            .windows(text.len())
            .any(|window| window == text.as_bytes())
    };
    assert!(holds("https://openrouter.ai/api/v1"));
    let fixture_profiles: Value = serde_json::from_slice(
        &fs::read(
            PathBuf::from(rsi_common::manifest_dir!())
                .join("../rsid-providers/assets/harness/fixture/profiles.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let fixture_models: Vec<&str> = fixture_profiles["profiles"]
        .as_array()
        .unwrap()
        .iter()
        .map(|profile| profile["model"].as_str().unwrap())
        .collect();
    assert!(!fixture_models.is_empty());
    for absent in [
        "SEED_HARNESS_FIXTURE_URL",
        "SEED_HARNESS_FIXTURE_ALT_URL",
        "inert-harness-fixture-key",
        "OPENROUTER_API_BASE_URL",
    ]
    .into_iter()
    .chain(fixture_models)
    {
        assert!(!holds(absent), "{absent} is in the production daemon");
    }
}
