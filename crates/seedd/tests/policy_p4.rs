//! #9603: End-to-end `seedd` integration tests for `P4` / `D3c` constrained
//! turn-policy subprocess (`SeedPolicySnapshotV1 -> SeedPolicyPlanV1`) and
//! `P6` tail composition:
//!
//! 1. Absent or disabled `<seed_home>/grown/policy` leaves launch byte-identical
//!    with zero staging and zero subprocess spawn.
//! 2. Verified `0700` `seed-policy` runs from an immutable `0500` staged image
//!    under OS filesystem/socket confinement (`LandlockFence` / Seatbelt, zero
//!    Unix sockets, zero access to `seed.db` / `operator.key` / outside paths)
//!    with a stripped environment (zero secrets/socket/`HOME`) in a fresh empty
//!    `0700` cwd cleaned up on drop, proposes valid unpinned model/effort across
//!    both Turn 1 and Turn 2+ (proving unpinned Turn-1 policy recommendations do
//!    not falsely pin Turn 2) + on-demand `D2` recall + `tail_guidance`, keeps
//!    `P6` static system prompt / `grown/instructions` untouched, scopes recall
//!    strictly to immutable launch provenance (even after `UpdateSessionProject`),
//!    and stores only clean user text in `sessions.query`, `conversation_events`,
//!    and durable continue retry fingerprints.
//! 3. Invalid unpinned model/effort recommendations for the session's provider are
//!    ignored safely without breaking launch.
//! 4. Tampered `seed-policy` digest, symlinked binary/manifest, non-`0600`
//!    manifest, non-`0700` policy dir, group/world-writable binary, timeout hang
//!    with a `setsid`-detached sleeper holding stdio open, >64 KiB stdout, and
//!    pinned model/effort override proposals all fail closed BEFORE provider spawn.

mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rsi_common::rpc::{ConversationBatchResponse, INVALID_PARAMS, RpcError};
use rsi_common::seed_memory::SEED_MEMORY_RECALL_HEADER;
use rsi_common::seed_policy::{
    ERR_POLICY_EXECUTION_FAILED, ERR_POLICY_INTEGRITY_REFUSED, ERR_POLICY_OUTPUT_TOO_LARGE,
    ERR_POLICY_PINNED_OVERRIDE_REFUSED, ERR_POLICY_PLAN_INVALID, ERR_POLICY_TIMEOUT,
    SEED_POLICY_SCHEMA_VERSION, SEED_POLICY_TAIL_END, SEED_POLICY_TAIL_START,
};
use rsi_common::types::{
    ConversationEvent, EventType, Project, Role, Session, SessionProvider, SessionStatus,
};
use rsid_ops::seed_instructions::{
    SeedInstructionEditRequest, SeedInstructionScope, SeedInstructionSlot, apply_slot_edit,
    load_effective_instructions,
};
use rsid_ops::seed_policy_runner::{
    POLICY_BIN_DIR_NAME, POLICY_DIR_NAME, POLICY_EXECUTABLE_NAME, POLICY_GROWN_DIR_NAME,
    POLICY_MANIFEST_FILENAME, POLICY_RUNTIME_DIR_NAME, SeedPolicyManifestV1, sha256_hex_digest,
};
use serde_json::{Value, json};
use support::{Client, Instance, disk_scratch, repository, scratch};
use uuid::Uuid;

// #9603: Stand-in Claude provider recording exact argv, --model, --effort,
// #9603: --system-prompt, and exact prompt (supporting both argv and stdin after `--`).
const CLAUDE_POLICY_STUB: &str = r#"#!/bin/sh
set -eu
dir="$(dirname "$0")"
n=$(($(cat "$dir/calls" 2>/dev/null || echo 0) + 1))
echo "$n" > "$dir/calls"
printf '%s\n' "$*" > "$dir/argv-$n.txt"

native="native-policy-p4-$n"
model=""
effort=""
sysprompt=""
prev=""
last=""
for arg in "$@"; do
  if [ "$prev" = "--resume" ]; then native="$arg"; fi
  if [ "$prev" = "--model" ]; then model="$arg"; fi
  if [ "$prev" = "--effort" ]; then effort="$arg"; fi
  if [ "$prev" = "--system-prompt" ]; then sysprompt="$arg"; fi
  case "$arg" in
    --resume=*) native="${arg#--resume=}";;
    --model=*) model="${arg#--model=}";;
    --effort=*) effort="${arg#--effort=}";;
    --system-prompt=*) sysprompt="${arg#--system-prompt=}";;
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
printf '%s' "$sysprompt" > "$dir/system-prompt-$n.txt"
printf '%s' "$prompt" > "$dir/prompt-$n.txt"

printf '{"type":"system","subtype":"init","session_id":"%s","model":"%s","claude_code_version":"0.0.0-fake"}\n' "$native" "${model:-fake-model}"
printf '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"policy-p4-ack-%s"}]}}\n' "$n"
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

fn refusal_code(err: &RpcError) -> Option<&str> {
    err.data
        .as_ref()
        .and_then(|data| data.get("code"))
        .and_then(Value::as_str)
}

