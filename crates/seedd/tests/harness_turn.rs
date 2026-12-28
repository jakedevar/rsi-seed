// #9667: the native Harness on the built daemon over its socket, against a loopback model server; no provider CLI, key or outside network is used.
#![cfg(target_os = "linux")]

#[path = "support/harness_keys.rs"]
mod harness_keys;
mod support;

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rsi_common::model_control::ModelControlStatusReport;
use rsi_common::model_utils::DiscoveredModels;
use rsi_common::rpc::{ConversationBatchResponse, RpcRequest, RpcResponse};
use rsi_common::types::{
    ConversationEvent, EventType, Role, Session, SessionProvider, SessionStatus,
};
use serde_json::{Value, json};
use support::{Client, Instance, disk_scratch, repository};
use uuid::Uuid;

const MODEL: &str = "z-ai/glm-5.3-flash";
// The operator supplies this inert key through the real socket. Environment decoys must never be used.
const INERT_KEY: &str = "inert-harness-fixture-key";
const DECOY_KEY: &str = "decoy-environment-key-9667";

enum Reply {
    Tool(&'static str, Value),
    Text(&'static str),
    EmptyLengthStop,
    Unauthorized,
    EchoError(&'static str),
    Redirect(String),
    Hang,
}

#[derive(Default)]
struct Served {
    replies: VecDeque<Reply>,
    requests: Vec<Value>,
    held: Vec<TcpStream>,
    expected_key: Option<&'static str>,
    connections: usize,
}

#[derive(Clone)]
struct ModelServer {
    port: u16,
    served: Arc<Mutex<Served>>,
}

impl ModelServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("loopback listener");
        let port = listener.local_addr().expect("address").port();
        let served = Arc::<Mutex<Served>>::default();
        let shared = Arc::clone(&served);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                shared.lock().unwrap().connections += 1;
                answer(stream, &shared);
            }
        });
        Self { port, served }
    }

    fn script(&self, replies: impl IntoIterator<Item = Reply>) {
        let mut served = self.served.lock().expect("server");
        assert!(
            served.replies.is_empty(),
            "an earlier turn left replies unused"
        );
        served.replies.extend(replies);
    }

    fn expect_key(&self, key: &'static str) {
        self.served.lock().unwrap().expected_key = Some(key);
    }

    fn connections(&self) -> usize {
        self.served.lock().unwrap().connections
    }

    fn requests(&self) -> Vec<Value> {
        self.served.lock().expect("server").requests.clone()
    }
}

fn answer(mut stream: TcpStream, shared: &Mutex<Served>) {
    let mut reader = BufReader::new(stream.try_clone().expect("clone"));
    let (mut length, mut head) = (0, String::new());
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().expect("length");
        }
        head.push_str(&line);
        if line == "\r\n" {
            break;
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).expect("body");
    assert!(head.starts_with("POST /api/v1/chat/completions "));
    let expected = shared.lock().unwrap().expected_key.unwrap_or(INERT_KEY);
    assert!(
        head.to_ascii_lowercase()
            .contains(&format!("authorization: bearer {expected}\r\n")),
        "the fixture must send only its inert key"
    );
    let mut served = shared.lock().expect("server");
    let number = served.requests.len();
    served
        .requests
        .push(serde_json::from_slice(&body).expect("JSON request"));
    let chunk = |delta: Value, finish: &str| {
        let first =
            json!({"id": "r", "choices": [{"index": 0, "delta": delta, "finish_reason": null}]});
        let last = json!({"id": "r", "choices": [{"index": 0, "delta": {}, "finish_reason": finish}],
            "usage": {"prompt_tokens": 11, "completion_tokens": 3, "total_tokens": 14}});
        format!("data: {first}\n\ndata: {last}\n\ndata: [DONE]\n\n")
    };
    let (status, kind, text) = match served.replies.pop_front().expect("an unscripted request") {
        Reply::Hang => {
            served.held.push(stream);
            return;
        }
        Reply::Redirect(location) => {
            let _ = write!(
                stream,
                "HTTP/1.1 307 Temporary Redirect\r\nlocation: {location}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
            );
            return;
        }
        Reply::EchoError(secret) => ("401 Unauthorized","application/json", json!({"error":{"message":secret}}).to_string()),
        Reply::Unauthorized => (
            "401 Unauthorized",
            "application/json",
            json!({"error": {"message": "bad key", "type": "invalid_request_error", "code": "invalid_api_key"}})
                .to_string(),
        ),
        Reply::Text(text) => (
            "200 OK",
            "text/event-stream",
            chunk(json!({"role": "assistant", "content": text}), "stop"),
        ),
        Reply::EmptyLengthStop => (
            "200 OK",
            "text/event-stream",
            chunk(json!({"role": "assistant", "content": ""}), "length"),
        ),
        Reply::Tool(name, args) => (
            "200 OK",
            "text/event-stream",
            chunk(
                json!({"role": "assistant", "tool_calls": [{"index": 0, "id": format!("call_{number}"),
                    "type": "function", "function": {"name": name, "arguments": args.to_string()}}]}),
                "tool_calls",
            ),
        ),
    };
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\ncontent-type: {kind}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}",
        text.len()
    );
}

fn launch_params(query: &str, working_dir: &Path, model: Option<&str>) -> Value {
    json!({
        "query": query,
        "working_dir": working_dir,
        "provider": SessionProvider::Harness,
        "model": model,
        "tags": ["seed-test"],
    })
}

fn launch(client: &mut Client, query: &str, working_dir: &Path) -> Uuid {
    let answer: Value = client.read(
        "LaunchSession",
        launch_params(query, working_dir, Some(MODEL)),
    );
    answer["session_id"]
        .as_str()
        .and_then(|id| id.parse().ok())
        .expect("session id")
}

fn proceed(client: &mut Client, id: Uuid, query: &str) {
    client
        .call(
            "ContinueSession",
            json!({ "session_id": id, "query": query }),
        )
        .expect("ContinueSession");
}

fn wait_for<T>(what: &str, mut probe: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(found) = probe() {
            return found;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn settled(instance: &Instance, client: &mut Client, id: Uuid, status: SessionStatus) -> Session {
    let session: Session = wait_for("the turn to settle", || {
        let session: Session = client.read("GetSession", json!({ "session_id": id }));
        (!matches!(
            session.status,
            SessionStatus::Running | SessionStatus::Starting
        ))
        .then_some(session)
    });
    assert_eq!(
        session.status,
        status,
        "stop_reason={:?}\nevents={:#?}\n{}",
        session.stop_reason,
        events(client, id),
        instance.stderr()
    );
    session
}

fn events(client: &mut Client, id: Uuid) -> Vec<ConversationEvent> {
    let batch: ConversationBatchResponse = client.read(
        "GetConversationsSince",
        json!({ "requests": [{ "session_id": id, "since_sequence": null }] }),
    );
    batch
        .conversations
        .into_iter()
        .next()
        .expect("entry")
        .events
}

fn tool_result<'a>(events: &'a [ConversationEvent], tool: &str) -> &'a ConversationEvent {
    let call = events
        .iter()
        .rfind(|e| e.event_type == EventType::ToolUse && e.tool_name.as_deref() == Some(tool))
        .unwrap_or_else(|| panic!("no {tool} call: {events:#?}"));
    events
        .iter()
        .rfind(|e| e.event_type == EventType::ToolResult && e.tool_use_id == call.tool_use_id)
        .unwrap_or_else(|| panic!("no {tool} result: {events:#?}"))
}

