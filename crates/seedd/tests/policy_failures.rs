//! #9679: one bad policy must not stop all work. Only tampering refuses a turn;
//! every other policy failure runs the turn as if no policy were installed and
//! records one typed event on the session and one line in the daemon log.

mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

use rsi_common::rpc::ConversationBatchResponse;
use rsi_common::seed_policy::{
    ERR_POLICY_EXECUTION_FAILED, ERR_POLICY_INTEGRITY_REFUSED, ERR_POLICY_OUTPUT_TOO_LARGE,
    ERR_POLICY_PINNED_OVERRIDE_REFUSED, ERR_POLICY_PLAN_INVALID, ERR_POLICY_TIMEOUT,
    SEED_POLICY_SCHEMA_VERSION, SEED_POLICY_TAIL_START,
};
use rsi_common::types::{EventType, Session, SessionProvider, SessionStatus};
use rsid_ops::seed_policy_runner::{
    POLICY_BIN_DIR_NAME, POLICY_DIR_NAME, POLICY_EXECUTABLE_NAME, POLICY_GROWN_DIR_NAME,
    POLICY_MANIFEST_FILENAME, POLICY_RUNTIME_DIR_NAME, SeedPolicyManifestV1, sha256_hex_digest,
};
use serde_json::{Value, json};
use support::{Client, Instance, scratch};
use uuid::Uuid;

const LOG_LINE: &str = "turn policy failed";

/// A stand-in `claude` recording each call's model, effort and prompt. A prompt
/// holding `HOLD_TURN` keeps the turn open until `release` appears.
const STUB: &str = r#"#!/bin/sh
set -eu
dir="$(dirname "$0")"
n=$(($(cat "$dir/calls" 2>/dev/null || echo 0) + 1))
echo "$n" > "$dir/calls"
native="native-fail-$n"
model=""
effort=""
prev=""
last=""
for arg in "$@"; do
  if [ "$prev" = "--resume" ]; then native="$arg"; fi
  if [ "$prev" = "--model" ]; then model="$arg"; fi
  if [ "$prev" = "--effort" ]; then effort="$arg"; fi
  case "$arg" in
    --resume=*) native="${arg#--resume=}";;
    --model=*) model="${arg#--model=}";;
    --effort=*) effort="${arg#--effort=}";;
  esac
  prev="$arg"
  last="$arg"
done
if [ "$last" = "--" ]; then
  prompt="$(cat)"
else
  prompt="$last"
fi
printf '%s' "$model" > "$dir/model-$n.txt"
printf '%s' "$effort" > "$dir/effort-$n.txt"
printf '%s' "$prompt" > "$dir/prompt-$n.txt"
printf '{"type":"system","subtype":"init","session_id":"%s","model":"%s","claude_code_version":"0.0.0-fake"}\n' "$native" "${model:-fake-model}"
printf '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"ack-%s"}]}}\n' "$n"
case "$prompt" in
  *HOLD_TURN*)
    printf '%s' "${SEED_SESSION_TOKEN:-}" > "$dir/token"
    printf '%s' "${SEED_MODEL_INVOCATION_ID:-}" > "$dir/inv"
    while [ ! -e "$dir/release" ]; do [ -d "$dir" ] || exit 1; sleep 0.05; done
    ;;
esac
printf '{"type":"result","subtype":"success","is_error":false,"duration_ms":5,"num_turns":1,"total_cost_usd":0.01,"result":"done","session_id":"%s"}\n' "$native"
"#;

fn run_unfenced(client: &mut Client) {
    client
        .call(
            "UpdateDaemonConfig",
            json!({ "field": "worker_fs_isolation", "value": "off" }),
        )
        .expect("worker_fs_isolation off");
}

fn install_policy(seed_home: &Path, script: &str, timeout_ms: u64) {
    let grown = seed_home.join(POLICY_GROWN_DIR_NAME);
    let policy = grown.join(POLICY_DIR_NAME);
    let bin = policy.join(POLICY_BIN_DIR_NAME);
    fs::create_dir_all(&bin).expect("create policy bin dir");
    for dir in [&grown, &policy, &bin] {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).expect("chmod policy dir");
    }
    let exe = bin.join(POLICY_EXECUTABLE_NAME);
    fs::write(&exe, script.as_bytes()).expect("write seed-policy");
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).expect("chmod seed-policy");
    let manifest = SeedPolicyManifestV1 {
        schema_version: SEED_POLICY_SCHEMA_VERSION,
        enabled: true,
        executable_sha256: sha256_hex_digest(script.as_bytes()),
        timeout_ms: Some(timeout_ms),
    };
    let manifest_path = policy.join(POLICY_MANIFEST_FILENAME);
    fs::write(
        &manifest_path,
        serde_json::to_vec(&manifest).expect("serialize manifest"),
    )
    .expect("write manifest");
    fs::set_permissions(&manifest_path, fs::Permissions::from_mode(0o600)).expect("chmod manifest");
}

fn plan_script(plan: &str) -> String {
    format!("#!/bin/sh\nprintf '%s\\n' '{plan}'\n")
}

fn provider_calls(instance: &Instance) -> u32 {
    fs::read_to_string(instance.bin.join("calls"))
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
}

fn read_bin_file(instance: &Instance, name: &str) -> String {
    fs::read_to_string(instance.bin.join(name))
        .unwrap_or_else(|err| panic!("missing {name}: {err}"))
}

