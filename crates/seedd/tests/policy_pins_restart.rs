// #9668: Daemon-restart regression tests proving operator model/effort pins
// #9668: survive `seedd` restart independently and without turning policy or
// #9668: default values (or agent-spawned child values) into operator pins.

mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
use std::io::{BufRead, BufReader, Write};

use rsi_common::rpc::{ConversationBatchResponse, RpcError};
#[cfg(target_os = "linux")]
use rsi_common::rpc::{RpcRequest, RpcResponse};
use rsi_common::seed_policy::{ERR_POLICY_PINNED_OVERRIDE_REFUSED, SEED_POLICY_SCHEMA_VERSION};
use rsi_common::types::{Session, SessionProvider, SessionStatus};
use rsid_ops::seed_policy_runner::{
    POLICY_BIN_DIR_NAME, POLICY_DIR_NAME, POLICY_EXECUTABLE_NAME, POLICY_GROWN_DIR_NAME,
    POLICY_MANIFEST_FILENAME, SeedPolicyManifestV1, sha256_hex_digest,
};
use serde_json::{Value, json};
use support::{Client, Instance, scratch};
#[cfg(target_os = "linux")]
use support::{disk_scratch, repository};
use uuid::Uuid;

// #9668: Local stand-in Claude provider recording per-call and per-session model/effort
// #9668: and holding turns on `HOLD_TURN` so root sessions can spawn and continue children.
const CLAUDE_PIN_STUB: &str = r#"#!/bin/sh
set -eu
dir="$(dirname "$0")"
sid="${SEED_SESSION_ID:-unknown}"
inv="${SEED_MODEL_INVOCATION_ID:-unknown}"
n=$(($(cat "$dir/calls" 2>/dev/null || echo 0) + 1))
echo "$n" > "$dir/calls"
sn=$(($(cat "$dir/count-$sid" 2>/dev/null || echo 0) + 1))
echo "$sn" > "$dir/count-$sid"

native="native-pin-$sid"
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
printf '%s' "$model" > "$dir/smodel-$sid-$sn.txt"
printf '%s' "$effort" > "$dir/seffort-$sid-$sn.txt"
printf '%s' "${SEED_SESSION_TOKEN:-}" > "$dir/token-$sid-$sn.txt"
printf '%s' "$inv" > "$dir/inv-$sid-$sn.txt"

printf '{"type":"system","subtype":"init","session_id":"%s","model":"%s","claude_code_version":"0.0.0-fake"}\n' "$native" "${model:-fake-model}"
printf '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"pin-ack-%s"}]}}\n' "$n"
printf 'ready\n' > "$dir/ready-$sid-$sn.tmp"
mv "$dir/ready-$sid-$sn.tmp" "$dir/ready-$sid-$sn.txt"
case "$prompt" in
  *HOLD_TURN*)
    while [ ! -e "$dir/release-$sid-$sn" ]; do [ -d "$dir" ] || exit 1; sleep 0.05; done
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

fn assert_provider_args(instance: &Instance, call: u32, model: &str, effort: &str) {
    assert_eq!(read_bin_file(instance, &format!("model-{call}.txt")), model);
    assert_eq!(
        read_bin_file(instance, &format!("effort-{call}.txt")),
        effort
    );
}

/// Codes of the session's policy failure events, oldest first.
fn policy_failures(client: &mut Client, session_id: Uuid) -> Vec<String> {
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
        .filter_map(|event| event.metadata.as_ref()?.get("policy_failure"))
        .map(|failure| failure["code"].as_str().expect("code").to_string())
        .collect()
}

fn wait_for_status(client: &mut Client, session_id: Uuid, target: SessionStatus) -> Session {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let session: Session = client.read("GetSession", json!({ "session_id": session_id }));
        if session.status == target {
            return session;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {session_id} to reach {target:?} (current: {:?}, stop_reason: {:?})",
            session.status,
            session.stop_reason
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn launch_session(client: &mut Client, params: Value) -> Result<Uuid, RpcError> {
    #[derive(serde::Deserialize)]
    struct LaunchOut {
        session_id: Uuid,
    }
    client.call("LaunchSession", params).map(|val| {
        serde_json::from_value::<LaunchOut>(val)
            .expect("LaunchSession result")
            .session_id
    })
}

fn install_policy(seed_home: &Path, script: &str, enabled: bool, timeout_ms: Option<u64>) {
    let grown = seed_home.join(POLICY_GROWN_DIR_NAME);
    let policy = grown.join(POLICY_DIR_NAME);
    let bin = policy.join(POLICY_BIN_DIR_NAME);
    fs::create_dir_all(&bin).expect("create policy bin dir");
    fs::set_permissions(&grown, fs::Permissions::from_mode(0o700)).expect("chmod grown");
    fs::set_permissions(&policy, fs::Permissions::from_mode(0o700)).expect("chmod policy");
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).expect("chmod bin");

    let exe = bin.join(POLICY_EXECUTABLE_NAME);
    if exe.symlink_metadata().is_ok() {
        fs::remove_file(&exe).expect("remove old exe");
    }
    fs::write(&exe, script.as_bytes()).expect("write seed-policy");
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).expect("chmod seed-policy");

    let manifest_path = policy.join(POLICY_MANIFEST_FILENAME);
    if manifest_path.symlink_metadata().is_ok() {
        fs::remove_file(&manifest_path).expect("remove old manifest");
    }
    let manifest = SeedPolicyManifestV1 {
        schema_version: SEED_POLICY_SCHEMA_VERSION,
        enabled,
        executable_sha256: sha256_hex_digest(script.as_bytes()),
        timeout_ms,
    };
    fs::write(
        &manifest_path,
        serde_json::to_vec_pretty(&manifest).expect("serialize manifest"),
    )
    .expect("write manifest");
    fs::set_permissions(&manifest_path, fs::Permissions::from_mode(0o600)).expect("chmod manifest");
}

// #9668 Case A: Unpinned `(null, null)` launch whose turn-1 policy recommends
// #9668 `("claude-sonnet-5", "high")` must stay unpinned across daemon restart for
// #9668 both `ContinueSession` and `QueueOperatorMessage`.
#[test]
fn case_a_unpinned_model_and_effort_stay_unpinned_across_restart() {
    if support::skip_if_already_seatbelt_confined(
        "case_a_unpinned_model_and_effort_stay_unpinned_across_restart",
    ) {
        return;
    }
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let mut one = Instance::start(&base, "pin-a");
    one.install_provider(CLAUDE_PIN_STUB);
    let mut client = one.client();
    run_unfenced(&mut client);

    install_policy(
        &one.home,
        r#"#!/bin/sh
set -eu
snap="$(cat)"
case "$snap" in
  *'"is_resume":false'*)
    printf '{"schema_version":1,"recommended_model":"claude-sonnet-5","recommended_effort":"high"}\n'
    ;;
  *'CONTINUE_AFTER_RESTART'*)
    printf '{"schema_version":1,"recommended_model":"claude-opus-4-8","recommended_effort":"low"}\n'
    ;;
  *'QUEUED_AFTER_RESTART'*)
    printf '{"schema_version":1,"recommended_model":"claude-sonnet-5","recommended_effort":"medium"}\n'
    ;;
  *)
    printf '{"schema_version":1}\n'
    ;;