fn wire_text(request: &Value) -> Vec<(String, String)> {
    request["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .map(|m| {
            (
                m["role"].as_str().unwrap_or_default().to_string(),
                m["content"].as_str().unwrap_or_default().to_string(),
            )
        })
        .collect()
}

fn no_call_is_open(client: &mut Client) {
    wait_for("every model call to settle", || {
        let status: ModelControlStatusReport =
            client.read("GetModelControlStatus", json!({ "recent_limit": 50 }));
        status.active_invocations.is_empty().then_some(())
    });
}

fn refused(client: &mut Client, method: &str, params: Value) -> String {
    let error = client.call(method, params).expect_err("a refusal");
    error.data.expect("data")["code"]
        .as_str()
        .expect("code")
        .to_string()
}

fn no_cli_ran(instance: &Instance) {
    assert!(
        !instance.bin.join("calls").exists(),
        "a provider CLI was started for a Harness session"
    );
}

fn decoys() -> Vec<(String, String)> {
    ["OPENROUTER_API_KEY", "OPEN_ROUTER", "OPENAI_API_KEY"]
        .map(|name| (name.into(), DECOY_KEY.into()))
        .to_vec()
}

fn keyed(server: &ModelServer) -> Vec<(String, String)> {
    let mut env = decoys();
    env.push((
        "SEED_HARNESS_FIXTURE_URL".into(),
        format!("http://127.0.0.1:{}/api/v1", server.port),
    ));
    env
}

fn install_keys(client: &mut Client) {
    let rows: Vec<Value> = client.read("GetHarnessKeys", json!({}));
    for row in rows {
        client
            .call(
                "SetHarnessKey",
                json!({"route":row["route"],"key":INERT_KEY}),
            )
            .unwrap();
    }
}

fn set(client: &mut Client, field: &str, value: Value) {
    client
        .call(
            "UpdateDaemonConfig",
            json!({ "field": field, "value": value }),
        )
        .unwrap_or_else(|error| panic!("{field}: {error:?}"));
}

fn sessions(client: &mut Client) -> Vec<Session> {
    client.read("ListSessions", Value::Null)
}

// #9667: every answered request costs the same, so a total shows one missing and one counted twice.
fn assert_usage(session: &Session, answered: u64) {
    assert_eq!(session.total_prompt_tokens, Some(answered * 11));
    assert_eq!(session.total_output_tokens, Some(answered * 3));
    let each = (11.0 * 0.15 + 3.0 * 0.50) / 1e6;
    let cost = session.cost_usd.expect("a priced session");
    assert!(
        (cost - each * answered as f64).abs() < each / 100.0,
        "{cost} is not {answered} requests of {each}"
    );
}

#[test]
fn an_ineligible_harness_launch_is_refused_by_name_and_leaves_nothing_9667() {
    let tmp = disk_scratch();
    let server = ModelServer::start();
    // #9667: keys in the environment, but no fixture server: the fixture build has no route.
    let mut bare = Instance::start_with_env(tmp.path(), "bare", decoys());
    let checkout = repository(&bare.work.join("checkout"));
    let mut client = bare.client();
    let params = launch_params("hello", &checkout, Some(MODEL));
    assert_eq!(
        refused(&mut client, "LaunchSession", params),
        "harness_credential_missing"
    );
    let health = client.call("GetHealthStatus", Value::Null).expect("health");
    assert_eq!(health["provider_harness_available"], false);
    drop(client);
    assert!(bare.stop().success());

    let mut one = Instance::start_with_env(tmp.path(), "keyed", keyed(&server));
    let checkout = repository(&one.work.join("checkout"));
    let plain = one.work.join("plain");
    std::fs::create_dir_all(&plain).expect("plain directory");
    let mut client = one.client();
    install_keys(&mut client);
    for (model, code) in [
        (None, "harness_model_required"),
        (Some("claude-opus-5-5"), "harness_model_not_approved"),
        (Some("openai/gpt-6-sol"), "harness_model_not_approved"),
        (
            Some("anthropic/claude-sonnet-5"),
            "harness_model_not_approved",
        ),
        (Some("vendor/unlisted"), "harness_model_not_approved"),
        (
            Some("deepseek/deepseek-v4.1-flash-1017"),
            "harness_model_not_approved",
        ),
    ] {
        let params = launch_params("hello", &checkout, model);
        assert_eq!(refused(&mut client, "LaunchSession", params), code);
    }
    // #9667: nothing keeps these for the next turn, so they are refused, not forgotten.
    for (option, value) in [
        ("system_prompt", json!("always answer in French")),
        ("configured_context_window", json!(64_000)),
    ] {
        let mut params = launch_params("hello", &checkout, Some(MODEL));
        params[option] = value;
        let error = client.call("LaunchSession", params).expect_err(option);
        assert!(error.message.contains(option), "{error:?}");
        assert_eq!(
            error.data.expect("data")["code"],
            "launch_option_not_supported"
        );
    }
    // #9667: outside a repository there is no Seed sandbox to act in.
    let params = launch_params("hello", &plain, Some(MODEL));
    assert_eq!(
        refused(&mut client, "LaunchSession", params),
        "harness_sandbox_required"
    );
    // #9667: each operator restriction holds, and lifting it is enough.
    for (field, blocked, open, code) in [
        (
            "api_route.openrouter",
            json!("codex_cli"),
            json!("harness"),
            "harness_route_disabled",
        ),
        (
            "provider_launch.harness",
            json!(false),
            json!(true),
            "harness_operator_refused",
        ),
        (
            "provider_launch.openrouter",
            json!(false),
            json!(true),
            "harness_operator_refused",
        ),
        (
            "provider_profile",
            json!("aws_only"),
            json!("all"),
            "harness_operator_refused",
        ),
        (
            "launch_model_allowlist",
            json!(["qwen/qwen3.8-flash"]),
            json!([]),
            "harness_operator_refused",
        ),
    ] {
        set(&mut client, field, blocked);
        let params = launch_params("hello", &checkout, Some(MODEL));
        assert_eq!(
            refused(&mut client, "LaunchSession", params),
            code,
            "{field}"
        );
        let offered: DiscoveredModels = client.read(
            "DiscoverModels",
            json!({ "provider": "Harness", "include_capabilities": true }),
        );
        assert!(
            offered.unavailable.iter().any(|row| row.model == MODEL),
            "{field}: discovery offers what launch refuses"
        );
        set(&mut client, field, open);
    }
    let offered: DiscoveredModels = client.read(
        "DiscoverModels",
        json!({ "provider": "Harness", "include_capabilities": true }),
    );
    assert!(offered.models.iter().any(|(id, _)| id == MODEL));
    assert!(offered.unavailable.is_empty(), "{:?}", offered.unavailable);
    let health = client.call("GetHealthStatus", Value::Null).expect("health");
    assert_eq!(health["provider_harness_available"], true);

    assert!(sessions(&mut client).is_empty());
    assert!(server.requests().is_empty());
    no_call_is_open(&mut client);
    no_cli_ran(&one);
    drop(client);
    assert!(one.stop().success(), "{}", one.stderr());
}

