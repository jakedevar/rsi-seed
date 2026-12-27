// #9635: Comprehensive S1 integration and unit tests for Seed agent token lifecycle,
// #9635: peer-bound R1/R2 authority, `SEED_VERBS` catalog = dispatch, and source invariants.

// #9639: Gate `support` and Linux-only imports so Darwin builds emit zero unused warnings.
#[cfg(target_os = "linux")]
mod support;

#[path = "../src/agent_controls.rs"]
mod agent_controls;

// #9649: Shared sibling-binary probe fixing Kaizen #9645 stale target-pool MCP binaries.
#[path = "support/sibling_bins.rs"]
mod sibling_bins;

use std::fs;
use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
use rsi_common::seed_verbs::{AGENT_VERB_NOT_IN_SEED, catalog_verbs};
use rsi_common::seed_verbs::{SEED_VERBS, mcp_tools};
use rsi_common::types::{SessionProvider, SessionStatus};
use rsid_providers::claude::LaunchConfig;
use rsid_providers::starting_session::build_starting_session;
use rsid_store::store::Store;
use syn::visit::Visit;
use uuid::Uuid;

#[cfg(target_os = "linux")]
use rsi_common::rpc::{
    DaemonCapabilities, INVALID_PARAMS, INVALID_REQUEST, RpcError, RpcRequest, RpcResponse,
};
#[cfg(target_os = "linux")]
use rsi_common::types::ConversationEvent;
#[cfg(target_os = "linux")]
use rsid_leaf::rpc_peer_scope::REASON_WORKER_SCOPE_DENIED;
#[cfg(target_os = "linux")]
use serde_json::{Value, json};
#[cfg(target_os = "linux")]
use support::{Client, Instance, disk_scratch};

#[cfg(target_os = "linux")]
const PRESERVED_KEY: &str = "startup_recovery_preserved_sessions";

// #9635: Stand-in Claude provider for S1 token lifecycle tests.
// #9635: Captures SEED_SESSION_TOKEN, SEED_MODEL_INVOCATION_ID, echoes token in assistant text
// #9635: (verifying redaction), supports HOLD and TRAP_INT_DELAY (proving pre-grace revocation).
#[cfg(target_os = "linux")]
const TOKEN_PROVIDER: &str = r#"#!/bin/sh
dir="$(dirname "$0")"
n=$(($(cat "$dir/calls" 2>/dev/null || echo 0) + 1))
echo "$n" > "$dir/calls"
printf '%s' "${SEED_SESSION_TOKEN:-}" > "$dir/token-$n.txt"
printf '%s' "${SEED_MODEL_INVOCATION_ID:-}" > "$dir/inv-$n.txt"
printf '%s' "${SEED_SESSION_ID:-}" > "$dir/sid-$n.txt"
native="seed-s1-native-$n"
prev=""
prompt=""
for arg in "$@"; do
  if [ "$prev" = "--resume" ]; then native="$arg"; fi
  case "$arg" in --resume=*) native="${arg#--resume=}";; esac
  prev="$arg"
  prompt="$arg"
done
case "$prompt" in *TRAP_INT_DELAY*)
  trap "printf '%s' sigint > \"$dir/sigint-seen-$n.txt\"; sleep 1.4; exit 0" INT;;
esac
printf '{"type":"system","subtype":"init","session_id":"%s","model":"fake-model","claude_code_version":"0.0.0-s1"}\n' "$native"
printf '{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"echo-token:%s"}]}}\n' "${SEED_SESSION_TOKEN:-}"
printf 'ready\n' > "$dir/ready-$n.txt"
case "$prompt" in *HOLD_TOKEN_TURN*)
  while [ ! -e "$dir/release-$n" ]; do sleep 0.05; done;;
esac
printf '{"type":"result","subtype":"success","is_error":false,"duration_ms":5,"num_turns":1,"total_cost_usd":0.001,"result":"done","session_id":"%s"}\n' "$native"
"#;

#[cfg(target_os = "linux")]
fn with_peer_cgroup(root: &Path, name: &str) -> (Instance, PathBuf) {
    let dir = root.join(name);
    fs::create_dir_all(&dir).expect("create instance dir");
    let view = dir.join("peer-cgroup");
    fs::write(&view, "0::/\n").expect("write initial unrestricted peer-cgroup");
    let instance = Instance::start(root, name);
    (instance, view)
}

#[cfg(target_os = "linux")]
fn set_peer_cgroup(view: &Path, cgroup: &str) {
    fs::write(view, cgroup).expect("update peer-cgroup");
}

#[cfg(target_os = "linux")]
fn refusal_code(err: &RpcError) -> Option<&str> {
    err.data
        .as_ref()
        .and_then(|d| d.get("code"))
        .and_then(Value::as_str)
}