esac
"#,
        true,
        Some(2000),
    );

    let session_id = launch_session(
        &mut client,
        json!({
            "query": "Case A turn 1",
            "working_dir": one.work,
            "provider": SessionProvider::Claude,
            "model": null,
            "effort": null,
            "tags": ["pin-restart"],
        }),
    )
    .expect("launch unpinned session");
    let turn1 = wait_for_status(&mut client, session_id, SessionStatus::Completed);
    assert_eq!(turn1.model.as_deref(), Some("claude-sonnet-5"));
    assert_eq!(turn1.effort.as_deref(), Some("high"));
    assert_eq!(read_bin_file(&one, "model-1.txt"), "claude-sonnet-5");
    assert_eq!(read_bin_file(&one, "effort-1.txt"), "high");

    drop(client);
    assert!(one.stop().success(), "clean SIGTERM exit");
    one.spawn();
    let mut client = one.client();

    client
        .call(
            "ContinueSession",
            json!({
                "session_id": session_id,
                "query": "CONTINUE_AFTER_RESTART",
            }),
        )
        .expect("ContinueSession after restart must allow unpinned policy recommendations");
    let turn2 = wait_for_status(&mut client, session_id, SessionStatus::Completed);
    assert_eq!(turn2.model.as_deref(), Some("claude-opus-4-8"));
    assert_eq!(turn2.effort.as_deref(), Some("low"));
    assert_eq!(read_bin_file(&one, "model-2.txt"), "claude-opus-4-8");
    assert_eq!(read_bin_file(&one, "effort-2.txt"), "low");

    let queued: Value = client.read(
        "QueueOperatorMessage",
        json!({
            "session_id": session_id,
            "content": "QUEUED_AFTER_RESTART",
            "idempotency_key": "pin-a-queued-1",
        }),
    );
    let msg_id = queued["id"].as_str().expect("queued msg id").to_string();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let list: Vec<Value> =
            client.read("ListOperatorMessages", json!({ "session_id": session_id }));
        let entry = list
            .iter()
            .find(|item| item["id"] == msg_id)
            .expect("queued message entry");
        if entry["state"] == "delivered" {
            break;
        }
        if let Some(reason) = entry["hold_reason"].as_str() {
            panic!("queued message held after restart with hold_reason={reason}: {entry}");
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for queued message delivery: {entry}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    let turn3 = wait_for_status(&mut client, session_id, SessionStatus::Completed);
    assert_eq!(turn3.model.as_deref(), Some("claude-sonnet-5"));
    assert_eq!(turn3.effort.as_deref(), Some("medium"));
    assert_eq!(read_bin_file(&one, "model-3.txt"), "claude-sonnet-5");
    assert_eq!(read_bin_file(&one, "effort-3.txt"), "medium");

    drop(client);
    assert!(one.stop().success());
}

// #9668 Case B: Model-pinned only `("claude-opus-4-6", null)` launched with policy
// #9668 absent (so `resolve_turn_choice` populates default effort) must keep the
// #9668 model pin while permitting effort recommendations after daemon restart.
#[test]
fn case_b_model_pinned_only_keeps_model_pin_and_allows_effort_after_restart() {
    if support::skip_if_already_seatbelt_confined(
        "case_b_model_pinned_only_keeps_model_pin_and_allows_effort_after_restart",
    ) {
        return;
    }
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let mut one = Instance::start(&base, "pin-b");
    one.install_provider(CLAUDE_PIN_STUB);
    let mut client = one.client();
    run_unfenced(&mut client);

    let session_id = launch_session(
        &mut client,
        json!({
            "query": "Case B turn 1 without policy",
            "working_dir": one.work,
            "provider": SessionProvider::Claude,
            "model": "claude-opus-4-6",
            "effort": null,
            "tags": ["pin-restart"],
        }),
    )
    .expect("launch model-pinned session");
    let turn1 = wait_for_status(&mut client, session_id, SessionStatus::Completed);
    assert_eq!(turn1.model.as_deref(), Some("claude-opus-4-6"));
    assert_eq!(
        turn1.effort.as_deref(),
        Some("max"),
        "resolve_turn_choice must populate default effort on turn 1"
    );
    assert_eq!(provider_calls(&one), 1);

    drop(client);
    assert!(one.stop().success(), "clean SIGTERM exit");
    one.spawn();
    let mut client = one.client();

    install_policy(
        &one.home,
        "#!/bin/sh\nprintf '{\"schema_version\":1,\"recommended_model\":\"claude-sonnet-5\"}\\n'\n",
        true,
        Some(2000),
    );
    client
        .call(
            "ContinueSession",
            json!({
                "session_id": session_id,
                "query": "Attempt model override after restart",
            }),
        )
        .expect("a pinned model override must not stop the turn after restart");
    let plain = wait_for_status(&mut client, session_id, SessionStatus::Completed);
    assert_eq!(plain.model.as_deref(), Some("claude-opus-4-6"));
    assert_eq!(read_bin_file(&one, "model-2.txt"), "claude-opus-4-6");
    assert_eq!(read_bin_file(&one, "effort-2.txt"), "max");
    assert_eq!(
        policy_failures(&mut client, session_id),
        [ERR_POLICY_PINNED_OVERRIDE_REFUSED]
    );

    install_policy(
        &one.home,
        "#!/bin/sh\nprintf '{\"schema_version\":1,\"recommended_effort\":\"low\"}\\n'\n",
        true,
        Some(2000),
    );
    client
        .call(
            "ContinueSession",
            json!({
                "session_id": session_id,
                "query": "Allow unpinned effort recommendation after restart",
            }),
        )
        .expect("unpinned effort recommendation must succeed after restart");
    let turn2 = wait_for_status(&mut client, session_id, SessionStatus::Completed);
    assert_eq!(turn2.model.as_deref(), Some("claude-opus-4-6"));
    assert_eq!(turn2.effort.as_deref(), Some("low"));
    assert_eq!(read_bin_file(&one, "model-3.txt"), "claude-opus-4-6");
    assert_eq!(read_bin_file(&one, "effort-3.txt"), "low");

    drop(client);
    assert!(one.stop().success());
}