#[test]
fn a_harness_session_runs_fenced_tools_continues_and_counts_each_request_once_9667() {
    let tmp = disk_scratch();
    let server = ModelServer::start();
    let mut one = Instance::start_with_env(tmp.path(), "native", keyed(&server));
    let checkout = repository(&one.work.join("checkout"));
    let outside = one.work.join("outside.txt");
    std::fs::write(&outside, "never shown\n").expect("outside");
    let mut client = one.client();
    install_keys(&mut client);

    // #9667: turn 1: a write inside the sandbox, recorded, and the final answer.
    server.script([
        Reply::Tool(
            "write_file",
            json!({"path": "note.txt", "content": "from the harness\n"}),
        ),
        Reply::Text("first answer"),
    ]);
    let id = launch(&mut client, "write the note", &checkout);
    let native = id.to_string();
    let row = settled(&one, &mut client, id, SessionStatus::Completed);
    assert_eq!(row.provider, SessionProvider::Harness);
    assert_eq!(row.claude_session_id.as_deref(), Some(native.as_str()));
    assert_usage(&row, 2);
    let root = row.sandbox_root.clone().expect("a sandbox");
    assert_eq!(
        std::fs::read_to_string(root.join("note.txt")).expect("the written note"),
        "from the harness\n"
    );
    assert!(!checkout.join("note.txt").exists());
    let first = events(&mut client, id);
    tool_result(&first, "write_file");
    assert!(first.iter().any(|e| e.event_type == EventType::Message
        && e.role == Some(Role::Assistant)
        && e.content == "first answer"));
    let sent = server.requests();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0]["model"], MODEL);
    let tools: Vec<_> = sent[0]["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .map(|t| t["function"]["name"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(
        tools,
        [
            "read_file",
            "write_file",
            "file_edit",
            "apply_patch",
            "list_files",
            "grep",
            "glob"
        ]
    );
    let health = client.call("GetHealthStatus", Value::Null).expect("health");
    assert_eq!(health["worker_fs_isolation_sessions"]["unfenced"], 0);

    // #9667: a continue the operator's settings refuse sends nothing and leaves no trace.
    set(&mut client, "api_route.openrouter", json!("codex_cli"));
    let params = json!({ "session_id": id, "query": "ghost words" });
    assert_eq!(
        refused(&mut client, "ContinueSession", params),
        "harness_route_disabled"
    );
    settled(&one, &mut client, id, SessionStatus::Completed);
    // #9667: a queued message waits through the same refusal; it is not lost, sent or left uncertain.
    client
        .call(
            "QueueOperatorMessage",
            json!({ "session_id": id, "content": "queued words", "idempotency_key": "q-9667" }),
        )
        .expect("QueueOperatorMessage");
    let message = |client: &mut Client| {
        client
            .call("ListOperatorMessages", json!({ "session_id": id }))
            .expect("ListOperatorMessages")[0]
            .clone()
    };
    wait_for("the queued message to be held", || {
        let held = message(&mut client);
        // #9667: a pass may be holding its claim, which it returns before any effect.
        assert!(
            held["state"] == "queued" || held["state"] == "dispatching",
            "{held}"
        );
        (held["state"] == "queued" && held["hold_reason"] == "harness_route_disabled").then_some(())
    });
    assert_eq!(server.requests().len(), 2);
    assert_eq!(events(&mut client, id).len(), first.len());
    server.script([Reply::Text("queued answer")]);
    set(&mut client, "api_route.openrouter", json!("harness"));
    wait_for("the queued message to be delivered", || {
        let now = message(&mut client);
        assert_ne!(now["state"], "uncertain", "{now}");
        (now["state"] == "delivered").then_some(())
    });
    let row = settled(&one, &mut client, id, SessionStatus::Completed);
    assert_usage(&row, 3);

    // #9667: the next turn replays exactly what was sent, once, and an outside read is refused.
    server.script([
        Reply::Tool("read_file", json!({"path": outside})),
        Reply::Text("last answer"),
    ]);
    proceed(&mut client, id, "read outside");
    let row = settled(&one, &mut client, id, SessionStatus::Completed);
    assert_eq!(row.claude_session_id.as_deref(), Some(native.as_str()));
    assert_usage(&row, 5);
    let sent = server.requests();
    let replayed = wire_text(&sent[3]);
    assert_eq!(replayed[0].0, "system");
    let said: Vec<_> = replayed
        .iter()
        .filter(|(role, text)| role != "system" && role != "tool" && !text.is_empty())
        .map(|(role, text)| (role.as_str(), text.as_str()))
        .collect();
    assert_eq!(
        said,
        [
            ("user", "write the note"),
            ("assistant", "first answer"),
            ("user", "queued words"),
            ("assistant", "queued answer"),
            ("user", "read outside")
        ]
    );
    assert!(replayed.iter().any(|(role, _)| role == "tool"));
    let after = events(&mut client, id);
    assert!(
        !tool_result(&after, "read_file")
            .content
            .contains("never shown")
    );
    assert!(!sent[4].to_string().contains("never shown"));

    // #9667: the provider refuses the key: the turn fails, says so and adds no usage.
    server.script([Reply::Unauthorized]);
    proceed(&mut client, id, "once more");
    let row = settled(&one, &mut client, id, SessionStatus::Failed);
    assert_usage(&row, 5);
    assert_eq!(server.requests().len(), 6);
    no_call_is_open(&mut client);

    let stored = format!("{:?}", events(&mut client, id));
    assert!(!stored.contains(INERT_KEY) && !stored.contains(DECOY_KEY));
    no_cli_ran(&one);
    drop(client);
    assert!(one.stop().success(), "{}", one.stderr());
}

#[test]
fn an_interrupted_or_lost_harness_turn_settles_counts_once_and_can_continue_9667() {
    let tmp = disk_scratch();
    let server = ModelServer::start();
    let mut one = Instance::start_with_env(tmp.path(), "cut", keyed(&server));
    let checkout = repository(&one.work.join("checkout"));
    let mut client = one.client();
    install_keys(&mut client);
    let waiting = |server: &ModelServer, count: usize| {
        wait_for("the model request", || {
            (server.requests().len() == count).then_some(())
        });
    };

    server.script([Reply::Tool("list_files", json!({"path": "."})), Reply::Hang]);
    let id = launch(&mut client, "look around", &checkout);
    waiting(&server, 2);
    client
        .call("InterruptSession", json!({ "session_id": id }))
        .expect("InterruptSession");
    let row = settled(&one, &mut client, id, SessionStatus::Interrupted);
    assert_usage(&row, 1);
    no_call_is_open(&mut client);

    // #9667: the daemon dies inside the turn's second model call.
    server.script([Reply::Tool("list_files", json!({"path": "."})), Reply::Hang]);
    proceed(&mut client, id, "again");
    waiting(&server, 4);
    drop(client);
    one.kill_hard();
    one.spawn();
    let mut client = one.client();
    let row = settled(&one, &mut client, id, SessionStatus::Interrupted);
    no_call_is_open(&mut client);
    // #9667: the answered call is kept, and the lost one takes no total of the session.
    assert_usage(&row, 2);

    server.script([Reply::Text("recovered")]);
    proceed(&mut client, id, "carry on");
    let row = settled(&one, &mut client, id, SessionStatus::Completed);
    assert_usage(&row, 3);
    let last = wire_text(server.requests().last().expect("request"));
    assert_eq!(last.last().expect("prompt").1, "carry on");
    no_call_is_open(&mut client);
    drop(client);
    assert!(one.stop().success(), "{}", one.stderr());
    // #9667: a clean restart changes no total.
    one.spawn();
    let mut client = one.client();
    let row: Session = client.read("GetSession", json!({ "session_id": id }));
    assert_usage(&row, 3);
    no_cli_ran(&one);
    drop(client);
    assert!(one.stop().success(), "{}", one.stderr());
}