#[cfg(target_os = "linux")]
fn wait_for<T>(label: &str, mut f: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(value) = f() {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {label}");
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[cfg(target_os = "linux")]
fn run_unfenced(instance: &Instance, view: &Path) {
    set_peer_cgroup(view, "0::/\n");
    let mut client = instance.client();
    client
        .call(
            "UpdateDaemonConfig",
            json!({ "field": "worker_fs_isolation", "value": "off" }),
        )
        .expect("worker_fs_isolation off");
}

#[cfg(target_os = "linux")]
fn launch_holding(instance: &Instance, view: &Path, query: &str) -> Uuid {
    set_peer_cgroup(view, "0::/\n");
    let mut client = instance.client();
    let result = client
        .call(
            "LaunchSession",
            json!({
                "query": query,
                "working_dir": instance.work,
                "provider": SessionProvider::Claude,
                "model": "fake-model",
                "tags": ["s1"],
            }),
        )
        .expect("LaunchSession");
    Uuid::parse_str(result["session_id"].as_str().expect("session_id")).expect("valid uuid")
}

#[cfg(target_os = "linux")]
fn wait_for_status(instance: &Instance, view: &Path, session_id: Uuid, want: SessionStatus) {
    wait_for(&format!("status {want:?}"), || {
        set_peer_cgroup(view, "0::/\n");
        let mut client = instance.client();
        let session: rsi_common::types::Session =
            client.read("GetSession", json!({ "session_id": session_id }));
        (session.status == want).then_some(())
    });
}

// #9635: Extract the exact `seed-worker-<invocation_id>-<nonce>.scope` unit logged when `seedd` minted the token.
#[cfg(target_os = "linux")]
fn minted_worker_unit_from_stderr(instance: &Instance, invocation_id: Uuid) -> String {
    let prefix = format!(
        "{}{invocation_id}-",
        rsi_common::identity::WORKER_UNIT_PREFIX
    );
    wait_for(&format!("minted worker_unit for {invocation_id}"), || {
        let stderr = instance.stderr();
        stderr.lines().find_map(|line| {
            let start = line.find(&prefix)?;
            let rest = &line[start..];
            let end = rest.find(".scope")? + ".scope".len();
            Some(rest[..end].to_string())
        })
    })
}

#[cfg(target_os = "linux")]
fn exchange_with_token(
    socket: &Path,
    method: &str,
    params: Value,
    token: Option<&str>,
) -> RpcResponse {
    let mut client = Client::keyless(socket);
    let mut req = RpcRequest::new(method, params);
    req.session_token = token.map(Into::into);
    client.exchange(&req)
}

// #9635: R1 test — tokenless Worker & Job peers (seed and old-harness) get ONLY GetHealthStatus
// #9635: (without startup_recovery_preserved_sessions) and GetDaemonCapabilities across every method.
#[cfg(target_os = "linux")]
#[test]
fn tokenless_worker_gets_two_reads() {
    use rsi_common::identity::old_harness as old;

    let tmp = disk_scratch();
    let (mut instance, view) = with_peer_cgroup(tmp.path(), "r1");
    let mut methods = instance
        .client()
        .read::<DaemonCapabilities>("GetDaemonCapabilities", Value::Null)
        .served_methods
        .expect("served_methods");
    for extra in [
        "AgentGetAuthorityCatalog",
        "AgentGetIssue",
        "AcquireAdmission",
        "ReleaseAdmission",
    ] {
        if !methods.iter().any(|m| m == extra) {
            methods.push(extra.to_string());
        }
    }

    instance
        .client()
        .call(
            "SetHarnessKey",
            json!({"route":"openrouter","key":"made-up-9680"}),
        )
        .unwrap();
    let path = instance.home.join("daemon.harness-keys");
    let before = fs::read(&path).unwrap();
    let job_uuid = Uuid::new_v4();
    let restricted_cgroups = [
        format!(
            "0::/{}/{}probe.scope\n",
            rsi_common::identity::SLICE_WORKERS,
            rsi_common::identity::WORKER_UNIT_PREFIX
        ),
        format!(
            "0::/{}/{}foreign.scope\n",
            old::SLICE_WORKERS,
            old::WORKER_UNIT_PREFIX
        ),
        format!(
            "0::/{}/{}{job_uuid}.service\n",
            rsi_common::identity::SLICE_BUILD,
            rsi_common::identity::JOB_UNIT_PREFIX
        ),
        format!(
            "0::/{}/{}{job_uuid}.service\n",
            old::SLICE_BUILD,
            old::JOB_UNIT_PREFIX
        ),
    ];

    for cgroup in &restricted_cgroups {
        set_peer_cgroup(&view, cgroup);
        for (method, params) in [
            (
                "SetHarnessKey",
                json!({"route":"openrouter","key":"not-allowed"}),
            ),
            ("ClearHarnessKey", json!({"route":"openrouter"})),
        ] {
            let err = exchange_with_token(&instance.socket, method, params, None)
                .error
                .unwrap();
            assert_eq!(refusal_code(&err), Some(REASON_WORKER_SCOPE_DENIED));
            assert!(fs::read(&path).unwrap() == before);
        }
        for method in &methods {
            let reply = exchange_with_token(&instance.socket, method, Value::Null, None);
            if matches!(method.as_str(), "GetHealthStatus" | "GetDaemonCapabilities") {
                assert!(
                    reply.error.is_none(),
                    "{cgroup:?} {method} failed: {:?}",
                    reply.error
                );
                if method == "GetHealthStatus" {
                    assert!(
                        reply.result.unwrap().get(PRESERVED_KEY).is_none(),
                        "tokenless worker must not see {PRESERVED_KEY}"
                    );
                }
            } else {
                assert!(
                    reply.error.is_some(),
                    "R1 violated: {cgroup:?} served tokenless {method}"
                );
            }
        }
    }

    // #9635: Operator from Unrestricted still receives `startup_recovery_preserved_sessions`.
    set_peer_cgroup(&view, "0::/\n");
    let op_health = instance
        .client()
        .call("GetHealthStatus", Value::Null)
        .expect("operator health");
    assert!(op_health[PRESERVED_KEY].is_array());
    assert!(instance.stop().success());
}

// #9635: R1 test — tokened calls from Unrestricted peer are refused (even with a real live token).
#[cfg(target_os = "linux")]
#[test]
fn tokened_unrestricted_refused() {
    let tmp = disk_scratch();
    let (mut instance, view) = with_peer_cgroup(tmp.path(), "unres");
    instance.install_provider(TOKEN_PROVIDER);
    run_unfenced(&instance, &view);

    let _sid = launch_holding(&instance, &view, "HOLD_TOKEN_TURN unrestricted check");
    wait_for("provider ready-1", || {
        instance.bin.join("ready-1.txt").is_file().then_some(())
    });
    let live_token = fs::read_to_string(instance.bin.join("token-1.txt")).expect("token-1");
    assert_eq!(live_token.len(), 64);

    set_peer_cgroup(&view, "0::/\n");
    for tok in ["not-issued", live_token.as_str()] {
        for method in [
            "AgentGetAuthorityCatalog",
            "GetHealthStatus",
            "GetDaemonCapabilities",
            "ListSessions",
            "GetSession",
        ] {
            let reply = exchange_with_token(&instance.socket, method, json!({}), Some(tok));
            let err = reply
                .error
                .unwrap_or_else(|| panic!("Unrestricted + token served {method}"));
            assert_eq!(err.code, INVALID_REQUEST, "{method}: {}", err.message);
            assert_eq!(
                refusal_code(&err),
                Some("tokened_unrestricted_refused"),
                "{method}: {}",
                err.message
            );
        }
    }

    // #9635: Presenting both operator_key and session_token fails with credential_conflict.
    let mut conflict = instance.operator_request("GetHealthStatus", Value::Null);
    conflict.session_token = Some(live_token.as_str().into());
    let conflict_err = instance
        .client()
        .exchange(&conflict)
        .error
        .expect("credential_conflict");
    assert_eq!(refusal_code(&conflict_err), Some("credential_conflict"));

    fs::write(instance.bin.join("release-1"), "go").expect("release-1");
    assert!(instance.stop().success());
}

// #9635: R1/check (a) test — session_token from PeerScope::Job is refused with session_token_from_job_scope.
#[cfg(target_os = "linux")]
#[test]
fn session_token_from_job_scope() {
    let tmp = disk_scratch();
    let (mut instance, view) = with_peer_cgroup(tmp.path(), "job");
    instance.install_provider(TOKEN_PROVIDER);
    run_unfenced(&instance, &view);

    let _sid = launch_holding(&instance, &view, "HOLD_TOKEN_TURN job scope check");
    wait_for("provider ready-1", || {
        instance.bin.join("ready-1.txt").is_file().then_some(())
    });
    let live_token = fs::read_to_string(instance.bin.join("token-1.txt")).expect("token-1");

    let job_cgroup = format!(
        "0::/{}/{}{}.service\n",
        rsi_common::identity::SLICE_BUILD,
        rsi_common::identity::JOB_UNIT_PREFIX,
        Uuid::new_v4()
    );
    set_peer_cgroup(&view, &job_cgroup);
    for tok in ["not-issued", live_token.as_str()] {
        for method in [
            "AgentGetAuthorityCatalog",
            "GetHealthStatus",
            "GetDaemonCapabilities",
            "ListSessions",
        ] {
            let reply = exchange_with_token(&instance.socket, method, json!({}), Some(tok));
            let err = reply
                .error
                .unwrap_or_else(|| panic!("Job + token served {method}"));
            assert_eq!(err.code, INVALID_REQUEST, "{method}: {}", err.message);
            assert_eq!(
                refusal_code(&err),
                Some("session_token_from_job_scope"),
                "{method}: {}",
                err.message
            );
        }
    }

    // #9635: Operator key from Job scope is also refused.
    let op_from_job = instance
        .client()
        .exchange(&instance.operator_request("GetHealthStatus", Value::Null))
        .error
        .expect("operator_key_from_agent_scope");
    assert_eq!(
        refusal_code(&op_from_job),
        Some("operator_key_from_agent_scope")
    );

    fs::write(instance.bin.join("release-1"), "go").expect("release-1");
    assert!(instance.stop().success());
}

// #9635: End-to-end checks (a)-(c), T-only dispatch, redaction, turn-settle revocation,
// #9635: cross-worker unit isolation, and ContinueSession replacement token.
#[cfg(target_os = "linux")]
#[test]
fn token_checks_abc_dispatch_redaction_and_continue_replacement() {
    use rsi_common::identity::old_harness as old;

    let tmp = disk_scratch();
    let (mut instance, view) = with_peer_cgroup(tmp.path(), "abc");
    instance.install_provider(TOKEN_PROVIDER);
    run_unfenced(&instance, &view);

    let sid1 = launch_holding(&instance, &view, "HOLD_TOKEN_TURN session one");
    wait_for("ready-1", || {
        instance.bin.join("ready-1.txt").is_file().then_some(())
    });
    let tok1 = fs::read_to_string(instance.bin.join("token-1.txt")).expect("token-1");
    let inv1: Uuid = fs::read_to_string(instance.bin.join("inv-1.txt"))
        .expect("inv-1")
        .trim()
        .parse()
        .expect("inv1 uuid");
    let unit1 = minted_worker_unit_from_stderr(&instance, inv1);
    let cgroup1 = format!(
        "0::/user.slice/user-1000.slice/user@1000.service/{}/{}/{}\n",
        rsi_common::identity::SLICE_PARENT,
        rsi_common::identity::SLICE_WORKERS,
        unit1
    );
    wait_for_status(&instance, &view, sid1, SessionStatus::Running);

    // #9635: Check (a) wrong worker scope unit -> session_token_scope_mismatch.
    let wrong_units = [
        format!(
            "0::/{}/{}{inv1}-{}.scope\n",
            rsi_common::identity::SLICE_WORKERS,
            rsi_common::identity::WORKER_UNIT_PREFIX,
            Uuid::nil()
        ),
        format!(
            "0::/{}/not-a-worker.scope\n",
            rsi_common::identity::SLICE_WORKERS
        ),
        format!(
            "0::/{}/{}foreign.scope\n",
            old::SLICE_WORKERS,
            old::WORKER_UNIT_PREFIX
        ),
    ];
    for wrong in &wrong_units {
        set_peer_cgroup(&view, wrong);
        let reply = exchange_with_token(
            &instance.socket,
            "AgentGetAuthorityCatalog",
            json!({}),
            Some(&tok1),
        );
        let err = reply.error.expect("wrong scope must be refused");
        assert_eq!(err.code, INVALID_REQUEST, "{wrong}: {}", err.message);
        assert_eq!(
            refusal_code(&err),
            Some("session_token_scope_mismatch"),
            "{wrong}: {}",
            err.message
        );
    }

    // #9635: Check (b) unknown / malformed tokens from exact unit -> agent_verb_unknown_session_token.
    set_peer_cgroup(&view, &cgroup1);
    let unknown_hex = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    for bad_tok in ["short", unknown_hex] {
        let reply = exchange_with_token(
            &instance.socket,
            "AgentGetAuthorityCatalog",
            json!({}),
            Some(bad_tok),
        );
        let err = reply.error.expect("unknown token must be refused");
        assert_eq!(err.code, INVALID_REQUEST);
        assert_eq!(
            refusal_code(&err),
            Some("agent_verb_unknown_session_token"),
            "{bad_tok}: {}",
            err.message
        );
    }

    // #9635: Valid live token from exact unit -> SEED_VERBS succeed.
    let catalog = exchange_with_token(
        &instance.socket,
        "AgentGetAuthorityCatalog",
        json!({}),
        Some(&tok1),
    )
    .result
    .expect("AgentGetAuthorityCatalog summary");
    assert_eq!(catalog["schema_version"], 1);
    assert_eq!(catalog["session_id"], sid1.to_string());
    assert_eq!(catalog["roles"], json!(["worker"]));
    assert_eq!(catalog["pending"], false);
    assert_eq!(catalog["view"], "summary");
    let listed_methods: Vec<&str> = catalog["controls"]
        .as_array()
        .expect("controls array")
        .iter()
        .map(|c| c["method"].as_str().expect("method"))
        .collect();
    // #9655: Hook-only verbs (`ClaimBoundaryMail`, `ConfirmBoundaryMail`) stay excluded from catalog responses.
    let expected_methods: Vec<&str> = catalog_verbs().map(|v| v.method).collect();
    assert_eq!(listed_methods, expected_methods);
    assert!(!listed_methods.contains(&"ClaimBoundaryMail"));
    assert!(!listed_methods.contains(&"ConfirmBoundaryMail"));

    let full = exchange_with_token(
        &instance.socket,
        "AgentGetAuthorityCatalog",
        json!({"fields": "full"}),
        Some(&tok1),
    )
    .result
    .expect("AgentGetAuthorityCatalog full");
    assert_eq!(full["view"], "full");

    for spelling in [
        "AgentGetAuthorityCatalog",
        "rsi_control_authority_catalog",
        "mcp__seed-agent__rsi_control_authority_catalog",
        "mcp__rsi-agent__rsi_control_authority_catalog",
    ] {
        let detail = exchange_with_token(
            &instance.socket,
            "AgentGetAuthorityCatalog",
            json!({"verb": spelling}),
            Some(&tok1),
        )
        .result
        .unwrap_or_else(|| panic!("verb lookup failed for {spelling}"));
        assert_eq!(detail["control"]["method"], "AgentGetAuthorityCatalog");
        assert_eq!(detail["control"]["permitted"], true);
    }

    // #9635: `playbook` rejected; excluded `Agent*`/`rsi_control_*` -> `agent_verb_not_in_seed`; unknown -> `authority_catalog_unknown_verb`.
    let pb_err = exchange_with_token(
        &instance.socket,
        "AgentGetAuthorityCatalog",
        json!({"playbook": "index"}),
        Some(&tok1),
    )
    .error
    .expect("playbook rejected");
    assert_eq!(
        refusal_code(&pb_err),
        Some("authority_catalog_invalid_request")
    );

    let excl_err = exchange_with_token(
        &instance.socket,
        "AgentGetAuthorityCatalog",
        json!({"verb": "AgentPublishSource"}),
        Some(&tok1),
    )
    .error
    .expect("AgentPublishSource excluded");
    assert_eq!(excl_err.code, INVALID_REQUEST);
    assert_eq!(refusal_code(&excl_err), Some(AGENT_VERB_NOT_IN_SEED));

    for hidden in ["GetSession", "ClaimBoundaryMail", "ConfirmBoundaryMail"] {
        let unk_err = exchange_with_token(
            &instance.socket,
            "AgentGetAuthorityCatalog",
            json!({"verb": hidden}),
            Some(&tok1),
        )
        .error
        .unwrap_or_else(|| panic!("{hidden} must be hidden from catalog"));
        assert_eq!(
            refusal_code(&unk_err),
            Some("authority_catalog_unknown_verb"),
            "{hidden}"
        );
    }

    // #9635: GetHealthStatus (without preserved sessions) and GetDaemonCapabilities succeed with token.
    let health = exchange_with_token(
        &instance.socket,
        "GetHealthStatus",
        Value::Null,
        Some(&tok1),
    )
    .result
    .expect("tokened GetHealthStatus");
    assert!(
        health.get(PRESERVED_KEY).is_none(),
        "tokened GetHealthStatus must omit {PRESERVED_KEY}"
    );
    let _caps = exchange_with_token(
        &instance.socket,
        "GetDaemonCapabilities",
        Value::Null,
        Some(&tok1),
    )
    .result
    .expect("tokened GetDaemonCapabilities");

    // The catalog above proves this worker token was admitted in its exact unit.
    // Use well-formed operator parameters so invalid input cannot mask a route.
    for (method, params) in [
        (
            "SetHarnessKey",
            json!({"route":"openrouter","key":"not-allowed"}),
        ),
        ("ClearHarnessKey", json!({"route":"openrouter"})),
        ("GetHarnessKeys", json!({})),
        ("GetModelControlStatus", json!({"recent_limit":12})),
        (
            "UpdateModelControlPolicy",
            json!({"mode":"normal","interrupt_active":false,
            "replace_policies":true,"policies":[{"scope_kind":"global","max_calls":1}]}),
        ),
    ] {
        assert!(!listed_methods.contains(&method));
        assert!(!SEED_VERBS.iter().any(|verb| verb.method == method));
        assert!(!mcp_tools().any(|verb| verb.method == method));
        for token in [None, Some(tok1.as_str())] {
            let error = exchange_with_token(&instance.socket, method, params.clone(), token)
                .error
                .expect("operator method must be refused");
            assert_eq!(
                refusal_code(&error),
                Some(REASON_WORKER_SCOPE_DENIED),
                "{method}: {error:?}"
            );
        }
        let alias = format!("Agent{method}");
        let error = exchange_with_token(&instance.socket, &alias, params, Some(&tok1))
            .error
            .unwrap();
        assert_eq!(refusal_code(&error), Some(AGENT_VERB_NOT_IN_SEED));
    }

    assert!(!instance.home.join("daemon.harness-keys").exists());
    // #9635: T-only dispatch: operator methods (including F3 reads and Launch/Interrupt) -> worker_scope_operator_rpc_denied.
    for op_method in [
        "GetSession",
        "ListSessions",
        "GetConversation",
        "GetConversationsSince",
        "GetDaemonInfo",
        "LaunchSession",
        "ContinueSession",
        "AnswerQuestion",
        "InterruptSession",
        "InterruptSessionNow",
        "UpdateDaemonConfig",
        "SeedMemoryNote",
        "CreateIssue",
    ] {
        let err = exchange_with_token(&instance.socket, op_method, json!({}), Some(&tok1))
            .error
            .unwrap_or_else(|| panic!("tokened call served operator method {op_method}"));
        assert_eq!(err.code, INVALID_PARAMS, "{op_method}: {}", err.message);
        assert_eq!(
            refusal_code(&err),
            Some(REASON_WORKER_SCOPE_DENIED),
            "{op_method}: {}",
            err.message
        );
    }

    // #9635: Unimplemented Agent* verbs -> INVALID_REQUEST + agent_verb_not_in_seed.
    // #9664: S4a shipped `AgentSubmitJob`, `AgentGetJob`, `AgentListJobs`, and `AgentCancelJob`;
    // #9664: manager/landing/source-publish verbs remain outside `SEED_VERBS`.
    for agent_method in [
        "AgentPublishSource",
        "AgentEnqueueLandingSource",
        "AgentEnqueueLanding",
        "AgentListDeployments",
    ] {
        let err = exchange_with_token(&instance.socket, agent_method, json!({}), Some(&tok1))
            .error
            .unwrap_or_else(|| panic!("tokened call served unimplemented {agent_method}"));
        assert_eq!(err.code, INVALID_REQUEST, "{agent_method}: {}", err.message);
        assert_eq!(
            refusal_code(&err),
            Some(AGENT_VERB_NOT_IN_SEED),
            "{agent_method}: {}",
            err.message
        );
    }

    // #9635: Cross-worker unit isolation: a second live session's unit cannot use token 1.
    let sid2 = launch_holding(&instance, &view, "HOLD_TOKEN_TURN session two");
    wait_for("ready-2", || {
        instance.bin.join("ready-2.txt").is_file().then_some(())
    });
    let tok2 = fs::read_to_string(instance.bin.join("token-2.txt")).expect("token-2");
    let inv2: Uuid = fs::read_to_string(instance.bin.join("inv-2.txt"))
        .expect("inv-2")
        .trim()
        .parse()
        .expect("inv2 uuid");
    let unit2 = minted_worker_unit_from_stderr(&instance, inv2);
    let cgroup2 = format!("0::/{}/{}\n", rsi_common::identity::SLICE_WORKERS, unit2);
    assert_ne!(tok1, tok2);
    assert_ne!(unit1, unit2);

    set_peer_cgroup(&view, &cgroup2);
    let cross_err = exchange_with_token(
        &instance.socket,
        "AgentGetAuthorityCatalog",
        json!({}),
        Some(&tok1),
    )
    .error
    .expect("tok1 from unit2 must fail");
    assert_eq!(
        refusal_code(&cross_err),
        Some("session_token_scope_mismatch")
    );
    let cat2 = exchange_with_token(
        &instance.socket,
        "AgentGetAuthorityCatalog",
        json!({}),
        Some(&tok2),
    )
    .result
    .expect("tok2 from unit2 succeeds");
    assert_eq!(cat2["session_id"], sid2.to_string());

    // #9635: Release session 2; tok2 dies on settle while tok1 stays live.
    fs::write(instance.bin.join("release-2"), "go").expect("release-2");
    wait_for_status(&instance, &view, sid2, SessionStatus::Completed);
    set_peer_cgroup(&view, &cgroup2);
    let dead2 = exchange_with_token(
        &instance.socket,
        "AgentGetAuthorityCatalog",
        json!({}),
        Some(&tok2),
    )
    .error
    .expect("settled tok2 must be revoked");
    assert_eq!(
        refusal_code(&dead2),
        Some("agent_verb_unknown_session_token")
    );

    // #9635: Check (c) while tok1 is STILL live in TokenRegistry: mismatched invocation_id or terminal status -> agent_session_not_live.
    let db_path = instance.home.join(rsi_common::identity::DB_FILENAME);
    let conn = rusqlite::Connection::open(&db_path).expect("open seed.db");
    set_peer_cgroup(&view, &cgroup1);

    let bogus_inv = Uuid::new_v4().to_string();
    conn.execute(
        "UPDATE sessions SET model_invocation_id = ?1 WHERE id = ?2",
        rusqlite::params![&bogus_inv, sid1.to_string()],
    )
    .expect("mutate invocation_id");
    let mismatch_err = exchange_with_token(
        &instance.socket,
        "AgentGetAuthorityCatalog",
        json!({}),
        Some(&tok1),
    )
    .error
    .expect("mismatched invocation_id must be refused");
    assert_eq!(mismatch_err.code, INVALID_REQUEST);
    assert_eq!(refusal_code(&mismatch_err), Some("agent_session_not_live"));

    conn.execute(
        "UPDATE sessions SET model_invocation_id = ?1 WHERE id = ?2",
        rusqlite::params![inv1.to_string(), sid1.to_string()],
    )
    .expect("restore invocation_id");

    for terminal in ["Completed", "Failed", "Interrupted"] {
        conn.execute(
            "UPDATE sessions SET status = ?1 WHERE id = ?2",
            rusqlite::params![terminal, sid1.to_string()],
        )
        .expect("mutate terminal status");
        let term_err = exchange_with_token(
            &instance.socket,
            "AgentGetAuthorityCatalog",
            json!({}),
            Some(&tok1),
        )
        .error
        .unwrap_or_else(|| panic!("status {terminal} must be refused"));
        assert_eq!(term_err.code, INVALID_REQUEST);
        assert_eq!(
            refusal_code(&term_err),
            Some("agent_session_not_live"),
            "{terminal}: {}",
            term_err.message
        );
    }

    conn.execute(
        "UPDATE sessions SET status = 'Running' WHERE id = ?1",
        rusqlite::params![sid1.to_string()],
    )
    .expect("restore Running");
    drop(conn);

    assert!(
        exchange_with_token(
            &instance.socket,
            "AgentGetAuthorityCatalog",
            json!({}),
            Some(&tok1),
        )
        .result
        .is_some(),
        "restored Running session admits live tok1 again"
    );

    // #9635: Release turn 1 -> settles -> tok1 revoked AND echoed token was redacted in stored events.
    fs::write(instance.bin.join("release-1"), "go").expect("release-1");
    wait_for_status(&instance, &view, sid1, SessionStatus::Completed);
    set_peer_cgroup(&view, &cgroup1);
    let settled_err = exchange_with_token(
        &instance.socket,
        "AgentGetAuthorityCatalog",
        json!({}),
        Some(&tok1),
    )
    .error
    .expect("settled tok1 must be revoked");
    assert_eq!(
        refusal_code(&settled_err),
        Some("agent_verb_unknown_session_token")
    );

    set_peer_cgroup(&view, "0::/\n");
    let events: Vec<ConversationEvent> = instance
        .client()
        .read("GetConversation", json!({ "session_id": sid1 }));
    let joined: String = events.iter().map(|e| e.content.as_str()).collect();
    assert!(
        joined.contains("echo-token:[REDACTED]"),
        "expected redacted echoed token in conversation: {joined}"
    );
    assert!(
        !joined.contains(&tok1),
        "plaintext session token leaked into persisted conversation"
    );

    // #9635: ContinueSession mints a fresh replacement token (call 3) bound to a new unit.
    instance
        .client()
        .call(
            "ContinueSession",
            json!({
                "session_id": sid1,
                "query": "HOLD_TOKEN_TURN continued turn",
                "idempotency_key": "s1-continue-1",
            }),
        )
        .expect("ContinueSession");
    wait_for("ready-3", || {
        instance.bin.join("ready-3.txt").is_file().then_some(())
    });
    let tok3 = fs::read_to_string(instance.bin.join("token-3.txt")).expect("token-3");
    let inv3: Uuid = fs::read_to_string(instance.bin.join("inv-3.txt"))
        .expect("inv-3")
        .trim()
        .parse()
        .expect("inv3 uuid");
    let unit3 = minted_worker_unit_from_stderr(&instance, inv3);
    let cgroup3 = format!("0::/{}/{}\n", rsi_common::identity::SLICE_WORKERS, unit3);
    assert_ne!(tok3, tok1);
    assert_ne!(inv3, inv1);
    assert_ne!(unit3, unit1);

    // #9635: Old tok1 stays dead under both units; new tok3 fails under old unit1 and succeeds under unit3.
    set_peer_cgroup(&view, &cgroup3);
    let old_err = exchange_with_token(
        &instance.socket,
        "AgentGetAuthorityCatalog",
        json!({}),
        Some(&tok1),
    )
    .error
    .expect("old tok1 must stay revoked after continue");
    assert_eq!(
        refusal_code(&old_err),
        Some("agent_verb_unknown_session_token")
    );

    set_peer_cgroup(&view, &cgroup1);
    let stale_unit_err = exchange_with_token(
        &instance.socket,
        "AgentGetAuthorityCatalog",
        json!({}),
        Some(&tok3),
    )
    .error
    .expect("tok3 under stale unit1 must fail");
    assert_eq!(
        refusal_code(&stale_unit_err),
        Some("session_token_scope_mismatch")
    );

    set_peer_cgroup(&view, &cgroup3);
    let cat3 = exchange_with_token(
        &instance.socket,
        "AgentGetAuthorityCatalog",
        json!({}),
        Some(&tok3),
    )
    .result
    .expect("continued turn tok3 works from unit3");
    assert_eq!(cat3["session_id"], sid1.to_string());

    fs::write(instance.bin.join("release-3"), "go").expect("release-3");
    wait_for_status(&instance, &view, sid1, SessionStatus::Completed);
    set_peer_cgroup(&view, &cgroup3);
    let dead3 = exchange_with_token(
        &instance.socket,
        "AgentGetAuthorityCatalog",
        json!({}),
        Some(&tok3),
    )
    .error
    .expect("continued tok3 dies on settle");
    assert_eq!(
        refusal_code(&dead3),
        Some("agent_verb_unknown_session_token")
    );

    assert!(instance.stop().success());
}

// #9635: Lifecycle revocation on InterruptSession (BEFORE grace finishes), InterruptSessionNow, and daemon restart.
#[cfg(target_os = "linux")]
#[test]
fn token_revoked_before_interrupt_grace_on_interrupt_now_and_on_restart() {
    let tmp = disk_scratch();
    let (mut instance, view) = with_peer_cgroup(tmp.path(), "life");
    instance.install_provider(TOKEN_PROVIDER);
    run_unfenced(&instance, &view);

    // #9635: 1. InterruptSession revokes the token BEFORE SIGINT grace finishes.
    let sid1 = launch_holding(
        &instance,
        &view,
        "HOLD_TOKEN_TURN TRAP_INT_DELAY graceful interrupt test",
    );
    wait_for("ready-1", || {
        instance.bin.join("ready-1.txt").is_file().then_some(())
    });
    let tok1 = fs::read_to_string(instance.bin.join("token-1.txt")).expect("token-1");
    let inv1: Uuid = fs::read_to_string(instance.bin.join("inv-1.txt"))
        .expect("inv-1")
        .trim()
        .parse()
        .expect("inv1 uuid");
    let unit1 = minted_worker_unit_from_stderr(&instance, inv1);
    let cgroup1 = format!("0::/{}/{}\n", rsi_common::identity::SLICE_WORKERS, unit1);
    wait_for_status(&instance, &view, sid1, SessionStatus::Running);

    set_peer_cgroup(&view, &cgroup1);
    assert!(
        exchange_with_token(
            &instance.socket,
            "AgentGetAuthorityCatalog",
            json!({}),
            Some(&tok1),
        )
        .result
        .is_some()
    );

    // #9635: Connect operator client while peer-cgroup is Unrestricted, then flip to worker cgroup
    // #9635: once InterruptSession starts (peer identity is fixed at accept).
    set_peer_cgroup(&view, "0::/\n");
    let mut op_interrupt = instance.client();
    let interrupt_handle = std::thread::spawn(move || {
        op_interrupt
            .call(
                "InterruptSession",
                json!({ "session_id": sid1, "pause_level": "hard" }),
            )
            .expect("InterruptSession succeeds");
    });

    // #9635: Wait until provider traps SIGINT (still sleeping 1.4s inside grace!).
    wait_for("sigint-seen-1", || {
        instance
            .bin
            .join("sigint-seen-1.txt")
            .is_file()
            .then_some(())
    });
    assert!(
        !interrupt_handle.is_finished(),
        "provider must still be inside InterruptSession grace window"
    );
    set_peer_cgroup(&view, &cgroup1);
    let pre_grace_err = exchange_with_token(
        &instance.socket,
        "AgentGetAuthorityCatalog",
        json!({}),
        Some(&tok1),
    )
    .error
    .expect("token must already be revoked before InterruptSession grace ends");
    assert_eq!(
        refusal_code(&pre_grace_err),
        Some("agent_verb_unknown_session_token")
    );
    interrupt_handle.join().expect("interrupt thread");
    wait_for_status(&instance, &view, sid1, SessionStatus::Interrupted);

    // #9635: 2. InterruptSessionNow revokes the token immediately.
    let sid2 = launch_holding(&instance, &view, "HOLD_TOKEN_TURN interrupt now test");
    wait_for("ready-2", || {
        instance.bin.join("ready-2.txt").is_file().then_some(())
    });
    let tok2 = fs::read_to_string(instance.bin.join("token-2.txt")).expect("token-2");
    let inv2: Uuid = fs::read_to_string(instance.bin.join("inv-2.txt"))
        .expect("inv-2")
        .trim()
        .parse()
        .expect("inv2 uuid");
    let unit2 = minted_worker_unit_from_stderr(&instance, inv2);
    let cgroup2 = format!("0::/{}/{}\n", rsi_common::identity::SLICE_WORKERS, unit2);
    wait_for_status(&instance, &view, sid2, SessionStatus::Running);
    set_peer_cgroup(&view, &cgroup2);
    assert!(
        exchange_with_token(
            &instance.socket,
            "AgentGetAuthorityCatalog",
            json!({}),
            Some(&tok2),
        )
        .result
        .is_some()
    );

    set_peer_cgroup(&view, "0::/\n");
    instance
        .client()
        .call(
            "InterruptSessionNow",
            json!({ "session_id": sid2, "confirmation": "INTERRUPT NOW" }),
        )
        .expect("InterruptSessionNow");
    set_peer_cgroup(&view, &cgroup2);
    let now_err = exchange_with_token(
        &instance.socket,
        "AgentGetAuthorityCatalog",
        json!({}),
        Some(&tok2),
    )
    .error
    .expect("tok2 must be revoked after InterruptSessionNow");
    assert_eq!(
        refusal_code(&now_err),
        Some("agent_verb_unknown_session_token")
    );

    // #9635: 3. Daemon restart starts with an empty TokenRegistry (recovery mints nothing).
    let sid3 = launch_holding(&instance, &view, "HOLD_TOKEN_TURN restart test");
    wait_for("ready-3", || {
        instance.bin.join("ready-3.txt").is_file().then_some(())
    });
    let tok3 = fs::read_to_string(instance.bin.join("token-3.txt")).expect("token-3");
    let inv3: Uuid = fs::read_to_string(instance.bin.join("inv-3.txt"))
        .expect("inv-3")
        .trim()
        .parse()
        .expect("inv3 uuid");
    let unit3 = minted_worker_unit_from_stderr(&instance, inv3);
    let cgroup3 = format!("0::/{}/{}\n", rsi_common::identity::SLICE_WORKERS, unit3);
    wait_for_status(&instance, &view, sid3, SessionStatus::Running);
    set_peer_cgroup(&view, &cgroup3);
    assert!(
        exchange_with_token(
            &instance.socket,
            "AgentGetAuthorityCatalog",
            json!({}),
            Some(&tok3),
        )
        .result
        .is_some()
    );

    assert!(instance.stop().success());
    set_peer_cgroup(&view, "0::/\n");
    instance.spawn();
    set_peer_cgroup(&view, &cgroup3);
    let restart_err = exchange_with_token(
        &instance.socket,
        "AgentGetAuthorityCatalog",
        json!({}),
        Some(&tok3),
    )
    .error
    .expect("old token must stay dead after daemon restart");
    assert_eq!(
        refusal_code(&restart_err),
        Some("agent_verb_unknown_session_token")
    );
    assert!(instance.stop().success());
}

fn insert_seed_session(store: &Store, id: Uuid, parent_id: Option<Uuid>, dir: &Path) {
    let mut cfg = LaunchConfig::for_query("r2 test");
    cfg.parent_id = parent_id;
    let mut session = build_starting_session(
        &cfg,
        id,
        SessionProvider::Claude,
        dir,
        None,
        Default::default(),
        None,
        0,
        None,
        None,
        None,
    );
    session.status = SessionStatus::Running;
    store.insert_session(&session).expect("insert session");
}

// #9635: R2 test — child cannot control parent, sibling, uncle, depth>8, cycles, or missing rows.
#[test]
fn child_cannot_touch_parent_or_sibling() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("seed.db");
    let store = Store::open_seed(&db).expect("open_seed");

    let root = Uuid::new_v4();
    let child_a = Uuid::new_v4();
    let child_b = Uuid::new_v4();
    let grandchild_a = Uuid::new_v4();
    insert_seed_session(&store, root, None, dir.path());
    insert_seed_session(&store, child_a, Some(root), dir.path());
    insert_seed_session(&store, child_b, Some(root), dir.path());
    insert_seed_session(&store, grandchild_a, Some(child_a), dir.path());

    assert!(!agent_controls::seed_controls(&store, child_a, root).unwrap());
    assert!(!agent_controls::seed_controls(&store, child_a, child_b).unwrap());
    assert!(!agent_controls::seed_controls(&store, child_b, child_a).unwrap());
    assert!(!agent_controls::seed_controls(&store, grandchild_a, root).unwrap());
    assert!(!agent_controls::seed_controls(&store, grandchild_a, child_a).unwrap());
    assert!(!agent_controls::seed_controls(&store, grandchild_a, child_b).unwrap());
    assert!(!agent_controls::seed_controls(&store, root, Uuid::new_v4()).unwrap());

    // #9635: Depth 9 exceeds MAX_CONTROL_DEPTH (8) and fails closed.
    let mut chain = vec![Uuid::new_v4()];
    insert_seed_session(&store, chain[0], None, dir.path());
    for i in 1..=9 {
        let id = Uuid::new_v4();
        insert_seed_session(&store, id, Some(chain[i - 1]), dir.path());
        chain.push(id);
    }
    assert!(!agent_controls::seed_controls(&store, chain[0], chain[9]).unwrap());

    // #9635: Cycles in sessions.parent_id fail closed without infinite looping.
    let cyc_a = Uuid::new_v4();
    let cyc_b = Uuid::new_v4();
    let outsider = Uuid::new_v4();
    insert_seed_session(&store, cyc_a, None, dir.path());
    insert_seed_session(&store, cyc_b, Some(cyc_a), dir.path());
    store
        .conn
        .execute(
            "UPDATE sessions SET parent_id = ?1 WHERE id = ?2",
            rusqlite::params![cyc_b.to_string(), cyc_a.to_string()],
        )
        .expect("create 2-node cycle");
    assert!(!agent_controls::seed_controls(&store, outsider, cyc_a).unwrap());

    let self_cyc = Uuid::new_v4();
    insert_seed_session(&store, self_cyc, None, dir.path());
    store
        .conn
        .execute(
            "UPDATE sessions SET parent_id = ?1 WHERE id = ?1",
            rusqlite::params![self_cyc.to_string()],
        )
        .expect("create self-cycle");
    assert!(!agent_controls::seed_controls(&store, outsider, self_cyc).unwrap());
    // #9635: Advisory 2 — missing controller, self-cycle, and cycle above controller all fail closed.
    let missing_controller = Uuid::new_v4();
    assert!(
        !agent_controls::seed_controls(&store, missing_controller, missing_controller).unwrap()
    );
    assert!(!agent_controls::seed_controls(&store, missing_controller, root).unwrap());
    assert!(!agent_controls::seed_controls(&store, self_cyc, self_cyc).unwrap());

    let below_cycle = Uuid::new_v4();
    let mid_controller = Uuid::new_v4();
    insert_seed_session(&store, mid_controller, Some(cyc_a), dir.path());
    insert_seed_session(&store, below_cycle, Some(mid_controller), dir.path());
    assert!(
        !agent_controls::seed_controls(&store, mid_controller, below_cycle).unwrap(),
        "cycle above controller in target ancestor chain must fail closed"
    );
}

// #9635: R2 test — self, direct child, grandchild, and depth-8 descendant are controlled.
#[test]
fn parent_reaches_child_objects() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("seed.db");
    let store = Store::open_seed(&db).expect("open_seed");

    let mut chain = vec![Uuid::new_v4()];
    insert_seed_session(&store, chain[0], None, dir.path());
    for i in 1..=agent_controls::MAX_CONTROL_DEPTH {
        let id = Uuid::new_v4();
        insert_seed_session(&store, id, Some(chain[i - 1]), dir.path());
        chain.push(id);
    }

    for &node in &chain {
        assert!(agent_controls::seed_controls(&store, node, node).unwrap());
        assert!(agent_controls::seed_controls(&store, chain[0], node).unwrap());
    }
    assert!(agent_controls::seed_controls(&store, chain[1], chain[2]).unwrap());
}