// #9668 Case C: Effort-pinned only `(null, "high")` whose turn-1 policy recommends
// #9668 `"claude-sonnet-5"` must keep the effort pin while permitting model
// #9668 recommendations after daemon restart.
#[test]
fn case_c_effort_pinned_only_keeps_effort_pin_and_allows_model_after_restart() {
    if support::skip_if_already_seatbelt_confined(
        "case_c_effort_pinned_only_keeps_effort_pin_and_allows_model_after_restart",
    ) {
        return;
    }
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let mut one = Instance::start(&base, "pin-c");
    one.install_provider(CLAUDE_PIN_STUB);
    let mut client = one.client();
    run_unfenced(&mut client);

    install_policy(
        &one.home,
        "#!/bin/sh\nprintf '{\"schema_version\":1,\"recommended_model\":\"claude-sonnet-5\"}\\n'\n",
        true,
        Some(2000),
    );
    let session_id = launch_session(
        &mut client,
        json!({
            "query": "Case C turn 1",
            "working_dir": one.work,
            "provider": SessionProvider::Claude,
            "model": null,
            "effort": "high",
            "tags": ["pin-restart"],
        }),
    )
    .expect("launch effort-pinned session");
    let turn1 = wait_for_status(&mut client, session_id, SessionStatus::Completed);
    assert_eq!(turn1.model.as_deref(), Some("claude-sonnet-5"));
    assert_eq!(turn1.effort.as_deref(), Some("high"));
    assert_eq!(provider_calls(&one), 1);

    drop(client);
    assert!(one.stop().success(), "clean SIGTERM exit");
    one.spawn();
    let mut client = one.client();

    install_policy(
        &one.home,
        "#!/bin/sh\nprintf '{\"schema_version\":1,\"recommended_effort\":\"low\"}\\n'\n",
        true,
        Some(2000),
    );
    client
        .call(
            "ContinueSession",
            json!({
                "session_id": session_id,
                "query": "Attempt effort override after restart",
            }),
        )
        .expect("a pinned effort override must not stop the turn after restart");
    let plain = wait_for_status(&mut client, session_id, SessionStatus::Completed);
    assert_eq!(plain.effort.as_deref(), Some("high"));
    assert_eq!(read_bin_file(&one, "model-2.txt"), "claude-sonnet-5");
    assert_eq!(read_bin_file(&one, "effort-2.txt"), "high");
    assert_eq!(
        policy_failures(&mut client, session_id),
        [ERR_POLICY_PINNED_OVERRIDE_REFUSED]
    );

    install_policy(
        &one.home,
        "#!/bin/sh\nprintf '{\"schema_version\":1,\"recommended_model\":\"claude-opus-4-8\"}\\n'\n",
        true,
        Some(2000),
    );
    client
        .call(
            "ContinueSession",
            json!({
                "session_id": session_id,
                "query": "Allow unpinned model recommendation after restart",
            }),
        )
        .expect("unpinned model recommendation must succeed after restart");
    let turn2 = wait_for_status(&mut client, session_id, SessionStatus::Completed);
    assert_eq!(turn2.model.as_deref(), Some("claude-opus-4-8"));
    assert_eq!(turn2.effort.as_deref(), Some("high"));
    assert_eq!(read_bin_file(&one, "model-3.txt"), "claude-opus-4-8");
    assert_eq!(read_bin_file(&one, "effort-3.txt"), "high");

    drop(client);
    assert!(one.stop().success());
}

// #9668 Case D: Both-pinned `("claude-opus-4-6", "high")` launch must keep both
// #9668 values against either override after daemon restart (#9679: without refusing).
#[test]
fn case_d_both_pinned_refuses_either_override_after_restart() {
    if support::skip_if_already_seatbelt_confined(
        "case_d_both_pinned_refuses_either_override_after_restart",
    ) {
        return;
    }
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let mut one = Instance::start(&base, "pin-d");
    one.install_provider(CLAUDE_PIN_STUB);
    let mut client = one.client();
    run_unfenced(&mut client);

    install_policy(
        &one.home,
        "#!/bin/sh\nprintf '{\"schema_version\":1}\\n'\n",
        true,
        Some(2000),
    );
    let session_id = launch_session(
        &mut client,
        json!({
            "query": "Case D turn 1",
            "working_dir": one.work,
            "provider": SessionProvider::Claude,
            "model": "claude-opus-4-6",
            "effort": "high",
            "tags": ["pin-restart"],
        }),
    )
    .expect("launch both-pinned session");
    let turn1 = wait_for_status(&mut client, session_id, SessionStatus::Completed);
    assert_eq!(turn1.model.as_deref(), Some("claude-opus-4-6"));
    assert_eq!(turn1.effort.as_deref(), Some("high"));
    assert_eq!(provider_calls(&one), 1);

    drop(client);
    assert!(one.stop().success(), "clean SIGTERM exit");
    one.spawn();
    let mut client = one.client();

    install_policy(
        &one.home,
        "#!/bin/sh\nprintf '{\"schema_version\":1,\"recommended_model\":\"claude-sonnet-5\"}\\n'\n",
        true,
        Some(2000),
    );
    client
        .call(
            "ContinueSession",
            json!({
                "session_id": session_id,
                "query": "Attempt model override",
            }),
        )
        .expect("a pinned model override must not stop the turn");
    wait_for_status(&mut client, session_id, SessionStatus::Completed);
    assert_eq!(read_bin_file(&one, "model-2.txt"), "claude-opus-4-6");
    assert_eq!(read_bin_file(&one, "effort-2.txt"), "high");
    assert_eq!(
        policy_failures(&mut client, session_id),
        [ERR_POLICY_PINNED_OVERRIDE_REFUSED]
    );

    install_policy(
        &one.home,
        "#!/bin/sh\nprintf '{\"schema_version\":1,\"recommended_effort\":\"low\"}\\n'\n",
        true,
        Some(2000),
    );
    client
        .call(
            "ContinueSession",
            json!({
                "session_id": session_id,
                "query": "Attempt effort override",
            }),
        )
        .expect("a pinned effort override must not stop the turn");
    wait_for_status(&mut client, session_id, SessionStatus::Completed);
    assert_eq!(read_bin_file(&one, "model-3.txt"), "claude-opus-4-6");
    assert_eq!(read_bin_file(&one, "effort-3.txt"), "high");
    assert_eq!(
        policy_failures(&mut client, session_id),
        [ERR_POLICY_PINNED_OVERRIDE_REFUSED; 2]
    );

    install_policy(
        &one.home,
        "#!/bin/sh\nprintf '{\"schema_version\":1,\"tail_guidance\":\"keep pins\"}\\n'\n",
        true,
        Some(2000),
    );
    client
        .call(
            "ContinueSession",
            json!({
                "session_id": session_id,
                "query": "Continue without model or effort override",
            }),
        )
        .expect("non-overriding policy must still allow pinned session to continue");
    let turn2 = wait_for_status(&mut client, session_id, SessionStatus::Completed);
    assert_eq!(turn2.model.as_deref(), Some("claude-opus-4-6"));
    assert_eq!(turn2.effort.as_deref(), Some("high"));
    assert_eq!(provider_calls(&one), 4);

    drop(client);
    assert!(one.stop().success());
}