// #9621: Assert policy StructuredRpc refusal carries single "{code}: " message prefix and unprefixed data["detail"].
fn assert_policy_refusal(err: &RpcError, expected_code: &str) {
    assert_eq!(err.code, INVALID_PARAMS, "{err:?}");
    assert_eq!(refusal_code(err), Some(expected_code), "{err:?}");
    let single_prefix = format!("{expected_code}: ");
    let doubled_prefix = format!("{expected_code}: {expected_code}: ");
    assert!(
        err.message.starts_with(&single_prefix),
        "expected single prefix `{single_prefix}` in message: {:?}",
        err.message
    );
    assert!(
        !err.message.starts_with(&doubled_prefix),
        "unexpected doubled prefix `{doubled_prefix}` in message: {:?}",
        err.message
    );
    let detail = err
        .data
        .as_ref()
        .and_then(|data| data.get("detail"))
        .and_then(Value::as_str)
        .expect("refusal data.detail string");
    assert!(!detail.is_empty(), "empty data.detail in {err:?}");
    assert!(
        !detail.starts_with(&format!("{expected_code}:")),
        "data.detail must not start with `{expected_code}:`: {detail:?}"
    );
    assert_eq!(err.message, format!("{expected_code}: {detail}"));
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

fn poll_events(client: &mut Client, session_id: Uuid) -> Vec<ConversationEvent> {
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

fn install_policy(
    seed_home: &Path,
    script: &str,
    enabled: bool,
    timeout_ms: Option<u64>,
) -> (PathBuf, PathBuf) {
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
    (manifest_path, exe)
}

/// #9603 Test 1: Absent or disabled `<seed_home>/grown/policy` leaves launch
/// byte-identical with zero runtime staging and zero policy subprocess spawn.
#[test]
fn absent_and_disabled_policy_leaves_launch_byte_identical() {
    if support::skip_if_already_seatbelt_confined(
        "absent_and_disabled_policy_leaves_launch_byte_identical",
    ) {
        return;
    }
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    // #9621: Keep Instance::start name short so macOS canary socket paths stay under SUN_LEN (103 bytes).
    let mut one = Instance::start(&base, "p4-off");
    one.install_provider(CLAUDE_POLICY_STUB);
    let mut client = one.client();
    run_unfenced(&mut client);

    let query = "Summarize exact diff without adding notes.";
    let sys_prompt = "Static operator system prompt for P6 check.";

    // #9603: Launch 1 runs with policy directory completely absent.
    let s1 = launch_session(
        &mut client,
        json!({
            "query": query,
            "working_dir": one.work,
            "provider": SessionProvider::Claude,
            "model": "claude-sonnet-5",
            "system_prompt": sys_prompt,
            "tags": ["policy-p4"],
        }),
    )
    .expect("launch without policy");
    wait_for_status(&mut client, s1, SessionStatus::Completed);
    let prompt_1 = read_bin_file(&one, "prompt-1.txt");
    let sys_1 = read_bin_file(&one, "system-prompt-1.txt");
    let model_1 = read_bin_file(&one, "model-1.txt");
    let effort_1 = read_bin_file(&one, "effort-1.txt");
    assert_eq!(prompt_1, query);
    assert_eq!(sys_1, sys_prompt);

    // #9603: Install disabled policy whose binary exits 99 if ever executed.
    install_policy(&one.home, "#!/bin/sh\nexit 99\n", false, Some(1000));

    // #9603: Launch 2 with enabled == false must be byte-identical to Launch 1.
    let s2 = launch_session(
        &mut client,
        json!({
            "query": query,
            "working_dir": one.work,
            "provider": SessionProvider::Claude,
            "model": "claude-sonnet-5",
            "system_prompt": sys_prompt,
            "tags": ["policy-p4"],
        }),
    )
    .expect("launch with disabled policy");
    wait_for_status(&mut client, s2, SessionStatus::Completed);

    assert!(
        !one.home
            .join(POLICY_GROWN_DIR_NAME)
            .join(POLICY_RUNTIME_DIR_NAME)
            .exists(),
        "disabled policy must not stage .policy-runtime"
    );
    assert_eq!(read_bin_file(&one, "prompt-2.txt"), prompt_1);
    assert_eq!(read_bin_file(&one, "system-prompt-2.txt"), sys_1);
    assert_eq!(read_bin_file(&one, "model-2.txt"), model_1);
    assert_eq!(read_bin_file(&one, "effort-2.txt"), effort_1);
    assert_eq!(provider_calls(&one), 2);

    assert!(one.stop().success());
}

/// #9603 Test 2: Verified `0700` `seed-policy` proves OS filesystem/socket confinement
/// (zero reads of `seed.db`/`operator.key`/`manifest.json`, zero writes outside `cwd` or
/// into staged `0500` executable dir) and clean environment (zero secrets/socket/`HOME`),
/// proposes unpinned model/effort on BOTH Turn 1 and Turn 2+ (proving Turn 1's unpinned
/// policy choice does not lock out Turn 2!), requests on-demand `D2` recall + `tail_guidance`,
/// keeps `P6` static system prompt / grown instructions untouched, scopes recall strictly
/// to immutable launch provenance (even after `UpdateSessionProject`!), and stores only
/// clean user text in `sessions.query`, `conversation_events`, and continue fingerprints.
#[test]
fn verified_policy_clean_env_immutable_provenance_recall_p6_tail_and_clean_events() {
    if support::skip_if_already_seatbelt_confined(
        "verified_policy_clean_env_immutable_provenance_recall_p6_tail_and_clean_events",
    ) {
        return;
    }
    let scratch = disk_scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    // #9621: Keep Instance::start_with_env name short so macOS canary socket paths stay under SUN_LEN (103 bytes).
    let mut one = Instance::start_with_env(
        &base,
        "p4-e2e",
        vec![
            (
                "ANTHROPIC_API_KEY".to_string(),
                "decoy-anthropic-secret-value".to_string(),
            ),
            (
                "OPENAI_API_KEY".to_string(),
                "decoy-openai-secret-value".to_string(),
            ),
            (
                "SEED_POLICY_SECRET_PROBE".to_string(),
                "must-never-leak-to-policy".to_string(),
            ),
        ],
    );
    one.install_provider(CLAUDE_POLICY_STUB);
    let mut client = one.client();
    run_unfenced(&mut client);

    let repo_a = repository(&one.work.join("alpha-service"));
    let repo_b = repository(&one.work.join("beta-service"));
    let proj_a: Project = client.read(
        "CreateProject",
        json!({ "name": "alpha-service", "path": repo_a }),
    );
    let proj_b: Project = client.read(
        "CreateProject",
        json!({ "name": "beta-service", "path": repo_b }),
    );

    // #9603: Seed D2 memory in Project A, Project B, and Personal scope.
    client
        .call(
            "SeedMemoryNote",
            json!({
                "scope": { "kind": "project", "project_id": proj_a.id },
                "kind": "fact",
                "text": "ALPHA-WAL-FACT: checkpoint interval is 4096 pages.",
                "claim_operator_direct": true,
            }),
        )
        .expect("note project A memory");
    client
        .call(
            "SeedMemoryNote",
            json!({
                "scope": { "kind": "project", "project_id": proj_b.id },
                "kind": "fact",
                "text": "BETA-ONLY-SECRET: WAL checkpoint interval is 99999.",
                "claim_operator_direct": true,
            }),
        )
        .expect("note project B memory");
    client
        .call(
            "SeedMemoryNote",
            json!({
                "scope": { "kind": "personal" },
                "kind": "decision",
                "text": "PERSONAL-PREF: keep WAL summaries concise.",
                "claim_operator_direct": true,
            }),
        )
        .expect("note personal memory");

    // #9603: Seed a P5/P6 grown instruction slot to verify P6 prefix stability and digest propagation.
    apply_slot_edit(
        &one.home,
        &SeedInstructionEditRequest {
            scope: SeedInstructionScope::Personal,
            slot: SeedInstructionSlot::BaseRules,
            content: "P6-STATIC-RULE: always verify invariants before editing.".to_string(),
            reason: "p4 policy test fixture".to_string(),
            motivation: None,
        },
        &[],
    )
    .expect("write grown instruction slot");
    let expected_instructions = load_effective_instructions(&one.home, Some(proj_a.id))
        .expect("load grown instructions")
        .expect("grown instructions present");

    // #9603: Policy script proves OS confinement (cannot read seed.db/operator.key/manifest,
    // #9603: cannot write outside cwd or into staged executable dir, cannot connect to the
    // #9603: live seedd Unix socket or open TCP sockets), proves clean env, validates
    // #9603: snapshot provenance/pin fields, and emits facts inside `tail_guidance`.
    let outside_probe = one.work.join("policy-escape-probe.txt");
    let seed_db_path = one.home.join("seed.db");
    let operator_key_path = one.home.join("operator.key");
    let manifest_path = one
        .home
        .join(POLICY_GROWN_DIR_NAME)
        .join(POLICY_DIR_NAME)
        .join(POLICY_MANIFEST_FILENAME);
    #[cfg(all(
        target_os = "linux",
        target_pointer_width = "64",
        target_endian = "little",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    let tcp_socket_check = r#"
if /bin/bash -c 'exec 3<>/dev/tcp/127.0.0.1/1' 2>"$cwd/tcp.err"; then
  echo "FAIL: tcp socket opened" >&2; exit 33
fi
case "$(cat "$cwd/tcp.err")" in
  *"Operation not permitted"*) ;;
  *) echo "FAIL: expected EPERM from seccomp socket filter, got: $(cat "$cwd/tcp.err")" >&2; exit 34 ;;
esac
"#;
    #[cfg(not(all(
        target_os = "linux",
        target_pointer_width = "64",
        target_endian = "little",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )))]
    let tcp_socket_check = "";
    let policy_script = format!(
        r#"#!/bin/sh
set -eu
snap="$(cat)"
cwd="$(pwd -P)"
entries="$(ls -A "$cwd" | wc -l | tr -d ' ')"

if cat '{seed_db}' >/dev/null 2>&1; then echo "FAIL: seed.db readable" >&2; exit 21; fi
if cat '{operator_key}' >/dev/null 2>&1; then echo "FAIL: operator.key readable" >&2; exit 22; fi
if cat '{manifest}' >/dev/null 2>&1; then echo "FAIL: manifest.json readable" >&2; exit 23; fi
if touch '{outside}' 2>/dev/null; then echo "FAIL: outside writable" >&2; exit 24; fi
if touch "$(dirname "$0")/tamper" 2>/dev/null; then echo "FAIL: staged exe dir writable" >&2; exit 25; fi
if [ -x /usr/bin/curl ]; then
  rc=0
  /usr/bin/curl -q --silent --show-error --max-time 2 --unix-socket '{daemon_sock}' http://localhost/ >/dev/null 2>"$cwd/sock.err" || rc=$?
  if [ "$rc" -ne 7 ]; then
    echo "FAIL: expected curl connect refusal (rc=7) on seedd socket, got rc=$rc: $(cat "$cwd/sock.err")" >&2; exit 32
  fi
elif [ -x /usr/bin/nc ]; then
  if /usr/bin/nc -U -w 2 '{daemon_sock}' </dev/null >/dev/null 2>&1; then
    echo "FAIL: seedd socket connected via nc" >&2; exit 32
  fi
elif [ -x /usr/bin/socat ]; then
  if /usr/bin/socat -T 2 -u /dev/null "UNIX-CONNECT:{daemon_sock}" >/dev/null 2>&1; then
    echo "FAIL: seedd socket connected via socat" >&2; exit 32
  fi
else
  echo "FAIL: no unix socket client installed" >&2; exit 32
fi
{tcp_socket_check}
if [ -n "${{HOME-}}" ] || [ -n "${{SEED_HOME-}}" ] || [ -n "${{SEED_DAEMON_SOCKET_PATH-}}" ]; then
  echo "FAIL: forbidden env var set" >&2; exit 26
fi
if [ -n "${{ANTHROPIC_API_KEY-}}" ] || [ -n "${{OPENAI_API_KEY-}}" ] || [ -n "${{SEED_POLICY_SECRET_PROBE-}}" ]; then
  echo "FAIL: secret env var leaked" >&2; exit 27
fi
if [ "${{LANG-}}" != "C.UTF-8" ] || [ "${{TZ-}}" != "UTC" ]; then
  echo "FAIL: expected LANG=C.UTF-8 TZ=UTC" >&2; exit 28
fi

case "$snap" in
  *'"launch_project_id":"{proj_a}"'*) ;;
  *) echo "FAIL: launch_project_id mismatch" >&2; exit 29 ;;