// #9635: R2 test — parent_id ancestry survives SQLite close and reopen.
#[test]
fn controls_survives_reopen() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("seed.db");
    let parent = Uuid::new_v4();
    let child = Uuid::new_v4();
    {
        let store = Store::open_seed(&db).expect("open_seed");
        insert_seed_session(&store, parent, None, dir.path());
        insert_seed_session(&store, child, Some(parent), dir.path());
        assert!(agent_controls::seed_controls(&store, parent, child).unwrap());
    }
    let reopened = Store::open_seed(&db).expect("reopen seed.db");
    assert!(agent_controls::seed_controls(&reopened, parent, child).unwrap());
    assert!(!agent_controls::seed_controls(&reopened, child, parent).unwrap());
}

struct IdentChecker<'a> {
    needle: &'a str,
    found: Vec<String>,
}

impl<'ast> Visit<'ast> for IdentChecker<'_> {
    fn visit_ident(&mut self, ident: &'ast syn::Ident) {
        if ident == self.needle {
            self.found.push(ident.to_string());
        }
    }
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).expect("read_dir") {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

// #9635: Verify catalog = dispatch invariant (`seed-agent-mcp --seed` tools/list == SEED_VERBS MCP tools)
// #9646: and static source guards (`seedd/src/` never calls `update_session_parent`,
// #9646: `agent.rs` routes child lifecycle exclusively via `agent_lifecycle` rather than operator `launch::`).
#[test]
fn catalog_equals_dispatch_and_seedd_source_invariants() {
    // #9664: SEED_VERBS table invariant, expanded to 28 entries (24 MCP + 2 RpcRead + 2 Hook) in S4a.
    let methods: Vec<&str> = SEED_VERBS.iter().map(|v| v.method).collect();
    assert_eq!(
        methods,
        vec![
            "AgentGetAuthorityCatalog",
            "AgentGetIssue",
            "AgentListIssues",
            "AgentCreateIssue",
            "AgentUpdateIssue",
            "AgentUpdateIssueStatus",
            "AgentGetStatus",
            "AgentReadSessionEvents",
            "AgentSpawnChild",
            "AgentContinueChild",
            "AgentHalt",
            "AgentSetIssueDependency",
            "AgentListIssueEvents",
            "AgentArchiveIssue",
            "AgentRestoreIssue",
            "AgentSendMessage",
            "AgentArchiveChild",
            "AgentScheduleWake",
            "AgentListWakes",
            "AgentCancelWake",
            "AgentSubmitJob",
            "AgentGetJob",
            "AgentListJobs",
            "AgentCancelJob",
            "GetHealthStatus",
            "GetDaemonCapabilities",
            "ClaimBoundaryMail",
            "ConfirmBoundaryMail",
        ]
    );
    let expected_mcp: Vec<&str> = mcp_tools().filter_map(|v| v.tool_name).collect();
    assert_eq!(
        expected_mcp,
        vec![
            "rsi_control_authority_catalog",
            "rsi_control_get_issue",
            "rsi_control_list_issues",
            "rsi_control_create_issue",
            "rsi_control_update_issue",
            "rsi_control_update_issue_status",
            "rsi_control_get_status",
            "rsi_control_read_session_events",
            "rsi_control_spawn_child",
            "rsi_control_continue_child",
            "rsi_control_halt",
            "rsi_control_set_issue_dependency",
            "rsi_control_list_issue_events",
            "rsi_control_archive_issue",
            "rsi_control_restore_issue",
            "rsi_control_send_message",
            "rsi_control_archive_child",
            "rsi_control_schedule_wake",
            "rsi_control_list_wakes",
            "rsi_control_cancel_wake",
            "rsi_control_submit_job",
            "rsi_control_get_job",
            "rsi_control_list_jobs",
            "rsi_control_cancel_job",
        ]
    );

    // #9649: Probe sibling `seed-agent-mcp --seed` first (Kaizen #9645); skip missing/stale
    // #9649: target-pool copies cleanly unless `SEED_REQUIRE_SIBLING_BINS=1`.
    if let Some(mcp_bin) = sibling_bins::resolve_sibling_mcp_for_test(
        Path::new(env!("CARGO_BIN_EXE_seedd")),
        &expected_mcp,
    ) {
        use std::io::{BufRead, BufReader, Write};
        use std::process::{Command, Stdio};

        let mut child = Command::new(&mcp_bin)
            .arg("--seed")
            .env(rsi_common::identity::ENV_TEST_SEAM_BINARY, "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn seed-agent-mcp --seed");
        let mut stdin = child.stdin.take().expect("stdin");
        let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));
        writeln!(
            stdin,
            "{}",
            serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})
        )
        .expect("write tools/list");
        stdin.flush().expect("flush");
        let mut line = String::new();
        stdout.read_line(&mut line).expect("read tools/list reply");
        let reply: serde_json::Value = serde_json::from_str(line.trim()).expect("parse reply");
        let listed: Vec<&str> = reply["result"]["tools"]
            .as_array()
            .expect("tools array")
            .iter()
            .map(|t| t["name"].as_str().expect("tool name"))
            .collect();
        assert_eq!(listed, expected_mcp);
        drop(stdin);
        assert!(child.wait().expect("wait").success());
    }

    // #9635: Static AST guard 1 — `crates/seedd/src/**` NEVER calls `update_session_parent`.
    let seedd_src = Path::new(rsi_common::manifest_dir!()).join("src");
    let mut files = Vec::new();
    collect_rs_files(&seedd_src, &mut files);
    assert!(!files.is_empty());
    for file in &files {
        let text = fs::read_to_string(file).expect("read seedd source");
        let parsed = syn::parse_file(&text).unwrap_or_else(|e| panic!("{}: {e}", file.display()));
        let mut checker = IdentChecker {
            needle: "update_session_parent",
            found: Vec::new(),
        };
        checker.visit_file(&parsed);
        assert!(
            checker.found.is_empty(),
            "{} must never call update_session_parent",
            file.display()
        );
    }

    // #9646: Static AST guard 2 — `crates/seedd/src/agent.rs` routes child lifecycle through
    // #9646: `crate::agent_lifecycle::` and never calls operator `crate::launch::` handlers directly.
    let agent_rs = seedd_src.join("agent.rs");
    let agent_text = fs::read_to_string(&agent_rs).expect("read agent.rs");
    let parsed_agent = syn::parse_file(&agent_text).expect("parse agent.rs");
    let mut launch_checker = IdentChecker {
        needle: "launch",
        found: Vec::new(),
    };
    launch_checker.visit_file(&parsed_agent);
    assert!(
        launch_checker.found.is_empty(),
        "crates/seedd/src/agent.rs must route through agent_lifecycle rather than calling crate::launch:: directly"
    );
}