#[cfg(target_os = "linux")]
struct LiveWorker {
    session_id: Uuid,
    turn: usize,
    token: String,
    cgroup: String,
}

#[cfg(target_os = "linux")]
fn wait_for<T>(label: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(value) = f() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {label}");
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[cfg(target_os = "linux")]
fn set_peer_cgroup(view: &Path, cgroup: &str) {
    fs::write(view, cgroup).expect("update peer-cgroup");
}

#[cfg(target_os = "linux")]
fn wait_for_worker_turn(instance: &Instance, session_id: Uuid, turn: usize) -> LiveWorker {
    let ready_path = instance.bin.join(format!("ready-{session_id}-{turn}.txt"));
    wait_for(&format!("ready {session_id} turn {turn}"), || {
        ready_path.is_file().then_some(())
    });
    let token = fs::read_to_string(instance.bin.join(format!("token-{session_id}-{turn}.txt")))
        .expect("read token");
    assert_eq!(token.len(), 64, "minted token must be 64 lowercase hex");
    let inv: Uuid = fs::read_to_string(instance.bin.join(format!("inv-{session_id}-{turn}.txt")))
        .expect("read inv")
        .trim()
        .parse()
        .expect("parse inv uuid");
    let prefix = format!("{}{inv}-", rsi_common::identity::WORKER_UNIT_PREFIX);
    let unit = wait_for(&format!("minted worker_unit for {inv}"), || {
        let stderr = instance.stderr();
        stderr.lines().find_map(|line| {
            let start = line.find(&prefix)?;
            let rest = &line[start..];
            let end = rest.find(".scope")? + ".scope".len();
            Some(rest[..end].to_string())
        })
    });
    let cgroup = format!("0::/{}/{}\n", rsi_common::identity::SLICE_WORKERS, unit);
    LiveWorker {
        session_id,
        turn,
        token,
        cgroup,
    }
}

#[cfg(target_os = "linux")]
fn call_as_worker(
    instance: &Instance,
    view: &Path,
    worker: &LiveWorker,
    method: &str,
    params: Value,
) -> RpcResponse {
    set_peer_cgroup(view, &worker.cgroup);
    let mut stream = std::os::unix::net::UnixStream::connect(&instance.socket).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .expect("read timeout");
    let request = RpcRequest {
        jsonrpc: "2.0".into(),
        id: Some(json!(1)),
        method: method.into(),
        params,
        session_token: Some(worker.token.clone().into()),
        operator_key: None,
    };
    let line = serde_json::to_string(&request).expect("serialize request");
    writeln!(stream, "{line}").expect("write request");
    stream.flush().expect("flush request");
    let mut reply = String::new();
    BufReader::new(stream)
        .read_line(&mut reply)
        .expect("read response");
    set_peer_cgroup(view, "0::/\n");
    serde_json::from_str(reply.trim()).expect("parse RpcResponse")
}

#[cfg(target_os = "linux")]
fn release_worker(instance: &Instance, view: &Path, worker: &LiveWorker) {
    fs::write(
        instance
            .bin
            .join(format!("release-{}-{}", worker.session_id, worker.turn)),
        "go\n",
    )
    .expect("release worker");
    set_peer_cgroup(view, "0::/\n");
    let mut client = instance.client();
    wait_for_status(&mut client, worker.session_id, SessionStatus::Completed);
}

// #9668 Case E: `AgentSpawnChild` with agent-supplied model/effort must never
// #9668 become an operator pin across daemon restart for `ContinueSession` or
// #9668 `AgentContinueChild`.
#[cfg(target_os = "linux")]
#[test]
fn case_e_agent_spawn_child_stays_unpinned_across_restart() {
    let scratch = disk_scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let dir = base.join("pin-e");
    fs::create_dir_all(&dir).expect("create instance dir");
    let view = dir.join("peer-cgroup");
    set_peer_cgroup(&view, "0::/\n");

    let mut one = Instance::start(&base, "pin-e");
    one.install_provider(CLAUDE_PIN_STUB);
    let repo = repository(&one.work.join("child-repo"));

    let mut client = one.client();
    run_unfenced(&mut client);

    let root_id = launch_session(
        &mut client,
        json!({
            "query": "HOLD_TURN root turn 1",
            "working_dir": repo,
            "provider": SessionProvider::Claude,
            "model": "claude-opus-4-6",
            "effort": "high",
            "tags": ["pin-restart"],
        }),
    )
    .expect("launch root worker");
    let root_t1 = wait_for_worker_turn(&one, root_id, 1);

    let spawned = call_as_worker(
        &one,
        &view,
        &root_t1,
        "AgentSpawnChild",
        json!({
            "query": "child turn 1",
            "idempotency_key": "pin-e-spawn-1",
            "kind": "Task",
            "model": "claude-opus-4-6",
            "effort": "high",
        }),
    );
    let child_id: Uuid = spawned.result.expect("AgentSpawnChild must succeed")["session_id"]
        .as_str()
        .expect("child session_id")
        .parse()
        .expect("child uuid");

    let child_t1 = wait_for_status(&mut client, child_id, SessionStatus::Completed);
    assert_eq!(child_t1.model.as_deref(), Some("claude-opus-4-6"));
    assert_eq!(child_t1.effort.as_deref(), Some("high"));
    assert_eq!(
        read_bin_file(&one, &format!("smodel-{child_id}-1.txt")),
        "claude-opus-4-6"
    );
    assert_eq!(
        read_bin_file(&one, &format!("seffort-{child_id}-1.txt")),
        "high"
    );

    release_worker(&one, &view, &root_t1);
    drop(client);
    assert!(one.stop().success(), "clean SIGTERM exit");
    one.spawn();
    set_peer_cgroup(&view, "0::/\n");

    let policy_script = format!(
        r#"#!/bin/sh
set -eu
snap="$(cat)"
case "$snap" in
  *'"session_id":"{child_id}"'*'CHILD_CONTINUE_OP'*)
    printf '{{"schema_version":1,"recommended_model":"claude-opus-4-8","recommended_effort":"low"}}\n'
    ;;
  *'"session_id":"{child_id}"'*'CHILD_CONTINUE_AGENT'*)
    printf '{{"schema_version":1,"recommended_model":"claude-sonnet-5","recommended_effort":"medium"}}\n'
    ;;
  *)
    printf '{{"schema_version":1}}\n'
    ;;