esac
case "$snap" in
  *'"model_pinned_by_operator":false'*'"effort_pinned_by_operator":false'*) ;;
  *) echo "FAIL: operator pins must remain false across unpinned turns" >&2; exit 30 ;;
esac
case "$snap" in
  *'"grown_instructions_digest":"{digest}"'*) ;;
  *) echo "FAIL: grown_instructions_digest mismatch" >&2; exit 31 ;;
esac

raw_env=""
if [ -r "/proc/$$/environ" ]; then
  raw_env="$(tr '\0' ',' < "/proc/$$/environ")"
fi

case "$snap" in
  *'"is_resume":false'*)
    printf '{{"schema_version":1,"recommended_model":"claude-sonnet-5","recommended_effort":"high","recall_query":"WAL","recall_limit":4,"include_personal_recall":true,"tail_guidance":"CONFINED=ok CWD=%s ENTRIES=%s RAW_ENV=%s Check WAL checkpoints before changing storage.","reason":"turn1-wal-policy"}}\n' "$cwd" "$entries" "$raw_env"
    ;;
  *'Follow-up storage audit.'*)
    printf '{{"schema_version":1,"recommended_model":"claude-opus-4-8","recommended_effort":"medium","recall_limit":8,"include_personal_recall":false,"tail_guidance":"CONFINED=ok CWD=%s ENTRIES=%s RAW_ENV=%s Stay strictly inside Project A context.","reason":"turn2-unpinned-switch"}}\n' "$cwd" "$entries" "$raw_env"
    ;;
  *)
    printf '{{"schema_version":1,"recommended_model":"claude-sonnet-5","recommended_effort":"low","recall_limit":8,"include_personal_recall":false,"tail_guidance":"CONFINED=ok CWD=%s ENTRIES=%s Stay strictly inside Project A queued context.","reason":"turn3-queued-policy"}}\n' "$cwd" "$entries"
    ;;
