//! Operator Budget writes through the isolated production socket.
mod support;

use std::fs;
use std::time::{Duration, Instant};

use rsi_common::model_control::{
    ModelBudgetPolicy, ModelControlMode, ModelControlPolicyUpdateReport, ModelControlStatusReport,
};
use rsi_common::rpc::INVALID_PARAMS;
use rsi_common::types::{Session, SessionStatus};
use serde_json::{Value, json};
use support::{Client, Instance, scratch};

const UPDATE: &str = "UpdateModelControlPolicy";
const STATUS: &str = "GetModelControlStatus";

fn status(client: &mut Client) -> ModelControlStatusReport {
    client.read(STATUS, json!({"recent_limit":12}))
}

fn replace(policies: Value) -> Value {
    json!({"mode":"normal","interrupt_active":false,"replace_policies":true,"policies":policies})
}

#[test]
fn form_save_survives_restart_and_blocks_before_provider() {
    let tmp = scratch();
    let mut one = Instance::start(tmp.path(), "budget");
    let mut client = one.client();
    // Let the scratch stand-in record every invocation beside its executable.
    client
        .call(
            "UpdateDaemonConfig",
            json!({"field":"worker_fs_isolation","value":"off"}),
        )
        .unwrap();
    // Same fully serialized policy and envelope as the form's Enter test.
    let policy: ModelBudgetPolicy = serde_json::from_value(json!({
        "scope_kind":"global","scope_id":"global","max_concurrency":0
    }))
    .unwrap();
    let report: ModelControlPolicyUpdateReport = client.read(UPDATE, replace(json!([policy])));
    assert_eq!(report.previous_mode, ModelControlMode::Normal);
    assert_eq!(report.current_mode, ModelControlMode::Normal);
    assert!(report.live_applied && report.restart_required_fields.is_empty());
    assert!(report.interrupted_sessions.is_empty() && report.requested_invocations.is_empty());
    assert!(report.cancelled_invocations.is_empty() && report.skipped_invocations.is_empty());
    assert!(report.skipped_details.is_empty());
    let saved = status(&mut client);
    assert_eq!(saved.mode_updated_at.as_ref(), Some(&report.updated_at));
    assert_eq!(saved.policies.len(), 1);
    assert_eq!(saved.policies[0].max_concurrency, Some(0));
    assert!(one.stop().success());
    one.spawn();
    let mut client = one.client();
    assert_eq!(status(&mut client), saved);

    let params = json!({"query":"budget check","working_dir":one.work,"provider":"Claude",
                        "model":"fake-model","tags":["seed-test"]});
    let calls = one.bin.join("calls");
    let err = client.call("LaunchSession", params.clone()).unwrap_err();
    assert!(
        err.message
            .contains("model budget exceeded: scope global/global active count 1 > 0"),
        "{err:?}"
    );
    assert!(!calls.exists());
    assert!(
        client
            .read::<Vec<Session>>("ListSessions", Value::Null)
            .is_empty()
    );

    // Remove just the limit, then the identical launch must reach the fake exactly once.
    client.read::<ModelControlPolicyUpdateReport>(UPDATE, replace(json!([])));
    assert!(status(&mut client).policies.is_empty());
    let launch = client.call("LaunchSession", params).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let row: Session = client.read("GetSession", json!({"session_id":launch["session_id"]}));
        if row.status.is_terminal() {
            assert_eq!(row.status, SessionStatus::Completed, "{row:?}");
            break;
        }
        assert!(Instant::now() < deadline, "{row:?}");
        std::thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(fs::read_to_string(calls).unwrap().trim(), "1");
    assert!(one.stop().success());
}