esac
"#
    );
    install_policy(&one.home, &policy_script, true, Some(2000));

    let mut client = one.client();
    client
        .call(
            "ContinueSession",
            json!({
                "session_id": child_id,
                "query": "CHILD_CONTINUE_OP",
            }),
        )
        .expect("ContinueSession on child after restart must allow policy recommendations");
    let child_t2 = wait_for_status(&mut client, child_id, SessionStatus::Completed);
    assert_eq!(child_t2.model.as_deref(), Some("claude-opus-4-8"));
    assert_eq!(child_t2.effort.as_deref(), Some("low"));
    assert_eq!(
        read_bin_file(&one, &format!("smodel-{child_id}-2.txt")),
        "claude-opus-4-8"
    );
    assert_eq!(
        read_bin_file(&one, &format!("seffort-{child_id}-2.txt")),
        "low"
    );

    client
        .call(
            "ContinueSession",
            json!({
                "session_id": root_id,
                "query": "HOLD_TURN root turn 2",
            }),
        )
        .expect("continue root to exercise AgentContinueChild after restart");
    let root_t2 = wait_for_worker_turn(&one, root_id, 2);

    let cont = call_as_worker(
        &one,
        &view,
        &root_t2,
        "AgentContinueChild",
        json!({
            "session_id": child_id,
            "query": "CHILD_CONTINUE_AGENT",
        }),
    );
    assert!(
        cont.error.is_none(),
        "AgentContinueChild after restart must allow policy recommendations, got: {:?}",
        cont.error
    );
    let child_t3 = wait_for_status(&mut client, child_id, SessionStatus::Completed);
    assert_eq!(child_t3.model.as_deref(), Some("claude-sonnet-5"));
    assert_eq!(child_t3.effort.as_deref(), Some("medium"));
    assert_eq!(
        read_bin_file(&one, &format!("smodel-{child_id}-3.txt")),
        "claude-sonnet-5"
    );
    assert_eq!(
        read_bin_file(&one, &format!("seffort-{child_id}-3.txt")),
        "medium"
    );

    release_worker(&one, &view, &root_t2);
    drop(client);
    assert!(one.stop().success());
}