esac
"#,
        seed_db = seed_db_path.display(),
        operator_key = operator_key_path.display(),
        manifest = manifest_path.display(),
        outside = outside_probe.display(),
        daemon_sock = one.socket.display(),
        tcp_socket_check = tcp_socket_check,
        proj_a = proj_a.id,
        digest = expected_instructions.digest,
    );
    install_policy(&one.home, &policy_script, true, Some(2000));

    // #9603: Turn 1: Unpinned launch in Project A.
    let turn1_query = "Inspect WAL checkpoint behavior.";
    let explicit_sys = "Explicit operator system prompt.";
    let session_id = launch_session(
        &mut client,
        json!({
            "query": turn1_query,
            "working_dir": repo_a,
            "project_id": proj_a.id,
            "provider": SessionProvider::Claude,
            "model": null,
            "effort": null,
            "system_prompt": explicit_sys,
            "tags": ["policy-p4"],
        }),
    )
    .expect("launch with verified confined policy");
    let settled_1 = wait_for_status(&mut client, session_id, SessionStatus::Completed);
    assert!(
        !outside_probe.exists(),
        "confined policy must never create outside probe file"
    );

    // #9603: Verify unpinned Turn-1 model & effort were applied cleanly.
    assert_eq!(settled_1.model.as_deref(), Some("claude-sonnet-5"));
    assert_eq!(settled_1.effort.as_deref(), Some("high"));
    assert_eq!(read_bin_file(&one, "model-1.txt"), "claude-sonnet-5");
    assert_eq!(read_bin_file(&one, "effort-1.txt"), "high");

    // #9603: Verify P6 static prefix (--system-prompt) is untouched by policy tail.
    let sys_1 = read_bin_file(&one, "system-prompt-1.txt");
    assert!(sys_1.contains("P6-STATIC-RULE"), "{sys_1}");
    assert!(sys_1.contains(explicit_sys), "{sys_1}");
    assert!(!sys_1.contains("ALPHA-WAL-FACT"), "{sys_1}");
    assert!(!sys_1.contains(SEED_POLICY_TAIL_START), "{sys_1}");
    assert!(
        !sys_1.contains("Check WAL checkpoints before changing storage."),
        "{sys_1}"
    );

    // #9603: Verify Turn-1 prompt delivers Project A + Personal recall + confinement facts at tail.
    let prompt_1 = read_bin_file(&one, "prompt-1.txt");
    assert!(
        prompt_1.starts_with(&format!("{turn1_query}\n\n{SEED_POLICY_TAIL_START}\n")),
        "{prompt_1}"
    );
    assert!(prompt_1.contains(SEED_MEMORY_RECALL_HEADER), "{prompt_1}");
    assert!(prompt_1.contains("ALPHA-WAL-FACT"), "{prompt_1}");
    assert!(prompt_1.contains("PERSONAL-PREF"), "{prompt_1}");
    assert!(prompt_1.contains("CONFINED=ok "), "{prompt_1}");
    assert!(prompt_1.contains("ENTRIES=0 "), "{prompt_1}");
    assert!(
        prompt_1.contains("Check WAL checkpoints before changing storage."),
        "{prompt_1}"
    );
    assert!(
        prompt_1.ends_with(&format!("\n{SEED_POLICY_TAIL_END}")),
        "{prompt_1}"
    );
    assert!(
        !prompt_1.contains("BETA-ONLY-SECRET"),
        "project B memory must NEVER leak into project A session: {prompt_1}"
    );
    assert_eq!(
        settled_1.query, turn1_query,
        "sessions.query must record only the clean original user query"
    );

    // #9603: Verify isolated cwd cleaned up and exact Linux execve env contains only LANG & TZ.
    let cwd_1 = prompt_1
        .split_whitespace()
        .find_map(|tok| tok.strip_prefix("CWD="))
        .expect("CWD token in prompt_1");
    assert!(
        !Path::new(cwd_1).exists(),
        "isolated policy cwd {cwd_1} must be cleaned up on drop"
    );
    #[cfg(target_os = "linux")]
    {
        let raw_env = prompt_1
            .split_whitespace()
            .find_map(|tok| tok.strip_prefix("RAW_ENV="))
            .expect("RAW_ENV token in prompt_1");
        let mut pairs: Vec<&str> = raw_env.split(',').filter(|s| !s.is_empty()).collect();
        pairs.sort();
        assert_eq!(pairs, vec!["LANG=C.UTF-8", "TZ=UTC"]);
    }

    // #9603: Reassign session to Project B via UpdateSessionProject; immutable launch provenance
    // #9603: must keep policy recall bound strictly to Project A on Turn 2, AND unpinned
    // #9603: launch pin tracking must permit Turn-2 policy model/effort recommendation!
    client
        .call(
            "UpdateSessionProject",
            json!({ "session_id": session_id, "project_id": proj_b.id }),
        )
        .expect("reassign session to project B");

    let turn2_query = "Follow-up storage audit.";
    client
        .call(
            "ContinueSession",
            json!({
                "session_id": session_id,
                "query": turn2_query,
                "idempotency_key": "p4-continue-key-1",
            }),
        )
        .expect("continue session with unpinned turn-2 recommendation");
    let settled_2 = wait_for_status(&mut client, session_id, SessionStatus::Completed);

    // #9603: Verify Turn-2 unpinned policy model/effort recommendation applied cleanly.
    assert_eq!(settled_2.model.as_deref(), Some("claude-opus-4-8"));
    assert_eq!(settled_2.effort.as_deref(), Some("medium"));
    assert_eq!(read_bin_file(&one, "model-2.txt"), "claude-opus-4-8");
    assert_eq!(read_bin_file(&one, "effort-2.txt"), "medium");

    let prompt_2 = read_bin_file(&one, "prompt-2.txt");
    assert!(
        prompt_2.starts_with(&format!("{turn2_query}\n\n{SEED_POLICY_TAIL_START}\n")),
        "{prompt_2}"
    );
    assert!(prompt_2.contains("ALPHA-WAL-FACT"), "{prompt_2}");
    assert!(
        !prompt_2.contains("PERSONAL-PREF"),
        "include_personal_recall=false must exclude personal items: {prompt_2}"
    );
    assert!(
        !prompt_2.contains("BETA-ONLY-SECRET"),
        "reassigned project B memory must NEVER appear in recall: {prompt_2}"
    );
    assert!(
        prompt_2.contains("Stay strictly inside Project A context."),
        "{prompt_2}"
    );

    // #9603: Verify `conversation_events` recorded ONLY the clean unaugmented user turn text.
    let events_2 = poll_events(&mut client, session_id);
    let user_msgs: Vec<&str> = events_2
        .iter()
        .filter(|ev| ev.event_type == EventType::Message && ev.role == Some(Role::User))
        .map(|ev| ev.content.as_str())
        .collect();
    assert_eq!(user_msgs, vec![turn2_query]);

    // #9603: Verify retry fingerprint stayed bound to clean original query (replay vs conflict).
    let replay_err = client
        .call(
            "ContinueSession",
            json!({
                "session_id": session_id,
                "query": turn2_query,
                "idempotency_key": "p4-continue-key-1",
            }),
        )
        .expect_err("idempotency key replay");
    assert_eq!(refusal_code(&replay_err), Some("turn_attempt_uncertain"));
    assert_eq!(
        replay_err
            .data
            .as_ref()
            .and_then(|d| d.get("replayed"))
            .and_then(Value::as_bool),
        Some(true)
    );
    let conflict_err = client
        .call(
            "ContinueSession",
            json!({
                "session_id": session_id,
                "query": "Different prompt on reused key",
                "idempotency_key": "p4-continue-key-1",
            }),
        )
        .expect_err("reused key with different query must conflict");
    assert_eq!(
        refusal_code(&conflict_err),
        Some("continue_idempotency_key_conflict")
    );

    // #9603: Turn 3: Queued operator message also evaluates policy, switches unpinned
    // #9603: model/effort, appends Project A recall at tail, and stores clean user text.
    let turn3_query = "Queued operator storage follow-up.";
    client
        .call(
            "QueueOperatorMessage",
            json!({
                "session_id": session_id,
                "content": turn3_query,
                "idempotency_key": "p4-queued-msg-1",
            }),
        )
        .expect("queue operator message");

    let deadline = Instant::now() + Duration::from_secs(30);
    while provider_calls(&one) < 3 {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for queued operator message turn"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    let settled_3 = wait_for_status(&mut client, session_id, SessionStatus::Completed);
    assert_eq!(settled_3.model.as_deref(), Some("claude-sonnet-5"));
    assert_eq!(settled_3.effort.as_deref(), Some("low"));

    let prompt_3 = read_bin_file(&one, "prompt-3.txt");
    assert!(
        prompt_3.contains(&format!("{turn3_query}\n\n{SEED_POLICY_TAIL_START}\n")),
        "{prompt_3}"
    );
    assert!(
        prompt_3.ends_with(&format!("\n{SEED_POLICY_TAIL_END}")),
        "{prompt_3}"
    );
    assert!(prompt_3.contains("ALPHA-WAL-FACT"), "{prompt_3}");
    assert!(!prompt_3.contains("BETA-ONLY-SECRET"), "{prompt_3}");

    let events_3 = poll_events(&mut client, session_id);
    let user_msgs_3: Vec<&str> = events_3
        .iter()
        .filter(|ev| ev.event_type == EventType::Message && ev.role == Some(Role::User))
        .map(|ev| ev.content.as_str())
        .collect();
    assert_eq!(user_msgs_3, vec![turn2_query, turn3_query]);
    assert!(
        user_msgs_3
            .iter()
            .all(|msg| !msg.contains(SEED_POLICY_TAIL_START) && !msg.contains("ALPHA-WAL-FACT")),
        "stored user events must stay strictly unaugmented: {user_msgs_3:?}"
    );

    // #9603: Confirm zero leftover per-invocation staging/cwd dirs in `.policy-runtime`.
    let runtime_dir = one
        .home
        .join(POLICY_GROWN_DIR_NAME)
        .join(POLICY_RUNTIME_DIR_NAME);
    let leftover: Vec<_> = fs::read_dir(&runtime_dir)
        .expect("read .policy-runtime")
        .map(|e| e.expect("entry").file_name())
        .collect();
    assert!(
        leftover.is_empty(),
        "per-invocation staged dirs must be cleaned up: {leftover:?}"
    );

    assert!(one.stop().success());
}