// #9635: Round-2 Blocker 1 regression — live session bearers echoed on provider stderr,
// #9635: unparseable stdout, or AskUserQuestion payloads are redacted to `[REDACTED]` in
// #9635: daemon stderr logs, `sessions.pending_question_json`, `pending_question_publications`,
// #9635: `GetSession`, and `conversation_events`.
#[cfg(target_os = "linux")]
const REDACTION_PROVIDER: &str = r#"#!/bin/sh
dir="$(dirname "$0")"
printf '%s' "${SEED_SESSION_TOKEN:-}" > "$dir/token-1.txt"
printf 'stderr-leak:%s\n' "${SEED_SESSION_TOKEN:-}" >&2
printf 'parse-leak:%s\n' "${SEED_SESSION_TOKEN:-}"
printf '{"type":"system","subtype":"init","session_id":"seed-s1-redact-1","model":"fake-model","claude_code_version":"0.0.0-s1"}\n'
printf '{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_s1_redact_1","name":"AskUserQuestion","input":{"questions":[{"question":"Secret %s?","header":"Hdr %s","options":[{"label":"Lbl %s","description":"Desc %s"}],"multiSelect":false}]}}]}}\n' "${SEED_SESSION_TOKEN:-}" "${SEED_SESSION_TOKEN:-}" "${SEED_SESSION_TOKEN:-}" "${SEED_SESSION_TOKEN:-}"
printf '{"type":"result","subtype":"success","is_error":false,"duration_ms":5,"num_turns":1,"total_cost_usd":0.001,"result":"waiting","session_id":"seed-s1-redact-1"}\n'
"#;