// #9667: runs `call` and, inside the transaction that commits `words`, makes the sandbox's build target unusable for a new fence.
fn break_the_fence_while_committing(
    instance: &Instance,
    root: &Path,
    words: &str,
    call: impl FnOnce(),
) {
    let path = instance.home.join("seed.db");
    let open = || {
        let db = rusqlite::Connection::open(&path).expect("the disposable database");
        db.busy_timeout(Duration::from_secs(30)).expect("timeout");
        db
    };
    let db = open();
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS test_ticks (n INTEGER);
         DELETE FROM test_ticks;
         WITH RECURSIVE t(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM t WHERE n < 1000)
         INSERT INTO test_ticks SELECT n FROM t;",
    )
    .expect("ticks");
    let work = |rounds: u64| {
        format!(
            "SELECT count(*) FROM test_ticks a, test_ticks b, test_ticks c \
             WHERE a.n <= {rounds} AND a.n + b.n + c.n < 0 AND c.n <= 100"
        )
    };
    let started = Instant::now();
    db.query_row(&work(10), [], |row| row.get::<_, i64>(0))
        .expect("calibration");
    let rounds = (4.0 * 10.0 / started.elapsed().as_secs_f64()).clamp(1.0, 1000.0) as u64;
    db.execute_batch(&format!(
        "CREATE TRIGGER test_slow_commit AFTER INSERT ON conversation_events
         WHEN NEW.content LIKE '%{words}%' BEGIN {}; END;",
        work(rounds)
    ))
    .expect("trigger");
    let (target, aside) = (root.join("target"), root.join("target-aside"));
    std::thread::scope(|scope| {
        let breaker = scope.spawn(|| {
            let db = open();
            db.busy_timeout(Duration::ZERO).expect("no timeout");
            let writer_waits = || db.execute_batch("BEGIN IMMEDIATE; ROLLBACK;").is_err();
            let mut held = 0;
            wait_for("the slow commit", || {
                held = if writer_waits() { held + 1 } else { 0 };
                (held >= 10).then_some(())
            });
            std::fs::rename(&target, &aside).expect("the build target");
            std::os::unix::fs::symlink(&aside, &target).expect("a link in its place");
            assert!(writer_waits(), "the commit ended before the target changed");
        });
        call();
        breaker.join().expect("the target changed in time");
    });
    db.execute_batch("DROP TRIGGER test_slow_commit;")
        .expect("drop");
}

#[test]
fn a_committed_harness_message_starts_the_turn_that_was_prepared_9667() {
    let tmp = disk_scratch();
    let server = ModelServer::start();
    let mut one = Instance::start_with_env(tmp.path(), "commit", keyed(&server));
    let checkout = repository(&one.work.join("checkout"));
    let mut client = one.client();
    install_keys(&mut client);
    server.script([Reply::Text("first answer")]);
    let id = launch(&mut client, "start", &checkout);
    let row = settled(&one, &mut client, id, SessionStatus::Completed);
    let root = row.sandbox_root.expect("a sandbox");
    let mend = || {
        std::fs::remove_file(root.join("target")).expect("the link");
        std::fs::rename(root.join("target-aside"), root.join("target")).expect("the target");
    };

    server.script([Reply::Text("continued answer")]);
    break_the_fence_while_committing(&one, &root, "continued words", || {
        proceed(&mut client, id, "continued words");
    });
    settled(&one, &mut client, id, SessionStatus::Completed);
    mend();
    assert_eq!(server.requests().len(), 2);

    server.script([Reply::Text("queued answer")]);
    break_the_fence_while_committing(&one, &root, "queued words", || {
        client
            .call(
                "QueueOperatorMessage",
                json!({ "session_id": id, "content": "queued words", "idempotency_key": "q-late" }),
            )
            .expect("QueueOperatorMessage");
        wait_for("the queued message to be delivered", || {
            let listed = client
                .call("ListOperatorMessages", json!({ "session_id": id }))
                .expect("ListOperatorMessages");
            assert_ne!(listed[0]["state"], "uncertain", "{listed}");
            (listed[0]["state"] == "delivered").then_some(())
        });
    });
    settled(&one, &mut client, id, SessionStatus::Completed);
    mend();
    assert_eq!(server.requests().len(), 3);
    no_call_is_open(&mut client);
    drop(client);
    assert!(one.stop().success(), "{}", one.stderr());
}

// #9667: holds its turn open and leaves the caller token for the test to use.
const PARENT: &str = r#"#!/bin/sh
dir="$PWD"
printf '{"type":"system","subtype":"init","session_id":"parent-native","model":"fake-model","claude_code_version":"0.0.0"}\n'
printf '%s' "$SEED_MODEL_INVOCATION_ID" > "$dir/parent-inv"
printf '%s' "$SEED_SESSION_TOKEN" > "$dir/parent-token.tmp"
mv "$dir/parent-token.tmp" "$dir/parent-token"
while [ ! -e "$dir/parent-release" ]; do [ -d "$dir" ] || exit 1; sleep 0.05; done
printf '{"type":"result","subtype":"success","is_error":false,"duration_ms":5,"num_turns":1,"total_cost_usd":0.001,"result":"done","session_id":"parent-native"}\n'
"#;