#[test]
fn mode_and_policy_upsert_preserve_unrelated_rows_and_replace_clears() {
    let tmp = scratch();
    let mut one = Instance::start(tmp.path(), "modes");
    let mut client = one.client();
    let original = json!({"scope_kind":"provider","scope_id":"claude","max_calls":3});
    client.read::<ModelControlPolicyUpdateReport>(UPDATE, replace(json!([original])));
    let report: ModelControlPolicyUpdateReport = client.read(
        UPDATE,
        json!({
            "mode":"pause_background","interrupt_active":false
        }),
    );
    assert_eq!(report.previous_mode, ModelControlMode::Normal);
    assert_eq!(report.current_mode, ModelControlMode::PauseBackground);
    let held = status(&mut client);
    assert_eq!(held.mode, report.current_mode);
    assert_eq!(
        held.policies,
        [serde_json::from_value::<ModelBudgetPolicy>(original).unwrap()]
    );
    let add = json!({"mode":"pause_background","interrupt_active":false,"replace_policies":false,
        "policies":[{"scope_kind":"global","max_total_tokens":i64::MAX,
            "max_calls_per_window":10,"rate_window_seconds":60,"alert_threshold_ratio":1.0}]});
    client.read::<ModelControlPolicyUpdateReport>(UPDATE, add);
    let update = json!({"mode":"pause_background","interrupt_active":false,
        "policies":[{"scope_kind":"provider","scope_id":"claude","max_calls":5}]});
    let report: ModelControlPolicyUpdateReport = client.read(UPDATE, update);
    assert_eq!(report.current_mode, held.mode);
    let report: ModelControlPolicyUpdateReport =
        client.read(UPDATE, json!({"mode":"normal","interrupt_active":false}));
    assert_eq!(report.previous_mode, held.mode);
    assert_eq!(report.current_mode, ModelControlMode::Normal);
    let saved = status(&mut client);
    assert_eq!(saved.policies.len(), 2);
    assert_eq!(saved.policies[0].max_total_tokens, Some(i64::MAX as u64));
    assert_eq!(saved.policies[0].max_calls_per_window, Some(10));
    assert_eq!(saved.policies[0].rate_window_seconds, Some(60));
    assert_eq!(saved.policies[1].max_calls, Some(5));
    // A form edit sends the entire list returned by status, including the global row.
    client.read::<ModelControlPolicyUpdateReport>(UPDATE, replace(json!(saved.policies)));
    assert_eq!(status(&mut client).policies, saved.policies);
    client.read::<ModelControlPolicyUpdateReport>(UPDATE, replace(json!([])));
    assert!(status(&mut client).policies.is_empty());
    assert!(one.stop().success());
}

fn rejected(client: &mut Client, params: Value) {
    let before = status(client);
    let error = client.call(UPDATE, params.clone()).unwrap_err();
    assert_eq!(error.code, INVALID_PARAMS, "{params}: {error:?}");
    assert_eq!(
        error.data.as_ref().unwrap()["code"],
        "invalid_model_control_policy",
        "{params}: {error:?}"
    );
    assert_eq!(status(client), before, "changed state on {params}");
}

#[test]
fn invalid_operations_and_mixed_batches_are_atomic() {
    let tmp = scratch();
    let mut one = Instance::start(tmp.path(), "invalid");
    let mut client = one.client();
    rejected(
        &mut client,
        json!({"mode":"stop_all","interrupt_active":true}),
    );
    client.read::<ModelControlPolicyUpdateReport>(
        UPDATE,
        replace(json!([
            {"scope_kind":"provider","scope_id":"claude","max_calls":9}
        ])),
    );
    let good = json!({"scope_kind":"global","max_calls":4});
    for bad in [
        json!({}),
        json!({"mode":"stop_all"}),
        json!({"mode":"unknown","interrupt_active":false}),
        json!({"mode":"normal","interrupt_active":false,"replace_policies":true}),
        json!({"mode":"stop_all","interrupt_active":false,"polices":[good]}),
        json!({"mode":"stop_all","interrupt_active":true,"policies":[good]}),
        json!({"mode":"normal","interrupt_active":false,"policies":[good],
            "circuit_updates":[{"scope_kind":"global","state":"open","reason":"operator"}]}),
        replace(json!([good, good])),
        replace(json!([good,{"scope_kind":"global","max_calls":7}])),
        replace(json!([good,{"scope_kind":"global","scope_id":"global","max_calls":8}])),
    ] {
        rejected(&mut client, bad);
    }
    for bad in [
        json!({"scope_kind":"provider","scope_id":"codex"}),
        json!({"scope_kind":"global","scope_id":"other","max_calls":1}),
        json!({"scope_kind":"provider","max_calls":1}),
        json!({"scope_kind":"provider","scope_id":"  ","max_calls":1}),
        json!({"scope_kind":"provider","scope_id":"__all__","max_calls":1}),
        json!({"scope_kind":"provider","scope_id":"unknown","max_calls":1}),
        json!({"scope_kind":"project","scope_id":"not-a-uuid","max_calls":1}),
        json!({"scope_kind":"subsystem","scope_id":"other","max_calls":1}),
        json!({"scope_kind":"bogus","max_calls":1}),
        json!({"max_calls":-1}),
        json!({"max_calls":1.5}),
        json!({"max_concurrency":u64::MAX}),
        json!({"max_total_tokens":u64::MAX}),
        json!({"max_cache_read_tokens":u64::MAX}),
        json!({"max_wall_time_ms":u64::MAX}),
        json!({"alert_threshold_ratio":0}),
        json!({"alert_threshold_ratio":1.01}),
        json!({"effort":"__all__"}),
        json!({"ceiling_effort":"unknown"}),
        json!({"max_calls_per_window":1}),
        json!({"rate_window_seconds":60}),
        json!({"max_calls_per_window":1,"rate_window_seconds":0}),
        json!({"max_calls_per_window":1,"rate_window_seconds":i64::MAX}),
        json!({"scope_kind":"project","scope_id":uuid::Uuid::new_v4(),"max_calls":1,
            "max_calls_per_window":1,"rate_window_seconds":60}),
        json!({"max_callz":7}),
    ] {
        let mut row = json!({"scope_kind":"provider","scope_id":"codex","max_concurrency":1});
        if bad.get("scope_kind").is_some() {
            row = bad;
        } else {
            row.as_object_mut()
                .unwrap()
                .extend(bad.as_object().unwrap().clone());
        }
        let params = replace(json!([good, row]));
        rejected(&mut client, params);
    }
    assert!(one.stop().success());
}