fn completed(client: &mut Client, session_id: Uuid) -> Session {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let session: Session = client.read("GetSession", json!({ "session_id": session_id }));
        if session.status == SessionStatus::Completed {
            return session;
        }
        assert!(
            Instant::now() < deadline,
            "timed out on {session_id}: {:?} {:?}",
            session.status,
            session.stop_reason
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// `(code, detail)` of every policy failure event of the session.
fn policy_failures(client: &mut Client, session_id: Uuid) -> Vec<(String, String)> {
    policy_events(client, session_id)
        .into_iter()
        .map(|(_, failure)| {
            (
                failure["code"].as_str().expect("code").to_string(),
                failure["detail"].as_str().expect("detail").to_string(),
            )
        })
        .collect()
}

/// `(content, policy_failure metadata)` of every policy failure event.
fn policy_events(client: &mut Client, session_id: Uuid) -> Vec<(String, Value)> {
    let batch: ConversationBatchResponse = client.read(
        "GetConversationsSince",
        json!({ "requests": [{ "session_id": session_id, "since_sequence": null }] }),
    );
    batch
        .conversations
        .into_iter()
        .next()
        .expect("conversation entry")
        .events
        .iter()
        .filter_map(|event| {
            let failure = event.metadata.as_ref()?.get("policy_failure")?;
            assert_eq!(event.event_type, EventType::System, "{event:?}");
            Some((event.content.clone(), failure.clone()))
        })
        .collect()
}

fn launch(client: &mut Client, params: &Value) -> Uuid {
    let launched: Value = client
        .call("LaunchSession", params.clone())
        .expect("LaunchSession must run");
    launched["session_id"]
        .as_str()
        .and_then(|id| id.parse().ok())
        .expect("session id")
}

/// What one turn gave the provider and left on the session row.
#[derive(Debug, PartialEq, Eq)]
struct Ran {
    model: String,
    effort: String,
    prompt: String,
    row_model: Option<String>,
    row_effort: Option<String>,
}

fn ran(instance: &Instance, client: &mut Client, session_id: Uuid) -> Ran {
    let row = completed(client, session_id);
    let call = provider_calls(instance);
    Ran {
        model: read_bin_file(instance, &format!("model-{call}.txt")),
        effort: read_bin_file(instance, &format!("effort-{call}.txt")),
        prompt: read_bin_file(instance, &format!("prompt-{call}.txt")),
        row_model: row.model,
        row_effort: row.effort,
    }
}

fn proceed(client: &mut Client, session_id: Uuid) {
    client
        .call(
            "ContinueSession",
            json!({ "session_id": session_id, "query": "Second turn." }),
        )
        .expect("ContinueSession must run");
}

fn params(work: &Path, model: Option<&str>, effort: Option<&str>) -> Value {
    json!({
        "query": "First turn.",
        "working_dir": work,
        "provider": SessionProvider::Claude,
        "model": model,
        "effort": effort,
        "tags": ["policy-fail"],
    })
}

/// No staged image, no policy cwd and no process of a finished policy run.
fn assert_nothing_left(instance: &Instance) {
    let runtime = instance
        .home
        .join(POLICY_GROWN_DIR_NAME)
        .join(POLICY_RUNTIME_DIR_NAME);
    if runtime.exists() {
        let leftover: Vec<_> = fs::read_dir(&runtime)
            .expect("read .policy-runtime")
            .map(|entry| entry.expect("entry").file_name())
            .collect();
        assert!(leftover.is_empty(), "staging left behind: {leftover:?}");
    }
    #[cfg(target_os = "linux")]
    {
        let staged = runtime.display().to_string();
        let marker = sleep_marker();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let alive: Vec<String> = fs::read_dir("/proc")
                .expect("read /proc")
                .filter_map(|entry| fs::read(entry.ok()?.path().join("cmdline")).ok())
                .map(|raw| String::from_utf8_lossy(&raw).replace('\0', " "))
                .filter(|line| line.contains(&staged) || line.contains(&marker))
                .collect();
            if alive.is_empty() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "policy processes left: {alive:?}"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

struct Case<'a> {
    name: &'a str,
    script: String,
    timeout_ms: u64,
    model: Option<&'a str>,
    effort: Option<&'a str>,
    code: &'a str,
    detail: &'a str,
    /// Damage done to the installed policy after `install_policy`.
    after_install: fn(&Path),
}

impl<'a> Case<'a> {
    fn new(name: &'a str, script: impl Into<String>, code: &'a str, detail: &'a str) -> Self {
        Self {
            name,
            script: script.into(),
            timeout_ms: 2000,
            model: Some("claude-sonnet-5"),
            effort: Some("high"),
            code,
            detail,
            after_install: |_| {},
        }
    }

    fn unpinned(mut self) -> Self {
        (self.model, self.effort) = (None, None);
        self
    }
}

/// A launch and a resumed turn under a failing policy must give the provider
/// exactly what the same two turns give it with no policy at all.
fn assert_runs_plain(case: &Case<'_>) {
    if support::skip_if_already_seatbelt_confined(case.name) {
        return;
    }
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let mut one = Instance::start(&base, case.name);
    one.install_provider(STUB);
    let mut client = one.client();
    run_unfenced(&mut client);
    let params = params(&one.work, case.model, case.effort);

    let plain_id = launch(&mut client, &params);
    let plain_first = ran(&one, &mut client, plain_id);
    proceed(&mut client, plain_id);
    let plain_second = ran(&one, &mut client, plain_id);
    assert_eq!(policy_failures(&mut client, plain_id), vec![]);

    install_policy(&one.home, &case.script, case.timeout_ms);
    (case.after_install)(&one.home);

    let failed_id = launch(&mut client, &params);
    assert_eq!(ran(&one, &mut client, failed_id), plain_first);
    let events = policy_failures(&mut client, failed_id);
    assert_eq!(events.len(), 1, "one event for the launch: {events:?}");
    proceed(&mut client, failed_id);
    assert_eq!(ran(&one, &mut client, failed_id), plain_second);
    let events = policy_failures(&mut client, failed_id);
    assert_eq!(events.len(), 2, "one event per turn: {events:?}");
    for (code, detail) in &events {
        assert_eq!(code, case.code, "{detail}");
        assert!(detail.contains(case.detail), "{detail}");
    }
    assert_eq!(provider_calls(&one), 4);
    let logged = one
        .stderr()
        .lines()
        .filter(|l| l.contains(LOG_LINE))
        .count();
    assert_eq!(logged, 2, "one log line per failed run:\n{}", one.stderr());
    assert_nothing_left(&one);
    let grown = one.home.join(POLICY_GROWN_DIR_NAME);
    fs::set_permissions(&grown, fs::Permissions::from_mode(0o700)).expect("chmod grown");

    drop(client);
    assert!(one.stop().success());
}

/// A `sleep` argument no other process of this run has.
fn sleep_marker() -> String {
    format!("31.{}", std::process::id())
}

#[test]
fn a_crashed_policy_runs_the_plain_turn() {
    assert_runs_plain(&Case::new(
        "f-crash",
        "#!/bin/sh\nkill -KILL $$\n",
        ERR_POLICY_EXECUTION_FAILED,
        "signal",
    ));
}

#[test]
fn a_timed_out_policy_runs_the_plain_turn() {
    let marker = sleep_marker();
    let mut case = Case::new(
        "f-time",
        format!("#!/bin/sh\nsleep {marker} &\nsleep {marker}\n"),
        ERR_POLICY_TIMEOUT,
        "timed out",
    );
    case.timeout_ms = 200;
    assert_runs_plain(&case);
}

#[test]
fn a_non_zero_policy_exit_runs_the_plain_turn() {
    assert_runs_plain(&Case::new(
        "f-exit",
        "#!/bin/sh\necho boom >&2\nexit 17\n",
        ERR_POLICY_EXECUTION_FAILED,
        "17",
    ));
}

#[test]
fn a_silent_policy_runs_the_plain_turn() {
    assert_runs_plain(&Case::new(
        "f-quiet",
        "#!/bin/sh\nexit 0\n",
        ERR_POLICY_PLAN_INVALID,
        "printed nothing",
    ));
}

#[test]
fn unparseable_policy_output_runs_the_plain_turn() {
    assert_runs_plain(&Case::new(
        "f-json",
        "#!/bin/sh\nprintf 'not-json\\n'\n",
        ERR_POLICY_PLAN_INVALID,
        "JSON",
    ));
}

#[test]
fn oversized_policy_output_runs_the_plain_turn() {
    assert_runs_plain(&Case::new(
        "f-big",
        "#!/bin/sh\ndd if=/dev/zero bs=1024 count=70 2>/dev/null | tr '\\0' 'x'\n",
        ERR_POLICY_OUTPUT_TOO_LARGE,
        "limit",
    ));
}

#[test]
fn a_plan_against_a_pin_is_dropped_whole() {
    let mut case = Case::new(
        "f-pin",
        plan_script(
            r#"{"schema_version":1,"recommended_model":"claude-opus-4-8","recommended_effort":"low","tail_guidance":"never applied"}"#,
        ),
        ERR_POLICY_PINNED_OVERRIDE_REFUSED,
        "recommended_model",
    );
    case.effort = None;
    assert_runs_plain(&case);
}

#[test]
fn a_plan_naming_an_unoffered_model_is_dropped_whole() {
    assert_runs_plain(
        &Case::new(
            "f-model",
            plan_script(
                r#"{"schema_version":1,"recommended_model":"gpt-6-sol","recommended_effort":"low","tail_guidance":"never applied"}"#,
            ),
            ERR_POLICY_PLAN_INVALID,
            "recommended_model",
        )
        .unpinned(),
    );
}

#[test]
fn a_plan_naming_an_unsupported_effort_is_dropped_whole() {
    assert_runs_plain(
        &Case::new(
            "f-effort",
            plan_script(
                r#"{"schema_version":1,"recommended_model":"claude-sonnet-5","recommended_effort":"ultra","tail_guidance":"never applied"}"#,
            ),
            ERR_POLICY_PLAN_INVALID,
            "effort",
        )
        .unpinned(),
    );
}

/// A fault while staging the verified image is not tampering.
#[test]
fn a_policy_that_cannot_be_staged_runs_the_plain_turn() {
    let mut case = Case::new(
        "f-stage",
        plan_script(r#"{"schema_version":1}"#),
        ERR_POLICY_EXECUTION_FAILED,
        ".policy-runtime",
    );
    case.after_install = |home| {
        let grown = home.join(POLICY_GROWN_DIR_NAME);
        fs::set_permissions(&grown, fs::Permissions::from_mode(0o500)).expect("chmod grown");
    };
    assert_runs_plain(&case);
}

/// The project is a subdirectory and the launch workspace is the repository
/// root above it, so the store refuses the recall the plan asks for.
#[cfg(target_os = "linux")]
#[test]
fn a_plan_asking_for_refused_recall_is_dropped_whole() {
    let scratch = support::disk_scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let mut one = Instance::start(&base, "f-recall");
    one.install_provider(STUB);
    let mut client = one.client();
    run_unfenced(&mut client);
    let checkout = support::repository(&one.work.join("checkout"));
    let service = checkout.join("service");
    fs::create_dir_all(&service).expect("project directory");
    let project: rsi_common::types::Project = client.read(
        "CreateProject",
        json!({ "name": "recall", "path": service }),
    );
    install_policy(
        &one.home,
        &plan_script(
            r#"{"schema_version":1,"recommended_model":"claude-sonnet-5","recall_limit":4,"tail_guidance":"never applied"}"#,
        ),
        2000,
    );
    let mut request = params(&checkout, None, None);
    request["project_id"] = json!(project.id);
    let id = launch(&mut client, &request);
    let first = ran(&one, &mut client, id);
    assert_eq!(
        (first.model.as_str(), first.prompt.as_str()),
        ("", "First turn.")
    );
    proceed(&mut client, id);
    let second = ran(&one, &mut client, id);
    assert_eq!(
        (second.model.as_str(), second.prompt.as_str()),
        ("", "Second turn.")
    );
    let events = policy_failures(&mut client, id);
    assert_eq!(events.len(), 2, "one event per turn: {events:?}");
    assert!(
        events
            .iter()
            .all(|(code, detail)| code == ERR_POLICY_PLAN_INVALID && detail.contains("recall")),
        "{events:?}"
    );
    drop(client);
    assert!(one.stop().success());
}

#[test]
fn a_tampered_policy_still_refuses() {
    if support::skip_if_already_seatbelt_confined("f-tamper") {
        return;
    }
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let mut one = Instance::start(&base, "f-tamper");
    one.install_provider(STUB);
    let mut client = one.client();
    run_unfenced(&mut client);
    let request = params(&one.work, None, None);
    let id = launch(&mut client, &request);
    completed(&mut client, id);

    install_policy(&one.home, &plan_script(r#"{"schema_version":1}"#), 2000);
    let exe = one
        .home
        .join(POLICY_GROWN_DIR_NAME)
        .join(POLICY_DIR_NAME)
        .join(POLICY_BIN_DIR_NAME)
        .join(POLICY_EXECUTABLE_NAME);
    fs::write(&exe, "#!/bin/sh\nexit 0\n").expect("tamper");

    for (method, params) in [
        ("LaunchSession", request),
        (
            "ContinueSession",
            json!({ "session_id": id, "query": "Second turn." }),
        ),
    ] {
        let error = client
            .call(method, params)
            .expect_err("tampering must refuse");
        assert_eq!(
            error.data.as_ref().map(|data| &data["code"]),
            Some(&json!(ERR_POLICY_INTEGRITY_REFUSED)),
            "{error:?}"
        );
    }
    assert_eq!(provider_calls(&one), 1);
    let sessions: Vec<Session> = client.read("ListSessions", Value::Null);
    assert_eq!(sessions.len(), 1);
    assert_eq!(policy_failures(&mut client, id), vec![]);
    assert_nothing_left(&one);
    drop(client);
    assert!(one.stop().success());
}

#[test]
fn a_valid_plan_still_applies() {
    if support::skip_if_already_seatbelt_confined("f-valid") {
        return;
    }
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let mut one = Instance::start(&base, "f-valid");
    one.install_provider(STUB);
    let mut client = one.client();
    run_unfenced(&mut client);
    install_policy(
        &one.home,
        &plan_script(
            r#"{"schema_version":1,"recommended_model":"claude-sonnet-5","recommended_effort":"low","tail_guidance":"applied"}"#,
        ),
        2000,
    );
    let id = launch(&mut client, &params(&one.work, None, None));
    let first = ran(&one, &mut client, id);
    assert_eq!(first.model, "claude-sonnet-5");
    assert_eq!(first.effort, "low");
    assert!(first.prompt.contains(SEED_POLICY_TAIL_START), "{first:?}");
    assert_eq!(policy_failures(&mut client, id), vec![]);
    assert!(!one.stderr().contains(LOG_LINE), "{}", one.stderr());
    assert_nothing_left(&one);
    drop(client);
    assert!(one.stop().success());
}

/// `AgentSpawnChild` is the third place a turn evaluates the policy.
/// A daemon with one root turn held open, and the worker calls that root makes.
#[cfg(target_os = "linux")]
struct Family {
    one: Instance,
    client: Client,
    /// The peer cgroup the daemon sees: the operator's, except during a call.
    view: std::path::PathBuf,
    root: Uuid,
    token: String,
    unit: String,
}

#[cfg(target_os = "linux")]
impl Family {
    fn start(base: &Path, name: &str) -> Self {
        let view = base.join(name).join("peer-cgroup");
        fs::create_dir_all(view.parent().expect("parent")).expect("instance dir");
        fs::write(&view, "0::/\n").expect("peer cgroup");
        let (one, mut client) = start(base, name);
        let checkout = support::repository(&one.work.join("child-repo"));
        let mut request = params(&checkout, Some("claude-sonnet-5"), Some("high"));
        request["query"] = json!("HOLD_TURN root");
        let root = launch(&mut client, &request);
        let deadline = Instant::now() + Duration::from_secs(30);
        let (token, unit) = loop {
            let token = fs::read_to_string(one.bin.join("token")).unwrap_or_default();
            let invocation = fs::read_to_string(one.bin.join("inv")).unwrap_or_default();
            let prefix = format!("{}{invocation}-", rsi_common::identity::WORKER_UNIT_PREFIX);
            let unit = one.stderr().lines().find_map(|line| {
                let rest = &line[line.find(&prefix)?..];
                Some(rest[..rest.find(".scope")? + ".scope".len()].to_string())
            });
            if let Some(unit) = unit
                && token.len() == 64
                && !invocation.is_empty()
            {
                break (token, unit);
            }
            assert!(Instant::now() < deadline, "no live root:\n{}", one.stderr());
            std::thread::sleep(Duration::from_millis(25));
        };
        Self {
            one,
            client,
            view,
            root,
            token,
            unit,
        }
    }

    fn call_as_root(
        &self,
        method: &str,
        params: Value,
    ) -> Result<Value, rsi_common::rpc::RpcError> {
        use std::io::{BufRead, BufReader, Write};

        let slice = rsi_common::identity::SLICE_WORKERS;
        fs::write(&self.view, format!("0::/{slice}/{}\n", self.unit)).expect("worker cgroup");
        let mut stream =
            std::os::unix::net::UnixStream::connect(&self.one.socket).expect("connect");
        let request = rsi_common::rpc::RpcRequest {
            jsonrpc: "2.0".into(),
            id: Some(json!(1)),
            method: method.into(),
            params,
            session_token: Some(self.token.clone().into()),
            operator_key: None,
        };
        writeln!(stream, "{}", serde_json::to_string(&request).expect("json")).expect("send");
        let mut reply = String::new();
        BufReader::new(stream).read_line(&mut reply).expect("reply");
        fs::write(&self.view, "0::/\n").expect("operator cgroup");
        let response: rsi_common::rpc::RpcResponse =
            serde_json::from_str(reply.trim()).expect("response");
        match response.error {
            Some(error) => Err(error),
            None => Ok(response.result.expect("result")),
        }
    }

    fn spawn_child(&self, key: &str) -> Result<Uuid, rsi_common::rpc::RpcError> {
        let spawned = self.call_as_root(
            "AgentSpawnChild",
            json!({
                "query": "Child turn.",
                "model": "claude-opus-4-8",
                "effort": "low",
                "kind": "Task",
                "idempotency_key": key,
            }),
        )?;
        Ok(spawned["session_id"]
            .as_str()
            .and_then(|id| id.parse().ok())
            .expect("child id"))
    }

    /// A child that started and failed. Its one proof of a start is a real
    /// event, stored after the same diagnostic an unstarted child has.
    fn started_child(&self) -> Uuid {
        let child = Uuid::new_v4();
        let store = store(&self.one);
        let now = chrono::Utc::now();
        store
            .conn
            .execute(
                "INSERT INTO sessions
                 (id, status, session_kind, provider, query, working_dir, parent_id, created_at, updated_at)
                 VALUES (?1, 'Failed', 'Standard', 'Claude', 'started', ?2, ?3, ?4, ?4)",
                rusqlite::params![
                    child.to_string(),
                    self.one.work.to_string_lossy(),
                    self.root.to_string(),
                    now.to_rfc3339(),
                ],
            )
            .expect("insert a started child");
        for (sequence, metadata) in [
            (
                1,
                Some(json!({ "policy_failure": { "code": "c", "detail": "d" } })),
            ),
            (2, None),
        ] {
            store
                .insert_event(&rsi_common::types::ConversationEvent {
                    id: 0,
                    session_id: child,
                    sequence,
                    event_type: EventType::System,
                    role: None,
                    content: "event".into(),
                    tool_name: None,
                    tool_input: None,
                    created_at: now,
                    offload_id: None,
                    tool_use_id: None,
                    metadata: metadata.map(Box::new),
                })
                .expect("insert its events");
        }
        child
    }

    /// A child whose policy exits 17 and whose launch then fails before any
    /// provider starts: a `Failed` row with nothing on it but the diagnostic.
    fn unstarted_child(&mut self) -> Uuid {
        install_policy(&self.one.home, "#!/bin/sh\nexit 17\n", 2000);
        damage_store(
            &self.one,
            "CREATE TRIGGER refuse_provenance BEFORE INSERT ON seed_session_launch_provenance
             BEGIN SELECT RAISE(ABORT, 'refused by the test'); END",
        );
        let calls = provider_calls(&self.one);
        self.spawn_child("policy-fail-unstarted")
            .expect_err("the provenance write must fail the launch");
        damage_store(&self.one, "DROP TRIGGER refuse_provenance");
        assert_eq!(provider_calls(&self.one), calls, "no provider may start");
        let (id, error_class): (String, String) = store(&self.one)
            .conn
            .query_row(
                "SELECT s.id, mi.error_class FROM sessions s
                 JOIN model_invocations mi ON mi.id = s.model_invocation_id
                 WHERE s.parent_id = ?1 AND s.status = 'Failed'",
                [self.root.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("the failed child row");
        assert_eq!(error_class, "provider_unavailable");
        let child = id.parse().expect("child id");
        let events = policy_failures(&mut self.client, child);
        assert_eq!(events.len(), 1, "{events:?}");
        child
    }

    fn finish(mut self) {
        fs::write(self.one.bin.join("release"), "go\n").expect("release root");
        completed(&mut self.client, self.root);
        drop(self.client);
        assert!(self.one.stop().success());
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_failed_policy_does_not_stop_a_child_spawn() {
    let scratch = support::disk_scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let mut family = Family::start(&base, "f-child");
    install_policy(&family.one.home, "#!/bin/sh\nexit 17\n", 2000);
    let child = family
        .spawn_child("policy-fail-child")
        .expect("the child must spawn");
    let turn = ran(&family.one, &mut family.client, child);
    assert_eq!(
        (
            turn.model.as_str(),
            turn.effort.as_str(),
            turn.prompt.as_str()
        ),
        ("claude-opus-4-8", "low", "Child turn.")
    );
    let events = policy_failures(&mut family.client, child);
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].0, ERR_POLICY_EXECUTION_FAILED);
    let root = family.root;
    assert_eq!(policy_failures(&mut family.client, root), vec![]);
    family.finish();
}

/// An unfenced daemon over `/tmp` scratch with the recording stand-in.
fn start(base: &Path, name: &str) -> (Instance, Client) {
    let one = Instance::start(base, name);
    one.install_provider(STUB);
    let mut client = one.client();
    run_unfenced(&mut client);
    (one, client)
}

/// Restart the daemon under one budget policy.
fn budget(one: &mut Instance, client: Client, policy: Value) -> Client {
    drop(client);
    assert!(one.stop().success());
    let policy = serde_json::from_value(policy).expect("budget policy");
    rsid_store::store::Store::open(&one.home.join("seed.db"))
        .expect("open store")
        .update_model_budget_policies(&[policy], true)
        .expect("budget policy write");
    one.spawn();
    one.client()
}

/// A second writer on the daemon's database, to damage what the policy reads.
fn damage_store(instance: &Instance, sql: &str) {
    let conn = rusqlite::Connection::open(instance.home.join("seed.db")).expect("open seed.db");
    rsid_store::store::Store::register_sql_functions(&conn).expect("sql functions");
    conn.busy_timeout(Duration::from_secs(10))
        .expect("busy timeout");
    conn.execute_batch(sql).expect("damage the store");
}

fn log_lines(instance: &Instance, needle: &str) -> usize {
    instance
        .stderr()
        .lines()
        .filter(|line| line.contains(needle))
        .count()
}

fn refusal(error: &rsi_common::rpc::RpcError) -> Option<Value> {
    error.data.as_ref().map(|data| data["code"].clone())
}

/// #9679 review 1: a staging fault must not hide a changed executable.
#[test]
fn tampering_is_refused_even_when_staging_fails() {
    if support::skip_if_already_seatbelt_confined("f-hide") {
        return;
    }
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let (mut one, mut client) = start(&base, "f-hide");
    install_policy(&one.home, &plan_script(r#"{"schema_version":1}"#), 2000);
    let grown = one.home.join(POLICY_GROWN_DIR_NAME);
    let exe = grown
        .join(POLICY_DIR_NAME)
        .join(POLICY_BIN_DIR_NAME)
        .join(POLICY_EXECUTABLE_NAME);
    fs::write(&exe, "#!/bin/sh\nexit 0\n").expect("tamper");
    fs::set_permissions(&grown, fs::Permissions::from_mode(0o500)).expect("chmod grown");

    let result = client.call("LaunchSession", params(&one.work, None, None));
    fs::set_permissions(&grown, fs::Permissions::from_mode(0o700)).expect("chmod grown");
    let error = result.expect_err("a changed executable must refuse");
    assert_eq!(
        refusal(&error),
        Some(json!(ERR_POLICY_INTEGRITY_REFUSED)),
        "{error:?}"
    );
    assert_eq!(provider_calls(&one), 0);
    drop(client);
    assert!(one.stop().success());
}

/// #9679 review 2: neither the event nor the log may carry a byte of the
/// policy's output, the query, or a name the policy chose.
#[test]
fn a_failure_record_carries_no_policy_or_query_bytes() {
    if support::skip_if_already_seatbelt_confined("f-leak") {
        return;
    }
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let (mut one, mut client) = start(&base, "f-leak");
    let long = format!(
        r#"{{"schema_version":1,"POLICY-MARKER-{}":1}}"#,
        "a".repeat(2000)
    );
    let scripts = [
        "#!/bin/sh\nsed 's/.*\"query_preview\":\"//; s/\"}$//' >&2\nexit 3\n".to_string(),
        plan_script(r#"{"schema_version":1,"a\nPOLICY-MARKER":1}"#),
        plan_script(&long),
        plan_script(r#"{"schema_version":1,"recommended_model":"POLICY-MARKER-model"}"#),
        plan_script(r#"{"schema_version":1,"recommended_effort":"POLICY-MARKER-effort"}"#),
        plan_script(r#"{"schema_version":4294967001}"#),
        plan_script(r#"{"schema_version":1,"recall_limit":918273645546}"#),
    ];
    let chosen = ["MARKER", "4294967001", "918273645546"];
    let mut request = params(&one.work, None, None);
    request["query"] = json!("First turn QUERY-MARKER.");
    for script in &scripts {
        install_policy(&one.home, script, 2000);
        let id = launch(&mut client, &request);
        completed(&mut client, id);
        let events = policy_events(&mut client, id);
        assert_eq!(events.len(), 1, "{script}: {events:?}");
        let (content, failure) = &events[0];
        for text in [content.as_str(), &failure.to_string()] {
            for needle in chosen {
                assert!(!text.contains(needle), "{script}: {text}");
            }
        }
        let detail = failure["detail"].as_str().expect("detail");
        assert!(detail.len() <= 256, "{script}: {}", detail.len());
        assert!(!detail.contains('\n'), "{script}: {detail}");
    }
    for needle in chosen {
        assert_eq!(log_lines(&one, needle), 0, "{needle}:\n{}", one.stderr());
    }
    assert_eq!(log_lines(&one, LOG_LINE), scripts.len());
    drop(client);
    assert!(one.stop().success());
}

#[cfg(target_os = "linux")]
const CODEX_STUB: &str = r#"#!/bin/sh
set -eu
dir="$(dirname "$0")"
case "${1:-}" in --version) echo 'codex-cli 0.1.0'; exit 0;; esac
n=$(($(cat "$dir/codex-calls" 2>/dev/null || echo 0) + 1))
echo "$n" > "$dir/codex-calls"
printf '%s\n' "$@" > "$dir/codex-argv-$n.txt"
cat >/dev/null
thread="c637e97a-e1da-4004-8e2a-ff4b63abfa4$n"
home="${CODEX_HOME:-$HOME/.codex}"
mkdir -p "$home/sessions"
printf '{"type":"session_meta","payload":{"id":"%s","cwd":"%s"}}\n' "$thread" "$PWD" \
  > "$home/sessions/rollout-$thread.jsonl"
printf '{"type":"thread.started","thread_id":"%s"}\n' "$thread"
echo '{"type":"turn.started"}'
echo '{"type":"item.completed","item":{"type":"agent_message","text":"reply"}}'
echo '{"type":"turn.completed","usage":{"input_tokens":5,"output_tokens":2}}'
"#;

/// #9679 review 3: admission trims the model id, so the plan check must too.
#[cfg(target_os = "linux")]
#[test]
fn a_model_id_is_checked_as_admission_normalizes_it() {
    let scratch = support::disk_scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let (mut one, mut client) = start(&base, "f-trim");
    let codex = one.bin.join("codex");
    fs::write(&codex, CODEX_STUB).expect("codex stand-in");
    fs::set_permissions(&codex, fs::Permissions::from_mode(0o755)).expect("chmod codex");
    support::staged::ready(&codex);
    let login = one.user_home.join(".codex");
    fs::create_dir_all(&login).expect("codex home");
    fs::write(login.join("auth.json"), "{}").expect("codex auth");
    let checkout = support::repository(&one.work.join("checkout"));
    let mut request = params(&checkout, Some(" gpt-6-luna "), None);
    request["provider"] = json!(SessionProvider::Codex);

    let plain_id = launch(&mut client, &request);
    let plain = completed(&mut client, plain_id);
    install_policy(
        &one.home,
        &plan_script(r#"{"schema_version":1,"recommended_effort":"ultra"}"#),
        2000,
    );
    let id = launch(&mut client, &request);
    let row = completed(&mut client, id);
    assert_eq!((row.model, row.effort), (plain.model, plain.effort));
    let argv = read_bin_file(&one, "codex-argv-2.txt");
    assert!(!argv.contains("ultra"), "{argv}");
    let events = policy_failures(&mut client, id);
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].0, ERR_POLICY_PLAN_INVALID);
    drop(client);
    assert!(one.stop().success());
}

/// #9679 review 4: a choice only the plan made must not stop the turn, and a
/// refusal the plain turn earns itself must stand.
#[test]
fn a_plan_admission_refuses_runs_the_plain_turn() {
    if support::skip_if_already_seatbelt_confined("f-admit") {
        return;
    }
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let (mut one, client) = start(&base, "f-admit");
    let ceiling =
        |level: &str| json!({"scope_kind":"global","ceiling_effort":level,"max_calls":100});
    let request = params(&one.work, Some("claude-sonnet-5"), None);

    let mut client = budget(&mut one, client, ceiling("low"));
    let plain_refusal = client
        .call("LaunchSession", request.clone())
        .expect_err("the default effort is over the ceiling");
    let mut client = budget(&mut one, client, ceiling("xhigh"));
    let plain_id = launch(&mut client, &request);
    let plain_first = ran(&one, &mut client, plain_id);
    proceed(&mut client, plain_id);
    let plain_second = ran(&one, &mut client, plain_id);

    install_policy(
        &one.home,
        &plan_script(
            r#"{"schema_version":1,"recommended_effort":"max","tail_guidance":"never applied"}"#,
        ),
        2000,
    );
    let id = launch(&mut client, &request);
    assert_eq!(ran(&one, &mut client, id), plain_first);
    proceed(&mut client, id);
    assert_eq!(ran(&one, &mut client, id), plain_second);
    let events = policy_failures(&mut client, id);
    assert_eq!(events.len(), 2, "one event per turn: {events:?}");
    assert!(
        events
            .iter()
            .all(|(code, detail)| code == ERR_POLICY_PLAN_INVALID && detail.contains("admission")),
        "{events:?}"
    );
    assert_eq!(log_lines(&one, LOG_LINE), 2, "{}", one.stderr());

    let mut client = budget(&mut one, client, ceiling("low"));
    let error = client
        .call("LaunchSession", request)
        .expect_err("the ceiling still refuses the plain choice");
    assert_eq!(refusal(&error), refusal(&plain_refusal), "{error:?}");
    assert_eq!(provider_calls(&one), 4);
    drop(client);
    assert!(one.stop().success());
}

/// #9679 review 5: a store fault only the plan's recall meets drops the plan.
/// The mixed-NULL provenance case is in `policy_pins_restart.rs`.
#[test]
fn a_store_fault_in_policy_recall_runs_the_plain_turn() {
    if support::skip_if_already_seatbelt_confined("f-fault") {
        return;
    }
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let (mut one, mut client) = start(&base, "f-fault");
    install_policy(
        &one.home,
        &plan_script(
            r#"{"schema_version":1,"recommended_model":"claude-sonnet-5","recall_limit":4,"tail_guidance":"never applied"}"#,
        ),
        2000,
    );
    damage_store(
        &one,
        "ALTER TABLE seed_memory_items RENAME TO seed_memory_items_gone",
    );
    let id = launch(&mut client, &params(&one.work, None, None));
    let first = ran(&one, &mut client, id);
    assert_eq!(
        (first.model.as_str(), first.prompt.as_str(), first.row_model),
        ("", "First turn.", None)
    );
    proceed(&mut client, id);
    let second = ran(&one, &mut client, id);
    assert_eq!(
        (second.model.as_str(), second.prompt.as_str()),
        ("", "Second turn.")
    );
    let events = policy_failures(&mut client, id);
    assert_eq!(events.len(), 2, "one event per turn: {events:?}");
    drop(client);
    assert!(one.stop().success());
}

/// #9679 review 6: the record must not depend on the plain turn being admitted.
#[test]
fn a_failure_is_recorded_when_the_plain_turn_is_refused() {
    if support::skip_if_already_seatbelt_confined("f-held") {
        return;
    }
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let (mut one, mut client) = start(&base, "f-held");
    let id = launch(&mut client, &params(&one.work, None, None));
    completed(&mut client, id);
    let mut client = budget(
        &mut one,
        client,
        json!({"scope_kind":"global","max_concurrency":0}),
    );
    install_policy(&one.home, "#!/bin/sh\nexit 17\n", 2000);
    client
        .call(
            "ContinueSession",
            json!({ "session_id": id, "query": "Second turn." }),
        )
        .expect_err("the budget refuses the plain turn");
    let events = policy_failures(&mut client, id);
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].0, ERR_POLICY_EXECUTION_FAILED);
    assert_eq!(log_lines(&one, LOG_LINE), 1, "{}", one.stderr());
    assert_eq!(provider_calls(&one), 1);
    drop(client);
    assert!(one.stop().success());
}

/// #9679 review 6: an event the store will not take is still one log line.
#[test]
fn a_failed_event_write_leaves_one_log_line() {
    if support::skip_if_already_seatbelt_confined("f-write") {
        return;
    }
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let (mut one, mut client) = start(&base, "f-write");
    damage_store(
        &one,
        "CREATE TRIGGER refuse_policy_event BEFORE INSERT ON conversation_events
         WHEN NEW.metadata LIKE '%policy_failure%'
         BEGIN SELECT RAISE(ABORT, 'refused by the test'); END",
    );
    install_policy(&one.home, "#!/bin/sh\nexit 17\n", 2000);
    let id = launch(&mut client, &params(&one.work, None, None));
    completed(&mut client, id);
    assert_eq!(log_lines(&one, "turn policy"), 1, "{}", one.stderr());
    proceed(&mut client, id);
    completed(&mut client, id);
    assert_eq!(log_lines(&one, "turn policy"), 2, "{}", one.stderr());
    assert_eq!(policy_failures(&mut client, id), vec![]);
    drop(client);
    assert!(one.stop().success());
}

#[test]
fn a_plan_changing_only_a_pinned_effort_is_dropped_whole() {
    assert_runs_plain(&Case::new(
        "f-pineff",
        plan_script(r#"{"schema_version":1,"recommended_effort":"low"}"#),
        ERR_POLICY_PINNED_OVERRIDE_REFUSED,
        "recommended_effort",
    ));
}

#[test]
fn a_plan_model_that_cannot_keep_the_pinned_effort_is_dropped_whole() {
    let mut case = Case::new(
        "f-keep",
        plan_script(
            r#"{"schema_version":1,"recommended_model":"claude-opus-4-5","tail_guidance":"never applied"}"#,
        ),
        ERR_POLICY_PLAN_INVALID,
        "effort",
    );
    case.model = None;
    case.effort = Some("xhigh");
    assert_runs_plain(&case);
}

/// A second handle on the daemon's database.
fn store(instance: &Instance) -> rsid_store::store::Store {
    rsid_store::store::Store::open_seed(&instance.home.join("seed.db")).expect("open seed.db")
}

/// `(effort, error class, dedup key)` of each denied admission, oldest first.
fn denials(instance: &Instance, session_id: Uuid) -> Vec<(String, String, Option<String>)> {
    let store = store(instance);
    let mut rows = store
        .conn
        .prepare(
            "SELECT effort, error_class, dedup_key FROM model_invocations
             WHERE session_id = ?1 AND admission_status = 'denied' ORDER BY created_at",
        )
        .expect("prepare denials");
    rows.query_map([session_id.to_string()], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
    })
    .expect("query denials")
    .collect::<rusqlite::Result<_>>()
    .expect("denials")
}

fn denied(effort: &str) -> (String, String, Option<String>) {
    (effort.to_string(), "budget_denied".to_string(), None)
}

/// Every call the global budget has counted.
fn counted_calls(instance: &Instance) -> i64 {
    store(instance)
        .conn
        .query_row(
            "SELECT COALESCE(MAX(call_count), 0) FROM model_budget_counters
             WHERE scope_kind = 'global'",
            [],
            |row| row.get(0),
        )
        .expect("counted calls")
}

/// An automatic circuit of the Claude provider, open and due for its probe.
fn open_circuit(instance: &Instance) {
    let past = (chrono::Utc::now() - chrono::Duration::minutes(10)).to_rfc3339();
    let circuit = json!([{
        "scope_kind": "provider",
        "scope_id": "claude",
        "state": "open",
        "reason": "quota",
        "error_class": "quota",
        "source": "automatic_failure",
        "opened_at": past,
        "updated_at": past,
        "reset_at": null,
        "cooldown_secs": 1,
        "probe_after": past,
        "trip_count": 1,
    }]);
    store(instance)
        .set_daemon_setting("model_control_circuits", &circuit.to_string())
        .expect("open the circuit");
}

/// The turn that held the probe closes the circuit when it succeeds.
fn assert_circuit_closes(instance: &Instance) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let circuits = store(instance).list_model_circuits().expect("circuits");
        if circuits.len() == 1 && circuits[0].state == "closed" {
            return;
        }
        assert!(Instant::now() < deadline, "still not closed: {circuits:?}");
        std::thread::sleep(Duration::from_millis(25));
    }
}

const MAX_EFFORT_PLAN: &str =
    r#"{"schema_version":1,"recommended_effort":"max","tail_guidance":"never applied"}"#;

/// #9679 review 2, A: a refused plan leaves nothing but its denied row, so the
/// plain choice gets the due probe of an open circuit, on a launch and a resume.
#[test]
fn a_refused_plan_leaves_the_circuit_probe_to_the_plain_turn() {
    if support::skip_if_already_seatbelt_confined("f-probe") {
        return;
    }
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let (mut one, client) = start(&base, "f-probe");
    let mut client = budget(
        &mut one,
        client,
        json!({"scope_kind":"global","ceiling_effort":"xhigh","max_calls":100}),
    );
    install_policy(&one.home, &plan_script(MAX_EFFORT_PLAN), 2000);

    open_circuit(&one);
    let id = launch(
        &mut client,
        &params(&one.work, Some("claude-sonnet-5"), None),
    );
    let first = ran(&one, &mut client, id);
    assert_eq!(
        (first.effort.as_str(), first.prompt.as_str()),
        ("xhigh", "First turn.")
    );
    assert_circuit_closes(&one);
    assert_eq!(denials(&one, id), vec![denied("max")]);
    assert_eq!(counted_calls(&one), 1);

    open_circuit(&one);
    proceed(&mut client, id);
    let second = ran(&one, &mut client, id);
    assert_eq!(
        (second.effort.as_str(), second.prompt.as_str()),
        ("xhigh", "Second turn.")
    );
    assert_circuit_closes(&one);
    assert_eq!(denials(&one, id), vec![denied("max"), denied("max")]);
    assert_eq!(counted_calls(&one), 2);

    let events = policy_failures(&mut client, id);
    assert_eq!(events.len(), 2, "one event per turn: {events:?}");
    assert_eq!(log_lines(&one, LOG_LINE), 2, "{}", one.stderr());
    drop(client);
    assert!(one.stop().success());
}

/// #9679 review 2, A: the same for the child of a held root turn.
#[cfg(target_os = "linux")]
#[test]
fn a_refused_plan_leaves_the_circuit_probe_to_a_plain_child() {
    let scratch = support::disk_scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let mut family = Family::start(&base, "f-kidprobe");
    let ceiling = json!({"scope_kind":"global","ceiling_effort":"xhigh","max_calls":100});
    store(&family.one)
        .update_model_budget_policies(
            &[serde_json::from_value(ceiling).expect("budget policy")],
            true,
        )
        .expect("budget policy write");
    install_policy(&family.one.home, &plan_script(MAX_EFFORT_PLAN), 2000);

    open_circuit(&family.one);
    let child = family
        .spawn_child("policy-fail-probe")
        .expect("the child must spawn with its own choice");
    let turn = ran(&family.one, &mut family.client, child);
    assert_eq!(
        (turn.effort.as_str(), turn.prompt.as_str()),
        ("low", "Child turn.")
    );
    assert_circuit_closes(&family.one);
    assert_eq!(denials(&family.one, child), vec![denied("max")]);
    assert_eq!(policy_failures(&mut family.client, child).len(), 1);
    family.finish();
}

/// #9679 review 2, B: the plan's own refusal is recorded once, at once, even
/// when the plain choice is then refused for a reason of its own.
#[test]
fn a_refused_plan_is_recorded_when_the_plain_choice_is_refused_too() {
    if support::skip_if_already_seatbelt_confined("f-both") {
        return;
    }
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let (mut one, mut client) = start(&base, "f-both");
    let request = params(&one.work, Some("claude-sonnet-5"), None);
    let id = launch(&mut client, &request);
    completed(&mut client, id);
    let mut client = budget(
        &mut one,
        client,
        json!({"scope_kind":"global","ceiling_effort":"xhigh","max_calls":1}),
    );
    let again = json!({ "session_id": id, "query": "Second turn." });
    let plain_refusal = client
        .call("ContinueSession", again.clone())
        .expect_err("the one call is used");
    assert_eq!(policy_failures(&mut client, id), vec![]);

    install_policy(&one.home, &plan_script(MAX_EFFORT_PLAN), 2000);
    let error = client
        .call("ContinueSession", again)
        .expect_err("the call budget still refuses the plain choice");
    assert_eq!(error.message, plain_refusal.message);
    assert_eq!(refusal(&error), refusal(&plain_refusal));
    let events = policy_failures(&mut client, id);
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].0, ERR_POLICY_PLAN_INVALID);
    assert!(events[0].1.contains("admission"), "{events:?}");
    assert_eq!(log_lines(&one, LOG_LINE), 1, "{}", one.stderr());
    assert_eq!(
        denials(&one, id),
        vec![denied("xhigh"), denied("max"), denied("xhigh")]
    );

    // A refused launch has no session row to hold the event, only the log line.
    client
        .call("LaunchSession", request)
        .expect_err("the call budget refuses a launch too");
    assert_eq!(log_lines(&one, LOG_LINE), 2, "{}", one.stderr());
    assert_eq!(counted_calls(&one), 1);
    assert_eq!(provider_calls(&one), 1);
    drop(client);
    assert!(one.stop().success());
}

/// #9679 review 2, C: a failed event write is reported by a fixed status. No
/// text of the store reaches the log, and the record stays one physical line.
#[test]
fn a_failed_event_write_logs_no_store_text() {
    if support::skip_if_already_seatbelt_confined("f-text") {
        return;
    }
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let (mut one, mut client) = start(&base, "f-text");
    damage_store(
        &one,
        "CREATE TRIGGER refuse_policy_event BEFORE INSERT ON conversation_events
         WHEN NEW.metadata LIKE '%policy_failure%'
         BEGIN SELECT RAISE(ABORT, 'refused
STORE-MARKER by the test'); END",
    );
    install_policy(&one.home, "#!/bin/sh\nexit 17\n", 2000);
    let id = launch(&mut client, &params(&one.work, None, None));
    completed(&mut client, id);
    proceed(&mut client, id);
    completed(&mut client, id);

    let log = one.stderr();
    assert!(!log.contains("STORE-MARKER"), "{log}");
    let lines: Vec<&str> = log.lines().collect();
    let records: Vec<usize> = (0..lines.len())
        .filter(|&at| lines[at].contains(LOG_LINE))
        .collect();
    assert_eq!(records.len(), 2, "{log}");
    for at in records {
        assert!(lines[at].contains("its event was not recorded"), "{log}");
        if let Some(next) = lines.get(at + 1) {
            let stamp = next.trim_start_matches("\u{1b}[2m");
            assert!(
                stamp.starts_with("20"),
                "a record of two physical lines: {next}"
            );
        }
    }
    drop(client);
    assert!(one.stop().success());
}

/// #9679 review 2: the success line says which fields a plan changed, in the
/// daemon's words, and never repeats the plan's.
#[test]
fn an_accepted_plans_words_stay_out_of_the_log() {
    if support::skip_if_already_seatbelt_confined("f-words") {
        return;
    }
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let (mut one, mut client) = start(&base, "f-words");
    let plans = [
        (
            r#"{"schema_version":1,"recommended_effort":"low","tail_guidance":"PLAN-MARKER guidance","reason":"PLAN-MARKER reason"}"#,
            "effort,tail_guidance",
        ),
        (
            r#"{"schema_version":1,"reason":"PLAN-MARKER reason"}"#,
            "nothing",
        ),
    ];
    for (at, (plan, changed)) in plans.iter().enumerate() {
        install_policy(&one.home, &plan_script(plan), 2000);
        let mut request = params(&one.work, Some("claude-sonnet-5"), None);
        request["query"] = json!("First turn PLAN-MARKER.");
        let id = launch(&mut client, &request);
        completed(&mut client, id);
        assert_eq!(policy_failures(&mut client, id), vec![]);
        let log = one.stderr();
        let applied: Vec<&str> = log
            .lines()
            .filter(|line| line.contains("turn policy applied"))
            .collect();
        assert_eq!(applied.len(), at + 1, "{log}");
        assert!(applied[at].contains(changed), "{}", applied[at]);
        assert!(!log.contains("PLAN-MARKER"), "{log}");
    }
    drop(client);
    assert!(one.stop().success());
}

/// #9679 review 2, D: the diagnostic is not a provider start, so a child that
/// failed before its provider uses no slot. A real event still does.
#[cfg(target_os = "linux")]
#[test]
fn an_unstarted_child_with_a_policy_failure_uses_no_child_slot() {
    let scratch = support::disk_scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let mut family = Family::start(&base, "f-slot");
    for _ in 0..7 {
        family.started_child();
    }
    family.unstarted_child();
    family
        .spawn_child("policy-fail-eighth")
        .expect("seven started children leave one slot");
    let error = family
        .spawn_child("policy-fail-ninth")
        .expect_err("eight started children leave none");
    assert_eq!(
        refusal(&error),
        Some(json!(
            rsi_common::seed_verbs::AGENT_SPAWN_CHILD_LIMIT_EXCEEDED
        ))
    );
    family.finish();
}

/// #9679 review 2, D: nor does archiving it stamp a start it never had.
#[cfg(target_os = "linux")]
#[test]
fn archiving_an_unstarted_child_with_a_policy_failure_stamps_no_start() {
    let scratch = support::disk_scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let mut family = Family::start(&base, "f-stamp");
    let unstarted = family.unstarted_child();
    let started = family.started_child();
    for (child, stamped) in [(unstarted, false), (started, true)] {
        let archived = family
            .call_as_root(
                "AgentArchiveChild",
                json!({ "session_id": child, "idempotency_key": format!("archive-{child}") }),
            )
            .expect("a failed child can be archived");
        assert_eq!(archived["prior_status"], "Failed");
        let stamp = store(&family.one)
            .get_daemon_setting(&format!("seed_child_provider_started:{child}"))
            .expect("read the stamp");
        assert_eq!(stamp.is_some(), stamped, "stamped as started: {stamp:?}");
    }
    family.finish();
}

/// #9679 review 2, D: nor does it answer for a spawn that is still pending.
#[cfg(target_os = "linux")]
#[test]
fn a_pending_spawn_is_retried_past_an_unstarted_child_with_a_policy_failure() {
    let scratch = support::disk_scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let mut family = Family::start(&base, "f-pend");
    let unstarted = family.unstarted_child();
    let key = "policy-fail-pending";
    store(&family.one)
        .set_daemon_setting(
            &format!(
                "seed_agent_spawn:{}:{}",
                family.root,
                sha256_hex_digest(key.as_bytes()).trim_start_matches("sha256:")
            ),
            &json!({ "state": "pending", "fingerprint": "", "child_session_id": unstarted })
                .to_string(),
        )
        .expect("pending receipt");
    let fresh = family
        .spawn_child(key)
        .expect("an unstarted child must not hold the receipt");
    assert_ne!(fresh, unstarted);
    completed(&mut family.client, fresh);
    family.finish();
}