#[test]
fn a_harness_child_passes_the_same_gate_and_runs_in_its_own_fence_9667() {
    let tmp = disk_scratch();
    let server = ModelServer::start();
    let view = tmp.path().join("child").join("peer-cgroup");
    std::fs::create_dir_all(view.parent().expect("parent")).expect("instance directory");
    let operator = "0::/\n";
    std::fs::write(&view, operator).expect("peer cgroup");
    let mut one = Instance::start_with_env(tmp.path(), "child", keyed(&server));
    one.install_provider(PARENT);
    let checkout = repository(&one.work.join("checkout"));
    let mut client = one.client();

    let launched: Value = client.read(
        "LaunchSession",
        json!({ "query": "parent", "working_dir": checkout, "tags": ["seed-test"] }),
    );
    let parent_root = one
        .home
        .join("sandboxes")
        .join(launched["session_id"].as_str().unwrap());
    let token = wait_for("the parent's token", || {
        std::fs::read_to_string(parent_root.join("parent-token")).ok()
    });
    let invocation = std::fs::read_to_string(parent_root.join("parent-inv")).expect("invocation");
    let prefix = format!("{}{invocation}-", rsi_common::identity::WORKER_UNIT_PREFIX);
    let unit = wait_for("the parent's unit", || {
        one.stderr().lines().find_map(|line| {
            let rest = &line[line.find(&prefix)?..];
            Some(rest[..rest.find(".scope")? + ".scope".len()].to_string())
        })
    });
    let worker = format!("0::/{}/{unit}\n", rsi_common::identity::SLICE_WORKERS);
    let ask = |provider: Option<&str>, model: Option<&str>, key: &str| {
        std::fs::write(&view, &worker).expect("worker cgroup");
        let mut stream = std::os::unix::net::UnixStream::connect(&one.socket).expect("connect");
        let request = RpcRequest {
            jsonrpc: "2.0".into(),
            id: Some(json!(1)),
            method: "AgentSpawnChild".into(),
            params: json!({ "query": "child work", "provider": provider, "model": model,
                "kind": "Task", "idempotency_key": key }),
            session_token: Some(token.clone().into()),
            operator_key: None,
        };
        writeln!(stream, "{}", serde_json::to_string(&request).expect("json")).expect("send");
        let mut reply = String::new();
        BufReader::new(stream).read_line(&mut reply).expect("reply");
        std::fs::write(&view, operator).expect("operator cgroup");
        serde_json::from_str::<RpcResponse>(reply.trim()).expect("response")
    };
    let code = |reply: RpcResponse| {
        reply.error.expect("a refusal").data.expect("data")["code"]
            .as_str()
            .expect("code")
            .to_string()
    };
    // #9667: an agent may not ask for a Harness child by name.
    assert_eq!(
        code(ask(Some("Harness"), Some(MODEL), "named")),
        "agent_spawn_invalid_request"
    );
    // #9667: a child can only inherit the Harness, and no Harness turn hands out its token yet, so the stand-in plays that caller.
    let parent = launched["session_id"].as_str().expect("parent id");
    let changed = rusqlite::Connection::open(one.home.join("seed.db"))
        .and_then(|db| {
            db.busy_timeout(Duration::from_secs(10))?;
            db.execute(
                "UPDATE sessions SET provider = 'Harness' WHERE id = ?1",
                [parent],
            )
        })
        .expect("the disposable database");
    assert_eq!(changed, 1);
    let spawn = |model: Option<&str>, key: &str| ask(None, model, key);
    assert_eq!(
        code(spawn(Some(MODEL), "no-key")),
        "harness_credential_missing"
    );
    install_keys(&mut client);
    assert_eq!(code(spawn(None, "no-model")), "harness_model_required");
    assert_eq!(
        code(spawn(Some("vendor/unlisted"), "unlisted")),
        "harness_model_not_approved"
    );
    assert_eq!(sessions(&mut client).len(), 1, "a refused child left a row");
    assert!(server.requests().is_empty());

    server.script([
        Reply::Tool(
            "write_file",
            json!({"path": "child.txt", "content": "from the child\n"}),
        ),
        Reply::Text("child answer"),
    ]);
    let child: Uuid = spawn(Some(MODEL), "child").result.expect("a child")["session_id"]
        .as_str()
        .and_then(|id| id.parse().ok())
        .expect("child id");
    let row = settled(&one, &mut client, child, SessionStatus::Completed);
    assert_eq!(row.provider, SessionProvider::Harness);
    assert_eq!(
        row.parent_id.map(|id| id.to_string()).as_deref(),
        launched["session_id"].as_str()
    );
    assert_usage(&row, 2);
    let root = row.sandbox_root.expect("the child's own sandbox");
    assert!(root.join("child.txt").is_file() && !checkout.join("child.txt").exists());

    std::fs::write(parent_root.join("parent-release"), "go\n").expect("release");
    drop(client);
    assert!(one.stop().success(), "{}", one.stderr());
}

fn harness_data(name: &str) -> Value {
    let path = Path::new(rsi_common::manifest_dir!())
        .join("../rsid-providers/assets/harness")
        .join(name);
    serde_json::from_slice(&std::fs::read(path).expect("catalog file")).expect("catalog JSON")
}

#[test]
fn shipped_harness_literals_live_only_in_data_9671() {
    use syn::visit::Visit;
    let profiles = harness_data("profiles.json");
    let routes = harness_data("routes.json");
    let mut forbidden = Vec::new();
    for profile in profiles["profiles"].as_array().unwrap() {
        forbidden.push(profile["model"].as_str().unwrap());
    }
    for route in routes["routes"].as_array().unwrap() {
        forbidden.push(
            route["endpoint"]
                .as_str()
                .unwrap()
                .split('/')
                .nth(2)
                .unwrap(),
        );
    }
    for prompt in profiles["prompts"].as_object().unwrap().values() {
        forbidden.extend(prompt.as_str().unwrap().split(". ").map(str::trim));
    }

    #[derive(Default)]
    struct Literals(Vec<String>);
    impl<'a> Visit<'a> for Literals {
        fn visit_item_mod(&mut self, item: &'a syn::ItemMod) {
            if !item.attrs.iter().any(|attr|matches!(&attr.meta,syn::Meta::List(l) if l.path.is_ident("cfg") && l.tokens.to_string()=="test")) {
                syn::visit::visit_item_mod(self, item);
            }
        }
        fn visit_lit_str(&mut self, literal: &'a syn::LitStr) {
            self.0.push(literal.value());
        }
        fn visit_lit_byte_str(&mut self, literal: &'a syn::LitByteStr) {
            self.0
                .push(String::from_utf8_lossy(&literal.value()).into_owned());
        }
        fn visit_macro(&mut self, mac: &'a syn::Macro) {
            self.0.push(mac.tokens.to_string());
        }
    }
    let root = Path::new(rsi_common::manifest_dir!()).join("../rsid-providers/src");
    let mut paths = vec![
        root.join("harness_loop.rs"),
        root.join("harness_api/providers/openai_api.rs"),
        root.join("openrouter_spend.rs"),
        root.join("provider_spawn.rs"),
        root.join("../../seedd/src/daemon.rs"),
        root.join("../../seedd/src/launch.rs"),
        root.join("../../seedd/src/model_control.rs"),
        root.join("../../seedd/src/policy.rs"),
        root.join("../../seedd/src/startup_calls.rs"),
    ];
    if root.join("harness_loop").exists() {
        for entry in std::fs::read_dir(root.join("harness_loop")).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|e| e == "rs") && !path.ends_with("tests.rs") {
                paths.push(path);
            }
        }
    }
    let mut hits = vec![];
    for path in paths {
        let mut literals = Literals::default();
        literals.visit_file(&syn::parse_file(&std::fs::read_to_string(&path).unwrap()).unwrap());
        for value in &forbidden {
            if literals.0.iter().any(|lit| lit.contains(value)) {
                hits.push((path.clone(), value));
            }
        }
    }
    assert!(hits.is_empty(), "{hits:#?}");
}