#[cfg(target_os = "linux")]
#[test]
fn live_bearer_is_redacted_from_provider_stderr_parse_logs_and_pending_questions() {
    let root = disk_scratch();
    let (mut instance, view) = with_peer_cgroup(root.path(), "daemon");
    instance.install_provider(REDACTION_PROVIDER);
    run_unfenced(&instance, &view);

    let session_id = launch_holding(&instance, &view, "redaction test");
    wait_for_status(&instance, &view, session_id, SessionStatus::WaitingApproval);

    let token = fs::read_to_string(instance.bin.join("token-1.txt")).expect("read minted token");
    assert_eq!(token.len(), 64, "minted token must be 64 lowercase hex");

    // #9635: Verify GetSession and GetConversation return redacted pending_question and events.
    set_peer_cgroup(&view, "0::/\n");
    let session_val = instance
        .client()
        .call("GetSession", json!({ "session_id": session_id }))
        .expect("GetSession");
    let pq_wire = serde_json::to_string(&session_val["pending_question"]).expect("pq json");
    assert!(
        pq_wire.contains("[REDACTED]"),
        "pending_question must contain [REDACTED]: {pq_wire}"
    );
    assert!(
        !pq_wire.contains(&token),
        "pending_question must never leak live bearer: {pq_wire}"
    );
    let events: Vec<ConversationEvent> = instance
        .client()
        .read("GetConversation", json!({ "session_id": session_id }));
    let events_json = serde_json::to_string(&events).expect("serialize events");
    assert!(events_json.contains("[REDACTED]"), "{events_json}");
    assert!(!events_json.contains(&token), "{events_json}");

    assert!(instance.stop().success());

    // #9635: Verify daemon stderr redacted both stderr and unparseable stdout diagnostics.
    let daemon_stderr = instance.stderr();
    assert!(
        daemon_stderr.contains("stderr-leak:[REDACTED]"),
        "expected redacted provider stderr in daemon logs:\n{daemon_stderr}"
    );
    assert!(
        daemon_stderr.contains("parse-leak:[REDACTED]"),
        "expected redacted parse warning in daemon logs:\n{daemon_stderr}"
    );
    assert!(
        !daemon_stderr.contains(&token),
        "daemon stderr must never contain live session bearer:\n{daemon_stderr}"
    );

    // #9635: Verify persisted SQLite columns contain [REDACTED] and zero occurrences of live bearer.
    let db_path = instance.home.join(rsi_common::identity::DB_FILENAME);
    let store = Store::open_seed(&db_path).expect("open_seed");
    let session_pq: Option<String> = store
        .conn
        .query_row(
            "SELECT pending_question_json FROM sessions WHERE id = ?1",
            rusqlite::params![session_id.to_string()],
            |row| row.get(0),
        )
        .expect("query sessions.pending_question_json");
    let session_pq = session_pq.expect("pending_question_json persisted");
    assert!(session_pq.contains("[REDACTED]"), "{session_pq}");
    assert!(!session_pq.contains(&token), "{session_pq}");

    let pub_pq: Option<String> = store
        .conn
        .query_row(
            "SELECT question_json FROM pending_question_publications WHERE session_id = ?1",
            rusqlite::params![session_id.to_string()],
            |row| row.get(0),
        )
        .expect("query pending_question_publications.question_json");
    let pub_pq = pub_pq.expect("publication question_json persisted");
    assert!(pub_pq.contains("[REDACTED]"), "{pub_pq}");
    assert!(!pub_pq.contains(&token), "{pub_pq}");
}