// #9668 Pre-upgrade 4-column DB fixture: simulate an L32 4-column
// #9668 `seed_session_launch_provenance` before `Instance::start`, verify boot
// #9668 upgrades in place to 6 columns keeping `user_version=1`, `baseline="1"`,
// #9668 40 tables, and `(NULL, NULL)` rows, verify independent conservative
// #9668 per-field fallback on unknown rows, and verify disabled policy skips
// #9668 provenance reads even on a malformed mixed-NULL row while enabled policy
// #9668 (#9679) drops its plan on both `ContinueSession` and `QueueOperatorMessage`.
#[test]
fn pre_upgrade_four_column_fixture_upgrades_and_falls_back_per_field() {
    use chrono::{SecondsFormat, Utc};
    use rsid_providers::claude::LaunchConfig;
    use rsid_providers::starting_session::build_starting_session;
    use rsid_store::store::{
        SEED_SCHEMA_BASELINE_VERSION, SEED_SCHEMA_BASELINE_VERSION_KEY, Store,
    };
    use rusqlite::{Connection, params};

    if support::skip_if_already_seatbelt_confined(
        "pre_upgrade_four_column_fixture_upgrades_and_falls_back_per_field",
    ) {
        return;
    }

    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let root = base.join("pin-4col");
    let home = root.join("seed-home");
    let work = root.join("work");
    fs::create_dir_all(&home).expect("mkdir home");
    fs::create_dir_all(&work).expect("mkdir work");
    let db_path = home.join("seed.db");

    let s_model_only = Uuid::new_v4();
    let s_effort_only = Uuid::new_v4();
    let s_neither = Uuid::new_v4();
    let s_both = Uuid::new_v4();
    let s_malformed = Uuid::new_v4();

    // #9668: Build a pre-upgrade L32 4-column `seed.db` fixture before starting `seedd`.
    {
        let store = Store::open_seed(&db_path).expect("init seed.db");
        store
            .conn
            .execute_batch(
                "DROP TABLE seed_session_launch_provenance;
                 CREATE TABLE seed_session_launch_provenance (
                     session_id TEXT PRIMARY KEY NOT NULL CHECK(rsi_uuid_is_canonical(session_id))
                         REFERENCES sessions(id) ON DELETE RESTRICT,
                     launch_working_dir TEXT NOT NULL
                         CHECK(length(CAST(launch_working_dir AS BLOB)) BETWEEN 1 AND 4096
                               AND instr(launch_working_dir, char(0)) = 0),
                     launch_project_id TEXT
                         CHECK(launch_project_id IS NULL OR rsi_uuid_is_canonical(launch_project_id)),
                     recorded_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(recorded_at))
                 );
                 CREATE INDEX idx_seed_session_launch_provenance_project
                     ON seed_session_launch_provenance(launch_project_id, session_id);
                 CREATE TRIGGER seed_session_launch_provenance_no_update
                     BEFORE UPDATE ON seed_session_launch_provenance
                     BEGIN SELECT RAISE(ABORT, 'seed session launch provenance is immutable'); END;
                 CREATE TRIGGER seed_session_launch_provenance_no_delete
                     BEFORE DELETE ON seed_session_launch_provenance
                     BEGIN SELECT RAISE(ABORT, 'seed session launch provenance is retained'); END;",
            )
            .expect("recreate L32 4-column seed_session_launch_provenance");

        let pre_cols: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM pragma_table_info('seed_session_launch_provenance')",
                [],
                |row| row.get(0),
            )
            .expect("count pre-upgrade columns");
        assert_eq!(pre_cols, 4);

        let now = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
        let work_str = work.to_str().expect("utf-8 work dir");
        for (sid, model, effort) in [
            (s_model_only, Some("claude-opus-4-6"), None),
            (s_effort_only, None, Some("high")),
            (s_neither, None, None),
            (s_both, Some("claude-opus-4-6"), Some("high")),
            (s_malformed, Some("claude-opus-4-6"), None),
        ] {
            let mut cfg = LaunchConfig::for_query("pre-upgrade L32 turn 1");
            cfg.model = model.map(str::to_string);
            cfg.effort = effort.map(str::to_string);
            let mut session = build_starting_session(
                &cfg,
                sid,
                SessionProvider::Claude,
                &work,
                None,
                Default::default(),
                None,
                0,
                None,
                None,
                None,
            );
            session.claude_session_id = Some(format!("native-pre-{sid}"));
            session.status = SessionStatus::Completed;
            store.insert_session(&session).expect("insert session");
            if sid != s_malformed {
                store
                    .conn
                    .execute(
                        "INSERT INTO seed_session_launch_provenance \
                         (session_id, launch_working_dir, launch_project_id, recorded_at) \
                         VALUES (?1, ?2, NULL, ?3)",
                        params![sid.to_string(), work_str, &now],
                    )
                    .expect("insert 4-column provenance row");
            }
        }
    }

    let mut one = Instance::start(&base, "pin-4col");
    one.install_provider(CLAUDE_PIN_STUB);
    let mut client = one.client();
    run_unfenced(&mut client);

    // #9668: Verify in-place upgrade kept `user_version=1`, `baseline="1"`, 40 tables,
    // #9668: upgraded to 6 columns, and left all pre-upgrade rows `(NULL, NULL)` without rewriting.
    {
        let ro = Store::open_read_only_observer(&db_path).expect("open read-only observer");
        let uv: i32 = ro
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .expect("user_version");
        assert_eq!(uv, SEED_SCHEMA_BASELINE_VERSION);
        let baseline: String = ro
            .conn
            .query_row(
                "SELECT value FROM daemon_settings WHERE key = ?1",
                [SEED_SCHEMA_BASELINE_VERSION_KEY],
                |row| row.get(0),
            )
            .expect("baseline setting");
        assert_eq!(baseline, "1");
        let tables: i64 = ro
            .conn
            .query_row(
                "SELECT count(*) FROM main.sqlite_master WHERE type = 'table' AND name NOT GLOB 'sqlite_*'",
                [],
                |row| row.get(0),
            )
            .expect("table count");
        assert_eq!(tables, 40);
        let cols: i64 = ro
            .conn
            .query_row(
                "SELECT count(*) FROM pragma_table_info('seed_session_launch_provenance')",
                [],
                |row| row.get(0),
            )
            .expect("upgraded column count");
        assert_eq!(cols, 6);
        for sid in [s_model_only, s_effort_only, s_neither, s_both] {
            let prov = ro
                .get_session_launch_provenance(sid)
                .expect("read upgraded provenance")
                .expect("provenance row present");
            assert_eq!(prov.model_pinned_by_operator, None);
            assert_eq!(prov.effort_pinned_by_operator, None);
        }
    }

    // #9668: `(Some(model), None)` keeps the model pin and allows effort recommendation.
    // #9679: the allow case runs first, because the plain turn after a dropped
    // plan stores the default effort, which this legacy fallback reads as a pin.
    install_policy(
        &one.home,
        "#!/bin/sh\nprintf '{\"schema_version\":1,\"recommended_effort\":\"low\"}\\n'\n",
        true,
        Some(2000),
    );
    client
        .call(
            "ContinueSession",
            json!({ "session_id": s_model_only, "query": "allow effort" }),
        )
        .expect("unknown row with None effort must allow effort recommendation");
    let settled = wait_for_status(&mut client, s_model_only, SessionStatus::Completed);
    assert_eq!(settled.model.as_deref(), Some("claude-opus-4-6"));
    assert_eq!(settled.effort.as_deref(), Some("low"));
    assert_eq!(provider_calls(&one), 1);

    install_policy(
        &one.home,
        "#!/bin/sh\nprintf '{\"schema_version\":1,\"recommended_model\":\"claude-sonnet-5\"}\\n'\n",
        true,
        Some(2000),
    );
    client
        .call(
            "ContinueSession",
            json!({ "session_id": s_model_only, "query": "refuse model" }),
        )
        .expect("unknown row with persisted model must run the plain turn");
    let settled = wait_for_status(&mut client, s_model_only, SessionStatus::Completed);
    assert_eq!(settled.model.as_deref(), Some("claude-opus-4-6"));
    assert_eq!(settled.effort.as_deref(), Some("low"));
    assert_eq!(
        policy_failures(&mut client, s_model_only),
        [ERR_POLICY_PINNED_OVERRIDE_REFUSED]
    );
    assert_eq!(provider_calls(&one), 2);

    // #9668: `(None, Some(effort))` keeps the effort pin and allows model recommendation.
    install_policy(
        &one.home,
        "#!/bin/sh\nprintf '{\"schema_version\":1,\"recommended_model\":\"claude-opus-4-8\"}\\n'\n",
        true,
        Some(2000),
    );
    client
        .call(
            "ContinueSession",
            json!({ "session_id": s_effort_only, "query": "allow model" }),
        )
        .expect("unknown row with None model must allow model recommendation");
    let settled = wait_for_status(&mut client, s_effort_only, SessionStatus::Completed);
    assert_eq!(settled.model.as_deref(), Some("claude-opus-4-8"));
    assert_eq!(settled.effort.as_deref(), Some("high"));
    assert_eq!(provider_calls(&one), 3);

    install_policy(
        &one.home,
        "#!/bin/sh\nprintf '{\"schema_version\":1,\"recommended_effort\":\"low\"}\\n'\n",
        true,
        Some(2000),
    );
    client
        .call(
            "ContinueSession",
            json!({ "session_id": s_effort_only, "query": "refuse effort" }),
        )
        .expect("unknown row with persisted effort must run the plain turn");
    let settled = wait_for_status(&mut client, s_effort_only, SessionStatus::Completed);
    assert_eq!(settled.model.as_deref(), Some("claude-opus-4-8"));
    assert_eq!(settled.effort.as_deref(), Some("high"));
    assert_eq!(
        policy_failures(&mut client, s_effort_only),
        [ERR_POLICY_PINNED_OVERRIDE_REFUSED]
    );
    assert_eq!(provider_calls(&one), 4);

    // #9668: `(None, None)` allows both recommendations.
    install_policy(
        &one.home,
        "#!/bin/sh\nprintf '{\"schema_version\":1,\"recommended_model\":\"claude-sonnet-5\",\"recommended_effort\":\"medium\"}\\n'\n",
        true,
        Some(2000),
    );
    client
        .call(
            "ContinueSession",
            json!({ "session_id": s_neither, "query": "allow both" }),
        )
        .expect("unknown row with (None, None) must allow both recommendations");
    let settled = wait_for_status(&mut client, s_neither, SessionStatus::Completed);
    assert_eq!(settled.model.as_deref(), Some("claude-sonnet-5"));
    assert_eq!(settled.effort.as_deref(), Some("medium"));
    assert_eq!(provider_calls(&one), 5);

    // #9668: `(Some, Some)` keeps both pins against model and effort overrides.
    install_policy(
        &one.home,
        "#!/bin/sh\nprintf '{\"schema_version\":1,\"recommended_model\":\"claude-sonnet-5\"}\\n'\n",
        true,
        Some(2000),
    );
    client
        .call(
            "ContinueSession",
            json!({ "session_id": s_both, "query": "refuse model" }),
        )
        .expect("unknown row with (Some, Some) must run the plain turn on a model override");
    let settled = wait_for_status(&mut client, s_both, SessionStatus::Completed);
    assert_eq!(settled.model.as_deref(), Some("claude-opus-4-6"));

    install_policy(
        &one.home,
        "#!/bin/sh\nprintf '{\"schema_version\":1,\"recommended_effort\":\"low\"}\\n'\n",
        true,
        Some(2000),
    );
    client
        .call(
            "ContinueSession",
            json!({ "session_id": s_both, "query": "refuse effort" }),
        )
        .expect("unknown row with (Some, Some) must run the plain turn on an effort override");
    let settled = wait_for_status(&mut client, s_both, SessionStatus::Completed);
    assert_eq!(settled.effort.as_deref(), Some("high"));
    assert_eq!(
        policy_failures(&mut client, s_both),
        [ERR_POLICY_PINNED_OVERRIDE_REFUSED; 2]
    );
    assert_eq!(provider_calls(&one), 7);

    // #9668: Insert a malformed mixed-NULL provenance row `(1, NULL)` for `s_malformed`;
    // #9668: disabled policy must do zero store reads and still continue cleanly.
    {
        let conn = Connection::open(&db_path).expect("open seed.db");
        Store::register_sql_functions(&conn).expect("register sql fns");
        conn.busy_timeout(Duration::from_secs(10))
            .expect("busy timeout");
        let now = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
        conn.execute(
            "INSERT INTO seed_session_launch_provenance \
             (session_id, launch_working_dir, launch_project_id, recorded_at, \
              model_pinned_by_operator, effort_pinned_by_operator) \
             VALUES (?1, ?2, NULL, ?3, 1, NULL)",
            params![s_malformed.to_string(), work.to_str().expect("utf-8"), &now],
        )
        .expect("insert malformed mixed-NULL provenance row");
    }

    install_policy(&one.home, "#!/bin/sh\nexit 99\n", false, Some(2000));
    client
        .call(
            "ContinueSession",
            json!({ "session_id": s_malformed, "query": "disabled policy ignores malformed row" }),
        )
        .expect("disabled policy must do zero provenance reads and continue cleanly");
    wait_for_status(&mut client, s_malformed, SessionStatus::Completed);
    assert_eq!(provider_calls(&one), 8);

    // #9679: an enabled policy that cannot read the pins is dropped, not guessed
    // at: the turn and the queued mail both run as without a policy.
    install_policy(
        &one.home,
        "#!/bin/sh\nprintf '{\"schema_version\":1,\"tail_guidance\":\"never applied\"}\\n'\n",
        true,
        Some(2000),
    );
    client
        .call(
            "ContinueSession",
            json!({ "session_id": s_malformed, "query": "enabled policy drops on mixed-NULL" }),
        )
        .expect("a mixed-NULL provenance row must not stop the turn");
    wait_for_status(&mut client, s_malformed, SessionStatus::Completed);
    assert_eq!(provider_calls(&one), 9);
    assert_eq!(
        policy_failures(&mut client, s_malformed),
        ["policy_execution_failed"]
    );

    let queued: Value = client.read(
        "QueueOperatorMessage",
        json!({
            "session_id": s_malformed,
            "content": "queued on malformed provenance",
            "idempotency_key": "pin-4col-malformed-q1",
        }),
    );
    let qid = queued["id"].as_str().expect("queued id").to_string();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let list: Vec<Value> =
            client.read("ListOperatorMessages", json!({ "session_id": s_malformed }));
        let entry = list
            .iter()
            .find(|item| item["id"] == qid)
            .expect("queued entry");
        if entry["state"] == "delivered" && provider_calls(&one) == 10 {
            break;
        }
        assert!(
            !entry["hold_reason"].is_string(),
            "malformed provenance must not hold queued mail: {entry}"
        );
        assert!(
            Instant::now() < deadline,
            "timed out waiting for delivery: {entry}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    wait_for_status(&mut client, s_malformed, SessionStatus::Completed);
    assert_eq!(
        policy_failures(&mut client, s_malformed),
        ["policy_execution_failed"; 2]
    );

    drop(client);
    assert!(one.stop().success());
}