#[test]
fn two_embedded_routes_swap_the_harness_without_environment_credentials_9671() {
    let tmp = disk_scratch();
    let primary = ModelServer::start();
    let alternate = ModelServer::start();
    let mut env = keyed(&primary);
    env.push((
        "SEED_HARNESS_FIXTURE_ALT_URL".into(),
        format!("http://127.0.0.1:{}/api/v1", alternate.port),
    ));
    let mut one = Instance::start_with_env(tmp.path(), "swap", env);
    let checkout = repository(&one.work.join("checkout"));
    let mut client = one.client();
    install_keys(&mut client);
    for (server, data, other_field) in [
        (
            &primary,
            harness_data("profiles.json"),
            "max_completion_tokens",
        ),
        (
            &alternate,
            harness_data("fixture/profiles.json"),
            "max_tokens",
        ),
    ] {
        let profile = &data["profiles"][0];
        let model = profile["model"].as_str().unwrap();
        server.script([Reply::Text("done")]);
        let result: Value = client.read(
            "LaunchSession",
            launch_params("read", &checkout, Some(model)),
        );
        let id = result["session_id"].as_str().unwrap().parse().unwrap();
        let session = settled(&one, &mut client, id, SessionStatus::Completed);
        let sent = server.requests();
        assert_eq!(sent.len(), 1);
        let request = &sent[0];
        assert_eq!(request["model"], model);
        assert!(
            wire_text(request)[0].1.starts_with(
                data["prompts"][profile["prompt"].as_str().unwrap()]
                    .as_str()
                    .unwrap()
            )
        );
        let tools: Vec<_> = request["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| &t["function"]["name"])
            .collect();
        assert_eq!(json!(tools), profile["tools"]);
        assert_eq!(
            request[profile["token_field"].as_str().unwrap()],
            profile["output_tokens"]
        );
        assert!(request.get(other_field).is_none());
        let price = &profile["usd_per_mtok"];
        let expected = (11.0 * price["input"].as_f64().unwrap()
            + 3.0 * price["output"].as_f64().unwrap())
            / 1e6;
        assert!((session.cost_usd.unwrap() - expected).abs() < 1e-10);
    }
    no_call_is_open(&mut client);
    no_cli_ran(&one);
    drop(client);
    assert!(one.stop().success());
    let log = one.stderr();
    assert!(
        log.contains("fixture credential observer installed"),
        "{log}"
    );
    assert!(!log.contains("fixture credential variable read"), "{log}");
}

#[test]
fn invalid_catalog_closes_only_the_harness_9671() {
    let tmp = disk_scratch();
    let server = ModelServer::start();
    let mut env = keyed(&server);
    env.push((
        "SEED_HARNESS_FIXTURE_ALT_URL".into(),
        "http://192.0.2.1/v1".into(),
    ));
    let mut one = Instance::start_with_env(tmp.path(), "invalid", env);
    let checkout = repository(&one.work.join("checkout"));
    let mut client = one.client();
    for profile in harness_data("profiles.json")["profiles"]
        .as_array()
        .unwrap()
    {
        assert_eq!(
            refused(
                &mut client,
                "LaunchSession",
                launch_params("hello", &checkout, profile["model"].as_str())
            ),
            "harness_endpoint_invalid"
        );
    }
    assert!(sessions(&mut client).is_empty());
    assert!(server.requests().is_empty());
    let health = client.call("GetHealthStatus", Value::Null).unwrap();
    assert_eq!(health["provider_harness_available"], false);
    let launched: Value = client.read(
        "LaunchSession",
        json!({"query":"hello","working_dir":checkout,"tags":["seed-test"]}),
    );
    settled(
        &one,
        &mut client,
        launched["session_id"].as_str().unwrap().parse().unwrap(),
        SessionStatus::Completed,
    );
    drop(client);
    assert!(one.stop().success());
}

#[test]
fn shipped_profiles_launch_and_each_turn_records_the_selection_9671() {
    let tmp = disk_scratch();
    let server = ModelServer::start();
    let mut one = Instance::start_with_env(tmp.path(), "catalog", keyed(&server));
    let checkout = repository(&one.work.join("checkout"));
    let mut client = one.client();
    install_keys(&mut client);
    let offered: DiscoveredModels = client.read(
        "DiscoverModels",
        json!({"provider":"Harness","include_capabilities":true}),
    );
    assert_eq!(offered.models.len(), 6);
    assert!(offered.unavailable.is_empty());
    for (position, profile) in harness_data("profiles.json")["profiles"]
        .as_array()
        .unwrap()
        .iter()
        .enumerate()
    {
        let model = profile["model"].as_str().unwrap();
        assert_eq!(
            offered.models[position],
            (model.to_string(), format!("{model} (OpenRouter)"))
        );
        server.script([Reply::Text("done")]);
        let result: Value = client.read(
            "LaunchSession",
            launch_params("hello", &checkout, Some(model)),
        );
        let id = result["session_id"].as_str().unwrap().parse().unwrap();
        settled(&one, &mut client, id, SessionStatus::Completed);
        if position == 0 {
            server.script([Reply::Text("again")]);
            proceed(&mut client, id, "continue");
            settled(&one, &mut client, id, SessionStatus::Completed);
        }
        let rows = events(&mut client, id);
        let selections: Vec<_> = rows
            .iter()
            .filter_map(|e| e.metadata.as_ref()?.get("harness_profile"))
            .collect();
        assert_eq!(
            selections.len(),
            if position == 0 { 2 } else { 1 },
            "{rows:?}"
        );
        for data in selections {
            assert_eq!(data["profile"]["id"], profile["id"]);
            assert_eq!(data["route"]["id"], profile["route"]);
            for kind in ["route", "profile"] {
                assert_eq!(data[kind]["digest"].as_str().unwrap().len(), 64);
            }
        }
    }
    no_cli_ran(&one);
    drop(client);
    assert!(one.stop().success());
}

// #9668: Install an enabled confined `seed-policy` fixture inside `seed_home` for Harness tests.
fn install_harness_policy(seed_home: &Path, script: &str) {
    use std::os::unix::fs::PermissionsExt;

    use rsi_common::seed_policy::SEED_POLICY_SCHEMA_VERSION;
    use rsid_ops::seed_policy_runner::{
        POLICY_BIN_DIR_NAME, POLICY_DIR_NAME, POLICY_EXECUTABLE_NAME, POLICY_GROWN_DIR_NAME,
        POLICY_MANIFEST_FILENAME, SeedPolicyManifestV1, sha256_hex_digest,
    };

    let grown = seed_home.join(POLICY_GROWN_DIR_NAME);
    let policy = grown.join(POLICY_DIR_NAME);
    let bin = policy.join(POLICY_BIN_DIR_NAME);
    std::fs::create_dir_all(&bin).expect("create policy bin dir");
    std::fs::set_permissions(&grown, std::fs::Permissions::from_mode(0o700)).expect("chmod grown");
    std::fs::set_permissions(&policy, std::fs::Permissions::from_mode(0o700))
        .expect("chmod policy");
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).expect("chmod bin");
    let exe = bin.join(POLICY_EXECUTABLE_NAME);
    std::fs::write(&exe, script.as_bytes()).expect("write seed-policy");
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o700))
        .expect("chmod seed-policy");
    let manifest = SeedPolicyManifestV1 {
        schema_version: SEED_POLICY_SCHEMA_VERSION,
        enabled: true,
        executable_sha256: sha256_hex_digest(script.as_bytes()),
        timeout_ms: Some(2000),
    };
    let manifest_path = policy.join(POLICY_MANIFEST_FILENAME);
    std::fs::write(
        &manifest_path,
        serde_json::to_vec_pretty(&manifest).expect("serialize manifest"),
    )
    .expect("write manifest");
    std::fs::set_permissions(&manifest_path, std::fs::Permissions::from_mode(0o600))
        .expect("chmod manifest");
}