/// #9603 Test 3: When unpinned, invalid cross-provider `recommended_model` /
/// `recommended_effort` proposals are safely ignored rather than applied.
#[test]
fn unpinned_invalid_provider_model_and_effort_are_not_applied() {
    if support::skip_if_already_seatbelt_confined(
        "unpinned_invalid_provider_model_and_effort_are_not_applied",
    ) {
        return;
    }
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    // #9621: Keep Instance::start name short so macOS canary socket paths stay under SUN_LEN (103 bytes).
    let mut one = Instance::start(&base, "p4-model");
    one.install_provider(CLAUDE_POLICY_STUB);
    let mut client = one.client();
    run_unfenced(&mut client);

    // #9603: Propose a Codex model + Codex-only `ultra` effort for a Claude launch.
    let script = "#!/bin/sh\nprintf '{\"schema_version\":1,\"recommended_model\":\"gpt-6-sol\",\"recommended_effort\":\"ultra\",\"tail_guidance\":\"Keep default provider model.\"}\\n'\n";
    install_policy(&one.home, script, true, Some(2000));

    let sid = launch_session(
        &mut client,
        json!({
            "query": "Check provider model guard.",
            "working_dir": one.work,
            "provider": SessionProvider::Claude,
            "model": null,
            "effort": null,
            "tags": ["policy-p4"],
        }),
    )
    .expect("launch with invalid unpinned model should ignore bad recommendation");
    let settled = wait_for_status(&mut client, sid, SessionStatus::Completed);
    assert_eq!(settled.model, None);
    assert_eq!(settled.effort, None);
    assert_eq!(read_bin_file(&one, "model-1.txt"), "");
    assert_eq!(read_bin_file(&one, "effort-1.txt"), "");
    assert!(
        read_bin_file(&one, "prompt-1.txt").contains("Keep default provider model."),
        "valid tail_guidance still applies"
    );

    assert!(one.stop().success());
}