// #9668 Review follow-up 2: Extend Case B (model-pinned only) and Case C (effort-pinned
// #9668 only) across a first successful resumed turn, a disabled-policy turn, and policy
// #9668 re-enablement so dropping a real pin after the first resume is caught.
#[test]
fn pinned_fields_survive_resumed_turn_disabled_policy_turn_and_reenable_after_restart() {
    if support::skip_if_already_seatbelt_confined(
        "pinned_fields_survive_resumed_turn_disabled_policy_turn_and_reenable_after_restart",
    ) {
        return;
    }
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    let mut one = Instance::start(&base, "pin-f2");
    one.install_provider(CLAUDE_PIN_STUB);
    let mut client = one.client();
    run_unfenced(&mut client);

    // #9668: Launch model-pinned-only session without policy (default effort populates "max"),
    // #9668: then enable Turn-1 policy for effort-pinned-only session (recommends "claude-sonnet-5").
    let model_pinned_sid = launch_session(
        &mut client,
        json!({
            "query": "Follow-up 2 model-pinned turn 1",
            "working_dir": one.work,
            "provider": SessionProvider::Claude,
            "model": "claude-opus-4-6",
            "effort": null,
            "tags": ["pin-restart"],
        }),
    )
    .expect("launch model-pinned session");
    let mp_t1 = wait_for_status(&mut client, model_pinned_sid, SessionStatus::Completed);
    assert_eq!(mp_t1.model.as_deref(), Some("claude-opus-4-6"));
    assert_eq!(mp_t1.effort.as_deref(), Some("max"));

    install_policy(
        &one.home,
        "#!/bin/sh\nprintf '{\"schema_version\":1,\"recommended_model\":\"claude-sonnet-5\"}\\n'\n",
        true,
        Some(2000),
    );
    let effort_pinned_sid = launch_session(
        &mut client,
        json!({
            "query": "Follow-up 2 effort-pinned turn 1",
            "working_dir": one.work,
            "provider": SessionProvider::Claude,
            "model": null,
            "effort": "high",
            "tags": ["pin-restart"],
        }),
    )
    .expect("launch effort-pinned session");
    let ep_t1 = wait_for_status(&mut client, effort_pinned_sid, SessionStatus::Completed);
    assert_eq!(ep_t1.model.as_deref(), Some("claude-sonnet-5"));
    assert_eq!(ep_t1.effort.as_deref(), Some("high"));
    assert_eq!(provider_calls(&one), 2);

    drop(client);
    assert!(one.stop().success(), "clean SIGTERM exit");
    one.spawn();
    let mut client = one.client();

    // #9668: Turn 2 (first successful resumed turn with enabled policy changing unpinned field).
    install_policy(
        &one.home,
        "#!/bin/sh\nprintf '{\"schema_version\":1,\"recommended_effort\":\"low\"}\\n'\n",
        true,
        Some(2000),
    );
    client
        .call(
            "ContinueSession",
            json!({ "session_id": model_pinned_sid, "query": "mp turn 2 enabled" }),
        )
        .expect("model-pinned session allows unpinned effort on turn 2");
    let mp_t2 = wait_for_status(&mut client, model_pinned_sid, SessionStatus::Completed);
    assert_eq!(mp_t2.model.as_deref(), Some("claude-opus-4-6"));
    assert_eq!(mp_t2.effort.as_deref(), Some("low"));

    install_policy(
        &one.home,
        "#!/bin/sh\nprintf '{\"schema_version\":1,\"recommended_model\":\"claude-opus-4-8\"}\\n'\n",
        true,
        Some(2000),
    );
    client
        .call(
            "ContinueSession",
            json!({ "session_id": effort_pinned_sid, "query": "ep turn 2 enabled" }),
        )
        .expect("effort-pinned session allows unpinned model on turn 2");
    let ep_t2 = wait_for_status(&mut client, effort_pinned_sid, SessionStatus::Completed);
    assert_eq!(ep_t2.model.as_deref(), Some("claude-opus-4-8"));
    assert_eq!(ep_t2.effort.as_deref(), Some("high"));
    assert_eq!(provider_calls(&one), 4);

    // #9668: Turn 3 with policy DISABLED (`exit 99` proves policy does not run).
    install_policy(&one.home, "#!/bin/sh\nexit 99\n", false, Some(2000));
    client
        .call(
            "ContinueSession",
            json!({ "session_id": model_pinned_sid, "query": "mp turn 3 disabled" }),
        )
        .expect("model-pinned session continues cleanly with policy disabled");
    let mp_t3 = wait_for_status(&mut client, model_pinned_sid, SessionStatus::Completed);
    assert_eq!(mp_t3.model.as_deref(), Some("claude-opus-4-6"));
    assert_eq!(mp_t3.effort.as_deref(), Some("low"));

    client
        .call(
            "ContinueSession",
            json!({ "session_id": effort_pinned_sid, "query": "ep turn 3 disabled" }),
        )
        .expect("effort-pinned session continues cleanly with policy disabled");
    let ep_t3 = wait_for_status(&mut client, effort_pinned_sid, SessionStatus::Completed);
    assert_eq!(ep_t3.model.as_deref(), Some("claude-opus-4-8"));
    assert_eq!(ep_t3.effort.as_deref(), Some("high"));
    assert_eq!(provider_calls(&one), 6);

    // #9668: Re-enable policy and retry pinned overrides — real pins must still hold
    // #9679: and the turn runs on them instead of refusing.
    install_policy(
        &one.home,
        "#!/bin/sh\nprintf '{\"schema_version\":1,\"recommended_model\":\"claude-sonnet-5\"}\\n'\n",
        true,
        Some(2000),
    );
    client
        .call(
            "ContinueSession",
            json!({ "session_id": model_pinned_sid, "query": "mp turn 4 override attempt" }),
        )
        .expect("a model override after resumed + disabled turns must run the plain turn");
    let plain = wait_for_status(&mut client, model_pinned_sid, SessionStatus::Completed);
    assert_eq!(plain.model.as_deref(), Some("claude-opus-4-6"));
    assert_eq!(plain.effort.as_deref(), Some("low"));
    assert_eq!(
        policy_failures(&mut client, model_pinned_sid),
        [ERR_POLICY_PINNED_OVERRIDE_REFUSED]
    );
    assert_eq!(provider_calls(&one), 7);
    assert_provider_args(&one, 7, "claude-opus-4-6", "low");

    install_policy(
        &one.home,
        "#!/bin/sh\nprintf '{\"schema_version\":1,\"recommended_effort\":\"low\"}\\n'\n",
        true,
        Some(2000),
    );
    client
        .call(
            "ContinueSession",
            json!({ "session_id": effort_pinned_sid, "query": "ep turn 4 override attempt" }),
        )
        .expect("an effort override after resumed + disabled turns must run the plain turn");
    let plain = wait_for_status(&mut client, effort_pinned_sid, SessionStatus::Completed);
    assert_eq!(plain.model.as_deref(), Some("claude-opus-4-8"));
    assert_eq!(plain.effort.as_deref(), Some("high"));
    assert_eq!(
        policy_failures(&mut client, effort_pinned_sid),
        [ERR_POLICY_PINNED_OVERRIDE_REFUSED]
    );
    assert_eq!(provider_calls(&one), 8);
    assert_provider_args(&one, 8, "claude-opus-4-8", "high");

    // #9668: Unpinned fields also remain unpinned after the disabled turn and re-enablement.
    install_policy(
        &one.home,
        "#!/bin/sh\nprintf '{\"schema_version\":1,\"recommended_effort\":\"medium\"}\\n'\n",
        true,
        Some(2000),
    );
    client
        .call(
            "ContinueSession",
            json!({ "session_id": model_pinned_sid, "query": "mp turn 4 unpinned effort" }),
        )
        .expect("unpinned effort must still switch after disabled turn and re-enable");
    let mp_t4 = wait_for_status(&mut client, model_pinned_sid, SessionStatus::Completed);
    assert_eq!(mp_t4.model.as_deref(), Some("claude-opus-4-6"));
    assert_eq!(mp_t4.effort.as_deref(), Some("medium"));
    assert_provider_args(&one, 9, "claude-opus-4-6", "medium");

    install_policy(
        &one.home,
        "#!/bin/sh\nprintf '{\"schema_version\":1,\"recommended_model\":\"claude-sonnet-5\"}\\n'\n",
        true,
        Some(2000),
    );
    client
        .call(
            "ContinueSession",
            json!({ "session_id": effort_pinned_sid, "query": "ep turn 4 unpinned model" }),
        )
        .expect("unpinned model must still switch after disabled turn and re-enable");
    let ep_t4 = wait_for_status(&mut client, effort_pinned_sid, SessionStatus::Completed);
    assert_eq!(ep_t4.model.as_deref(), Some("claude-sonnet-5"));
    assert_eq!(ep_t4.effort.as_deref(), Some("high"));
    assert_eq!(provider_calls(&one), 10);
    assert_provider_args(&one, 10, "claude-sonnet-5", "high");

    drop(client);
    assert!(one.stop().success());
}