// #9668: A root Harness launch that names no model (omitted/null/blank) must be refused
// #9668: `harness_model_required` BEFORE any enabled policy runs and before any session
// #9668: row, sandbox, or provider request exists.
#[test]
fn a_modelless_root_harness_launch_is_refused_before_policy_runs_9668() {
    use rsid_ops::seed_policy_runner::{POLICY_GROWN_DIR_NAME, POLICY_RUNTIME_DIR_NAME};
    use rsid_store::store::Store;

    let tmp = disk_scratch();
    let server = ModelServer::start();
    let mut one = Instance::start_with_env(tmp.path(), "pin-h-nomodel", keyed(&server));
    let checkout = repository(&one.work.join("checkout"));
    let mut client = one.client();

    let runtime_dir = one
        .home
        .join(POLICY_GROWN_DIR_NAME)
        .join(POLICY_RUNTIME_DIR_NAME);
    let sandboxes_dir = one.home.join("sandboxes");

    let assert_zero_side_effects = |client: &mut Client, server: &ModelServer| {
        assert!(
            !runtime_dir.exists(),
            "policy runtime staging dir must never be created before harness_model_required"
        );
        assert!(
            sessions(client).is_empty(),
            "refused model-less Harness launch must leave zero session rows"
        );
        let sandbox_entries: Vec<_> = std::fs::read_dir(&sandboxes_dir)
            .expect("read sandboxes dir")
            .collect::<std::io::Result<Vec<_>>>()
            .expect("list sandboxes dir");
        assert!(
            sandbox_entries.is_empty(),
            "refused model-less Harness launch must create zero sandboxes: {sandbox_entries:?}"
        );
        let ro = Store::open_read_only_observer(&one.home.join("seed.db")).expect("ro observer");
        let custody_rows: i64 = ro
            .conn
            .query_row("SELECT count(*) FROM sandbox_custody_roots", [], |row| {
                row.get(0)
            })
            .expect("count sandbox_custody_roots");
        assert_eq!(
            custody_rows, 0,
            "refused model-less Harness launch must record zero sandbox custody roots"
        );
        assert!(
            server.requests().is_empty(),
            "refused model-less Harness launch must send zero provider requests"
        );
    };

    // #9668: Enabled policy proposing an approved Harness model must never satisfy root model requirement.
    install_harness_policy(
        &one.home,
        &format!(
            "#!/bin/sh\nprintf '{{\"schema_version\":1,\"recommended_model\":\"{MODEL}\"}}\\n'\n"
        ),
    );
    for (label, params) in [
        (
            "omitted",
            json!({
                "query": "omitted model",
                "working_dir": checkout,
                "provider": SessionProvider::Harness,
                "tags": ["seed-test"],
            }),
        ),
        ("null", launch_params("null model", &checkout, None)),
        ("empty", launch_params("empty model", &checkout, Some(""))),
        (
            "whitespace",
            launch_params("blank model", &checkout, Some("   ")),
        ),
    ] {
        assert_eq!(
            refused(&mut client, "LaunchSession", params),
            "harness_model_required",
            "model={label} must be refused harness_model_required before policy runs"
        );
        assert_zero_side_effects(&mut client, &server);
    }

    // #9668: Enabled failing policy (`exit 99`) proves policy subprocess is never executed at all.
    install_harness_policy(&one.home, "#!/bin/sh\nexit 99\n");
    assert_eq!(
        refused(
            &mut client,
            "LaunchSession",
            launch_params("must not run policy", &checkout, None),
        ),
        "harness_model_required"
    );
    assert_zero_side_effects(&mut client, &server);

    no_cli_ran(&one);
    drop(client);
    assert!(one.stop().success(), "{}", one.stderr());
}