#[test]
fn keyless_policy_calls_require_operator_authority() {
    let tmp = scratch();
    let mut one = Instance::start(tmp.path(), "keyless");
    let mut client = Client::keyless(&one.socket);
    for (method, params) in [
        (STATUS, json!({})),
        (
            UPDATE,
            replace(json!([{"scope_kind":"global","max_calls":1}])),
        ),
    ] {
        let error = client.call(method, params).unwrap_err();
        assert_eq!(error.data.unwrap()["code"], "operator_key_required");
    }
    assert!(status(&mut one.client()).policies.is_empty());
    assert!(one.stop().success());
}

#[test]
fn stale_budget_form_cannot_reset_newer_stop_mode() {
    let tmp = scratch();
    let mut one = Instance::start(tmp.path(), "stale");
    let mut form = one.client();
    assert_eq!(status(&mut form).mode, ModelControlMode::Normal);
    let edit = replace(json!([{"scope_kind":"global","max_total_tokens":12}]));
    let mut other = one.client();
    other.read::<ModelControlPolicyUpdateReport>(
        UPDATE,
        json!({"mode":"stop_all","interrupt_active":false}),
    );
    let stopped = status(&mut other);
    assert_eq!(stopped.mode, ModelControlMode::StopAll);
    for stale in [edit.clone(), replace(json!([]))] {
        let error = form.call(UPDATE, stale).unwrap_err();
        assert_eq!(error.data.unwrap()["code"], "model_control_mode_changed");
        assert_eq!(status(&mut other), stopped);
    }
    let mut fresh = edit;
    fresh["mode"] = json!("stop_all");
    form.read::<ModelControlPolicyUpdateReport>(UPDATE, fresh);
    let updated = status(&mut other);
    assert_eq!(updated.mode, stopped.mode);
    assert_eq!(updated.policies[0].max_total_tokens, Some(12));
    assert!(one.stop().success());
}

#[test]
fn repeated_wire_fields_cannot_silently_override_limits_or_mode() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;
    let tmp = scratch();
    let mut one = Instance::start(tmp.path(), "duplicate");
    let mut client = one.client();
    let before = status(&mut client);
    let request = one.operator_request(
        UPDATE,
        replace(json!([{"scope_kind":"global","max_calls":1}])),
    );
    let line = serde_json::to_string(&request).unwrap();
    let mut socket = UnixStream::connect(&one.socket).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut reader = BufReader::new(socket.try_clone().unwrap());
    for (field, duplicate) in [
        (r#""max_calls":1"#, r#""max_calls":9,"max_calls":1"#),
        (r#""mode":"normal""#, r#""mode":"stop_all","mode":"normal""#),
    ] {
        let malformed = line.replace(field, duplicate);
        assert!(malformed != line);
        writeln!(socket, "{malformed}").unwrap();
        let mut response = String::new();
        reader.read_line(&mut response).unwrap();
        let reply: rsi_common::rpc::RpcResponse = serde_json::from_str(&response).unwrap();
        let error = reply.error.expect("duplicate field refused");
        assert_eq!(error.code, INVALID_PARAMS);
        assert_eq!(error.data.unwrap()["code"], "invalid_model_control_policy");
        assert_eq!(status(&mut client), before);
    }
    assert!(one.stop().success());
}