/// #9603 Test 4: Tampered digest, symlinked binary/manifest, non-`0600` manifest,
/// non-`0700` policy dir, group/world-writable binary, timeout hang with a `setsid`
/// detached sleeper holding stdio open, >64 KiB stdout, and pinned model/effort
/// override proposals ALL fail closed BEFORE provider spawn on `LaunchSession` and
/// `ContinueSession`.
#[test]
fn fail_closed_integrity_timeout_oversized_and_pinned_override_before_provider_spawn() {
    if support::skip_if_already_seatbelt_confined(
        "fail_closed_integrity_timeout_oversized_and_pinned_override_before_provider_spawn",
    ) {
        return;
    }
    let scratch = scratch();
    let base = scratch.path().canonicalize().expect("canonical scratch");
    // #9621: Keep Instance::start name short so macOS canary socket paths stay under SUN_LEN (103 bytes).
    let mut one = Instance::start(&base, "p4-deny");
    one.install_provider(CLAUDE_POLICY_STUB);
    let mut client = one.client();
    run_unfenced(&mut client);

    let ok_script = "#!/bin/sh\nprintf '{\"schema_version\":1}\\n'\n";
    let base_launch = |model: Option<&str>, effort: Option<&str>| {
        json!({
            "query": "Must fail closed before spawn.",
            "working_dir": one.work,
            "provider": SessionProvider::Claude,
            "model": model,
            "effort": effort,
            "tags": ["policy-p4"],
        })
    };

    // #9603: 1. Tampered `bin/seed-policy` digest.
    {
        let (_manifest, exe) = install_policy(&one.home, ok_script, true, Some(1000));
        fs::write(
            &exe,
            "#!/bin/sh\nprintf '{\"schema_version\":1,\"reason\":\"tampered\"}\\n'\n",
        )
        .expect("tamper exe");
        let err = launch_session(&mut client, base_launch(None, None))
            .expect_err("tampered digest must fail closed");
        assert_policy_refusal(&err, ERR_POLICY_INTEGRITY_REFUSED);
        assert_eq!(provider_calls(&one), 0);
    }

    // #9603: 2. Symlinked `bin/seed-policy`.
    {
        let outside = one.work.join("outside-policy-bin");
        fs::write(&outside, ok_script).expect("write outside bin");
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o700)).expect("chmod outside");
        let (_manifest, exe) = install_policy(&one.home, ok_script, true, Some(1000));
        fs::remove_file(&exe).expect("remove real exe");
        std::os::unix::fs::symlink(&outside, &exe).expect("symlink exe");
        let err = launch_session(&mut client, base_launch(None, None))
            .expect_err("symlinked binary must fail closed");
        assert_policy_refusal(&err, ERR_POLICY_INTEGRITY_REFUSED);
        assert_eq!(provider_calls(&one), 0);
    }

    // #9603: 3. Symlinked `manifest.json`.
    {
        let (manifest, _exe) = install_policy(&one.home, ok_script, true, Some(1000));
        let outside_manifest = one.work.join("outside-manifest.json");
        fs::rename(&manifest, &outside_manifest).expect("move manifest");
        std::os::unix::fs::symlink(&outside_manifest, &manifest).expect("symlink manifest");
        let err = launch_session(&mut client, base_launch(None, None))
            .expect_err("symlinked manifest must fail closed");
        assert_policy_refusal(&err, ERR_POLICY_INTEGRITY_REFUSED);
        assert_eq!(provider_calls(&one), 0);
    }

    // #9603: 4. Strict mode enforcement: 0644 manifest, 0750 policy dir, 0720 binary.
    {
        let (manifest, exe) = install_policy(&one.home, ok_script, true, Some(1000));
        fs::set_permissions(&manifest, fs::Permissions::from_mode(0o644)).expect("chmod 0644");
        let err = launch_session(&mut client, base_launch(None, None))
            .expect_err("0644 manifest must fail closed");
        assert_policy_refusal(&err, ERR_POLICY_INTEGRITY_REFUSED);
        assert_eq!(provider_calls(&one), 0);
        fs::set_permissions(&manifest, fs::Permissions::from_mode(0o600)).expect("chmod 0600");

        let policy_dir = one.home.join(POLICY_GROWN_DIR_NAME).join(POLICY_DIR_NAME);
        fs::set_permissions(&policy_dir, fs::Permissions::from_mode(0o750)).expect("chmod 0750");
        let err = launch_session(&mut client, base_launch(None, None))
            .expect_err("0750 policy dir must fail closed");
        assert_policy_refusal(&err, ERR_POLICY_INTEGRITY_REFUSED);
        assert_eq!(provider_calls(&one), 0);
        fs::set_permissions(&policy_dir, fs::Permissions::from_mode(0o700)).expect("chmod 0700");

        fs::set_permissions(&exe, fs::Permissions::from_mode(0o720)).expect("chmod 0720");
        let err = launch_session(&mut client, base_launch(None, None))
            .expect_err("group-writable binary must fail closed");
        assert_policy_refusal(&err, ERR_POLICY_INTEGRITY_REFUSED);
        assert_eq!(provider_calls(&one), 0);
    }

    // #9603: 5. Timeout hang with a `setsid`-detached background sleeper holding stdout/stderr open.
    {
        let hang_script = "#!/bin/sh\nif command -v setsid >/dev/null 2>&1; then setsid sh -c 'sleep 30' </dev/null & else sh -c 'sleep 30' </dev/null & fi\nsleep 30\n";
        install_policy(&one.home, hang_script, true, Some(150));
        let started = Instant::now();
        let err = launch_session(&mut client, base_launch(None, None))
            .expect_err("hanging policy with detached sleeper must time out without hanging");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "timeout took too long: {:?}",
            started.elapsed()
        );
        assert_policy_refusal(&err, ERR_POLICY_TIMEOUT);
        assert_eq!(provider_calls(&one), 0);
    }

    // #9603: 6. >64 KiB stdout.
    {
        let flood_script =
            "#!/bin/sh\ndd if=/dev/zero bs=1024 count=70 2>/dev/null | tr '\\0' 'x'\n";
        install_policy(&one.home, flood_script, true, Some(2000));
        let err = launch_session(&mut client, base_launch(None, None))
            .expect_err(">64 KiB stdout must fail closed");
        assert_policy_refusal(&err, ERR_POLICY_OUTPUT_TOO_LARGE);
        assert_eq!(provider_calls(&one), 0);
    }

    // #9603: 7. Operator-pinned model override proposal.
    {
        let override_model = "#!/bin/sh\nprintf '{\"schema_version\":1,\"recommended_model\":\"claude-sonnet-5\"}\\n'\n";
        install_policy(&one.home, override_model, true, Some(2000));
        let err = launch_session(&mut client, base_launch(Some("claude-opus-5-5"), None))
            .expect_err("pinned model override must fail closed");
        assert_policy_refusal(&err, ERR_POLICY_PINNED_OVERRIDE_REFUSED);
        assert_eq!(provider_calls(&one), 0);
    }

    // #9603: 8. Operator-pinned effort override proposal.
    {
        let override_effort =
            "#!/bin/sh\nprintf '{\"schema_version\":1,\"recommended_effort\":\"low\"}\\n'\n";
        install_policy(&one.home, override_effort, true, Some(2000));
        let err = launch_session(
            &mut client,
            base_launch(Some("claude-sonnet-5"), Some("high")),
        )
        .expect_err("pinned effort override must fail closed");
        assert_policy_refusal(&err, ERR_POLICY_PINNED_OVERRIDE_REFUSED);
        assert_eq!(provider_calls(&one), 0);
    }

    // #9621: 8b. Non-zero policy exit and invalid JSON plan carry single-prefix refusal details.
    {
        let fail_script = "#!/bin/sh\necho 'boom' >&2\nexit 17\n";
        install_policy(&one.home, fail_script, true, Some(2000));
        let err = launch_session(&mut client, base_launch(None, None))
            .expect_err("non-zero policy exit must fail closed");
        assert_policy_refusal(&err, ERR_POLICY_EXECUTION_FAILED);
        assert_eq!(provider_calls(&one), 0);

        let bad_json_script = "#!/bin/sh\nprintf 'not-json\\n'\n";
        install_policy(&one.home, bad_json_script, true, Some(2000));
        let err = launch_session(&mut client, base_launch(None, None))
            .expect_err("invalid JSON policy plan must fail closed");
        assert_policy_refusal(&err, ERR_POLICY_PLAN_INVALID);
        assert_eq!(provider_calls(&one), 0);
    }

    // #9603: Confirm zero sessions were created across all fail-closed launches.
    let sessions: Vec<Session> = client.read("ListSessions", Value::Null);
    assert!(
        sessions.is_empty(),
        "fail-closed launches must leave zero sessions: {sessions:?}"
    );
    assert_eq!(provider_calls(&one), 0);

    // #9603: 9. `ContinueSession` also fails closed BEFORE provider spawn if policy is tampered mid-session.
    let (_manifest, exe) = install_policy(&one.home, ok_script, true, Some(2000));
    let sid = launch_session(&mut client, base_launch(Some("claude-sonnet-5"), None))
        .expect("healthy turn 1 launch");
    wait_for_status(&mut client, sid, SessionStatus::Completed);
    assert_eq!(provider_calls(&one), 1);

    fs::write(
        &exe,
        "#!/bin/sh\nprintf '{\"schema_version\":1,\"reason\":\"tampered-turn2\"}\\n'\n",
    )
    .expect("tamper before continue");
    let err = client
        .call(
            "ContinueSession",
            json!({
                "session_id": sid,
                "query": "Turn 2 must fail closed before spawn.",
            }),
        )
        .expect_err("tampered policy must block ContinueSession before spawn");
    assert_policy_refusal(&err, ERR_POLICY_INTEGRITY_REFUSED);
    assert_eq!(
        provider_calls(&one),
        1,
        "tampered ContinueSession must never spawn provider"
    );

    assert!(one.stop().success());
}