// #9668 Blocker 5: Pinned Harness root and unpinned Harness child launches write and
// #9668 read the same durable pin provenance across a daemon restart.
#[test]
fn a_harness_session_and_child_preserve_durable_pin_provenance_across_restart_9668() {
    use rsi_common::seed_policy::ERR_POLICY_PINNED_OVERRIDE_REFUSED;
    use rsid_store::store::Store;

    const SWITCHED_MODEL: &str = "qwen/qwen3.8-flash";

    let tmp = disk_scratch();
    let server = ModelServer::start();
    let view = tmp.path().join("pin-h").join("peer-cgroup");
    std::fs::create_dir_all(view.parent().expect("parent")).expect("instance directory");
    let operator = "0::/\n";
    std::fs::write(&view, operator).expect("peer cgroup");
    let mut one = Instance::start_with_env(tmp.path(), "pin-h", keyed(&server));
    one.install_provider(PARENT);
    let checkout = repository(&one.work.join("checkout"));
    let mut client = one.client();

    let launched: Value = client.read(
        "LaunchSession",
        json!({ "query": "parent", "working_dir": checkout, "tags": ["seed-test"] }),
    );
    let parent_root = one
        .home
        .join("sandboxes")
        .join(launched["session_id"].as_str().unwrap());
    let token = wait_for("the parent's token", || {
        std::fs::read_to_string(parent_root.join("parent-token")).ok()
    });
    let invocation = std::fs::read_to_string(parent_root.join("parent-inv")).expect("invocation");
    let prefix = format!("{}{invocation}-", rsi_common::identity::WORKER_UNIT_PREFIX);
    let unit = wait_for("the parent's unit", || {
        one.stderr().lines().find_map(|line| {
            let rest = &line[line.find(&prefix)?..];
            Some(rest[..rest.find(".scope")? + ".scope".len()].to_string())
        })
    });
    let worker = format!("0::/{}/{unit}\n", rsi_common::identity::SLICE_WORKERS);
    let parent = launched["session_id"].as_str().expect("parent id");
    let changed = rusqlite::Connection::open(one.home.join("seed.db"))
        .and_then(|db| {
            db.busy_timeout(Duration::from_secs(10))?;
            db.execute(
                "UPDATE sessions SET provider = 'Harness' WHERE id = ?1",
                [parent],
            )
        })
        .expect("mark parent Harness");
    assert_eq!(changed, 1);
    install_keys(&mut client);

    install_harness_policy(&one.home, "#!/bin/sh\nprintf '{\"schema_version\":1}\\n'\n");

    // #9668: 1. Pinned Harness root launch writes `(true, false)`.
    server.script([Reply::Text("pinned-t1")]);
    let pinned_id = launch(&mut client, "pinned harness root", &checkout);
    let pinned_row = settled(&one, &mut client, pinned_id, SessionStatus::Completed);
    assert_eq!(pinned_row.model.as_deref(), Some(MODEL));

    // #9668: 2. Harness child launch with agent-supplied MODEL writes `(false, false)`.
    server.script([Reply::Text("child-t1")]);
    std::fs::write(&view, &worker).expect("worker cgroup");
    let mut stream = std::os::unix::net::UnixStream::connect(&one.socket).expect("connect");
    let req = RpcRequest {
        jsonrpc: "2.0".into(),
        id: Some(json!(1)),
        method: "AgentSpawnChild".into(),
        params: json!({
            "query": "harness child work",
            "model": MODEL,
            "kind": "Task",
            "idempotency_key": "harness-pin-child-1",
        }),
        session_token: Some(token.into()),
        operator_key: None,
    };
    writeln!(stream, "{}", serde_json::to_string(&req).expect("json")).expect("send");
    let mut reply_line = String::new();
    BufReader::new(stream)
        .read_line(&mut reply_line)
        .expect("reply");
    std::fs::write(&view, operator).expect("operator cgroup");
    let spawn_resp: RpcResponse = serde_json::from_str(reply_line.trim()).expect("response");
    let child_id: Uuid = spawn_resp.result.expect("harness child spawn")["session_id"]
        .as_str()
        .and_then(|id| id.parse().ok())
        .expect("child id");
    let child_row = settled(&one, &mut client, child_id, SessionStatus::Completed);
    assert_eq!(child_row.model.as_deref(), Some(MODEL));

    // #9668: Verify durable pin flags in SQLite before restart.
    {
        let ro = Store::open_read_only_observer(&one.home.join("seed.db")).expect("ro observer");
        let p_prov = ro
            .get_session_launch_provenance(pinned_id)
            .expect("read pinned prov")
            .expect("pinned prov");
        assert_eq!(p_prov.model_pinned_by_operator, Some(true));
        assert_eq!(p_prov.effort_pinned_by_operator, Some(false));
        let c_prov = ro
            .get_session_launch_provenance(child_id)
            .expect("read child prov")
            .expect("child prov");
        assert_eq!(c_prov.model_pinned_by_operator, Some(false));
        assert_eq!(c_prov.effort_pinned_by_operator, Some(false));
    }

    std::fs::write(parent_root.join("parent-release"), "go\n").expect("release parent");
    drop(client);
    assert!(one.stop().success(), "{}", one.stderr());

    // #9668: Real daemon restart; post-restart policy recommends SWITCHED_MODEL for every turn.
    one.spawn();
    std::fs::write(&view, operator).expect("operator cgroup");
    install_harness_policy(
        &one.home,
        &format!(
            "#!/bin/sh\nprintf '{{\"schema_version\":1,\"recommended_model\":\"{SWITCHED_MODEL}\"}}\\n'\n"
        ),
    );
    let mut client = one.client();
    let reqs_before_restart_turns = server.requests().len();
    assert_eq!(reqs_before_restart_turns, 2);

    // #9668, #9679: Pinned Harness root keeps its pin; the override is recorded, not refused.
    server.script([Reply::Text("pinned-t2")]);
    proceed(&mut client, pinned_id, "pinned turn 2");
    let pinned_t2 = settled(&one, &mut client, pinned_id, SessionStatus::Completed);
    assert_eq!(pinned_t2.model.as_deref(), Some(MODEL));
    assert_eq!(server.requests().len(), reqs_before_restart_turns + 1);
    assert_eq!(
        server.requests().last().expect("pinned t2 req")["model"],
        MODEL
    );
    let recorded: Vec<Value> = events(&mut client, pinned_id)
        .iter()
        .filter_map(|event| event.metadata.as_ref()?.get("policy_failure"))
        .map(|failure| failure["code"].clone())
        .collect();
    assert_eq!(recorded, [json!(ERR_POLICY_PINNED_OVERRIDE_REFUSED)]);

    // #9668: Harness child switches cleanly to SWITCHED_MODEL across restart.
    server.script([Reply::Text("child-t2")]);
    proceed(&mut client, child_id, "child turn 2");
    let child_t2 = settled(&one, &mut client, child_id, SessionStatus::Completed);
    assert_eq!(child_t2.model.as_deref(), Some(SWITCHED_MODEL));
    assert_eq!(
        server.requests().last().expect("child t2 req")["model"],
        SWITCHED_MODEL
    );

    drop(client);
    assert!(one.stop().success(), "{}", one.stderr());
}

// #9671: recovery after an empty length stop and final-answer retry carry the profile's recovery cap on the wire while smaller-capped profiles stay bounded on every call.
#[test]
fn length_stop_recovery_and_final_answer_retry_use_profile_caps_9671() {
    let tmp = disk_scratch();
    let primary = ModelServer::start();
    let alternate = ModelServer::start();
    let mut env = keyed(&primary);
    env.push((
        "SEED_HARNESS_FIXTURE_ALT_URL".into(),
        format!("http://127.0.0.1:{}/api/v1", alternate.port),
    ));
    let mut one = Instance::start_with_env(tmp.path(), "recovery-cap", env);
    let checkout = repository(&one.work.join("checkout"));
    let mut client = one.client();
    install_keys(&mut client);

    let shipped = harness_data("profiles.json");
    let shipped_profile = &shipped["profiles"][0];
    let shipped_model = shipped_profile["model"].as_str().unwrap();
    let shipped_field = shipped_profile["token_field"].as_str().unwrap();
    primary.script([
        Reply::EmptyLengthStop,
        Reply::EmptyLengthStop,
        Reply::EmptyLengthStop,
        Reply::Text("recovered"),
    ]);
    let shipped_launch: Value = client.read(
        "LaunchSession",
        launch_params("finish the task", &checkout, Some(shipped_model)),
    );
    let shipped_id = shipped_launch["session_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    settled(&one, &mut client, shipped_id, SessionStatus::Completed);
    let shipped_sent = primary.requests();
    assert_eq!(shipped_sent.len(), 4, "{shipped_sent:#?}");
    assert_eq!(
        shipped_sent[0][shipped_field],
        shipped_profile["output_tokens"]
    );
    assert_eq!(shipped_sent[1][shipped_field], json!(32_768));
    assert_eq!(shipped_sent[2][shipped_field], json!(32_768));
    assert_eq!(shipped_sent[3][shipped_field], json!(32_768));
    assert!(shipped_sent[3].get("tools").is_none());

    let fixture = harness_data("fixture/profiles.json");
    let fixture_profile = &fixture["profiles"][0];
    let fixture_model = fixture_profile["model"].as_str().unwrap();
    let fixture_field = fixture_profile["token_field"].as_str().unwrap();
    let fixture_cap = &fixture_profile["output_tokens"];
    alternate.script([
        Reply::EmptyLengthStop,
        Reply::EmptyLengthStop,
        Reply::EmptyLengthStop,
        Reply::Text("bounded"),
    ]);
    let fixture_launch: Value = client.read(
        "LaunchSession",
        launch_params("finish bounded", &checkout, Some(fixture_model)),
    );
    let fixture_id = fixture_launch["session_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    settled(&one, &mut client, fixture_id, SessionStatus::Completed);
    let fixture_sent = alternate.requests();
    assert_eq!(fixture_sent.len(), 4, "{fixture_sent:#?}");
    for (idx, req) in fixture_sent.iter().enumerate() {
        assert_eq!(req[fixture_field], *fixture_cap, "request {idx}");
        assert!(req.get("max_tokens").is_none(), "request {idx}");
    }
    assert!(fixture_sent[3].get("tools").is_none());

    no_call_is_open(&mut client);
    no_cli_ran(&one);
    drop(client);
    assert!(one.stop().success(), "{}", one.stderr());
}
