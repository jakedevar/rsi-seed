//! Abridged definitions of the two heaviest control tools (#7518).
//!
//! `rsi_control_submit_job` and `schedule_wake` carry the catalog's full
//! reference in their description and schema, about 30 KB between them, so
//! #7523 kept them behind search. A Harness session advertises the abridged
//! definitions below instead and keeps both in the worker hot set.
//!
//! Only what the provider sees shrinks. The tool's own `parameters_json` stays
//! the catalog's full schema, so argument coercion, the catalog diagnostic
//! (`schema_error`) and every daemon-side check run exactly as before; the full
//! reference stays one call away in `rsi_control_authority_catalog
//! {"verb":"SubmitJob"}` / `{"verb":"ScheduleWake"}`.

use crate::types::HarnessToolSpec;
use crate::types::ToolResult;
use rsi_common::agent_control_schema::{AgentControlVerbV1, agent_control_catalog_v1};
use rsi_common::agent_jobs::JOB_RECIPE_MAX_FILTERS;
use rsi_common::rolling_queue::ROLLING_QUEUE_MAX_FILTER_BYTES;
use std::sync::LazyLock;

const SUBMIT_JOB: &str = "rsi_control_submit_job";
const SCHEDULE_WAKE: &str = "schedule_wake";

const SUBMIT_JOB_DESCRIPTION_TEXT: &str = "Run a test or build job now as a daemon-owned background process in your sandbox; it survives your turn and a daemon restart. It never schedules a wake: submit with wake \"none\", arm one schedule_wake {\"mode\":\"when\",\"when\":{\"jobs_terminal\":[\"<job id>\"]}}, then end your turn. Worker acceptance: {\"kind\":\"test\",\"wake\":\"none\",\"params\":{\"scoped_test\":{\"base\":\"origin/rolling\"}}}. Exact tests: params {\"package\",\"filters\":[\"full::test::path\"],\"exact\":true} plus lib_only, test_target or bin. Compile check: {\"kind\":\"build\",\"params\":{\"command\":\"check\",\"package\":\"<crate>\"}}. Read the result with rsi_control_get_job (fields \"summary\" or \"compact\"). Abridged: the daemon validates the full schema and a refusal names the field; the full reference is rsi_control_authority_catalog {\"verb\":\"SubmitJob\"}.";

// #8758: workers send recipe filters here, so the format and bounds are in the text.
static SUBMIT_JOB_DESCRIPTION: LazyLock<String> = LazyLock::new(|| {
    format!(
        "{SUBMIT_JOB_DESCRIPTION_TEXT} Recipe run params.filters are PACKAGE=FILTER (package name, '=', one filter), at most {} entries of at most {} UTF-8 bytes each.",
        JOB_RECIPE_MAX_FILTERS, ROLLING_QUEUE_MAX_FILTER_BYTES
    )
});

const SUBMIT_JOB_SCHEMA: &str = r#"{"type":"object","additionalProperties":false,"required":["kind","params"],"properties":{
"kind":{"type":"string","enum":["test","build","landing","cloud_gate","cloud_sweep","bench"]},
"params":{"type":"object","description":"test: {scoped_test:{base,head?,resume_from?}} | {package,filters[],exact?,lib_only?|test_target?|bin?,features?,repeat?,test_threads?,at_commit?} | {recipe} | {shard,filterset?}. build: {command:check|build|test_no_run,package|workspace:true,all_targets?,features?,shards?}. landing, cloud_gate: {accepted}. cloud_sweep: {sha,lane?}. bench: {config,budget_usd}. test and build also take cpu_quota_percent?; test takes timeout_minutes? (workers omit it)."},
"wake":{"type":["string","null"],"enum":["owner","none",null],"description":"owner (default): one wake when this job settles. none: no per-job wake; batch jobs, then arm one when-wake"},
"name":{"type":"string","minLength":1,"maxLength":80},
"idempotency_key":{"type":"string","minLength":1,"maxLength":128},
"source_session_id":{"type":["string","null"],"format":"uuid","description":"landing and cloud_gate only"},
"worktree":{"type":"string","description":"Appointed manager only"},
"project_id":{"type":["string","null"],"format":"uuid","description":"Global manager only"}}}"#;

const SCHEDULE_WAKE_DESCRIPTION: &str = "Wake me later: re-invoke this session on a timer or an event; it runs no build or test (use rsi_control_submit_job). mode is required. resume: this session with its context (a self-wake is always resume). when: one resume once the daemon-evaluated predicate holds, is unsatisfiable or passes timeout_seconds, e.g. {\"mode\":\"when\",\"message\":\"scoped_test finished: read the receipt\",\"when\":{\"jobs_terminal\":[\"<job id>\"]}}. on_terminal: a watched child session finishes. program_guard: the program sentinel. fresh: a best-effort root launch after this session ends (no authority; never for your own work). Timers fire within about 60 seconds. Abridged: the full reference is rsi_control_authority_catalog {\"verb\":\"ScheduleWake\"}.";

const SCHEDULE_WAKE_SCHEMA: &str = r#"{"type":"object","additionalProperties":false,"required":["message","mode"],"properties":{
"message":{"type":"string","description":"Prompt to run when the wake fires"},
"mode":{"type":"string","enum":["fresh","resume","on_terminal","program_guard","when"]},
"in_seconds":{"type":["integer","null"],"minimum":1},
"at":{"type":["string","null"],"format":"date-time"},
"every_seconds":{"type":["integer","null"],"minimum":1},
"name":{"type":["string","null"]},
"watch_session_id":{"type":["string","null"],"format":"uuid","description":"mode on_terminal only"},
"timeout_seconds":{"type":["integer","null"],"minimum":1,"maximum":604800,"description":"mode when only"},
"when":{"type":["object","null"],"additionalProperties":false,"description":"mode when only: exactly one predicate (fire goes with shas_on_rolling)","properties":{
"jobs_terminal":{"type":"array","items":{"type":"string","format":"uuid"},"minItems":1,"maxItems":32},
"sha_on_rolling":{"type":"string","pattern":"^[0-9a-f]{40}$"},
"shas_on_rolling":{"type":"array","items":{"type":"string","pattern":"^[0-9a-f]{40}$"},"minItems":1,"maxItems":32,"uniqueItems":true},
"fire":{"type":"string","enum":["all","each"]},
"issue_closed":{"type":"integer","minimum":1},
"project_id":{"type":["string","null"],"format":"uuid"},
"todo_closed":{"type":"string","format":"uuid"},
"topology_execution_settled":{"type":"string","format":"uuid"},
"settlement_run_settled":{"type":"string","format":"uuid"},
"sha_deployed":{"type":"object","additionalProperties":false,"required":["sha","host"],"properties":{"sha":{"type":"string","pattern":"^[0-9a-f]{40}$"},"host":{"type":"string"}}},
"qa_green":{"type":"object","additionalProperties":false,"required":["sha"],"properties":{"sha":{"type":"string","pattern":"^[0-9a-f]{40}$"}}},
"health_anomaly":{"type":"object","additionalProperties":false,"properties":{"ignore":{"type":"array","items":{"type":"string"},"maxItems":256}}}}}}}"#;

/// The abridged `(description, schema)` a tool advertises instead of its own,
/// or `None` to advertise its own. Only a tool that carries the catalog's full
/// schema for submit_job or schedule_wake is abridged, so the argument-free
/// `schedule_wake` of a session without watch rights keeps its own definition.
#[must_use]
pub fn abridged(name: &str, parameters_json: &str) -> Option<(&'static str, &'static str)> {
    let (verb, abridged) = match name {
        SUBMIT_JOB => (
            AgentControlVerbV1::SubmitJob,
            (SUBMIT_JOB_DESCRIPTION.as_str(), SUBMIT_JOB_SCHEMA),
        ),
        SCHEDULE_WAKE => (
            AgentControlVerbV1::ScheduleWake,
            (SCHEDULE_WAKE_DESCRIPTION, SCHEDULE_WAKE_SCHEMA),
        ),
        _ => return None,
    };
    (verb.descriptor().parameters_json() == parameters_json).then_some(abridged)
}

/// Whether `name` is one of the catalog's native control tools.
fn is_catalogued(name: &str) -> bool {
    agent_control_catalog_v1().iter().any(|descriptor| {
        descriptor
            .native_tool
            .is_some_and(|tool| tool.name() == name)
    })
}

/// Attach `definition` (the advertised definition of a hidden control tool)
/// to a refusal of its arguments (#7518), so the model retries with the schema
/// in hand instead of guessing; a successful result is left alone.
pub fn attach_definition(result: &mut ToolResult, definition: Option<HarnessToolSpec>) {
    let Some(spec) = definition.filter(|spec| !result.success && is_catalogued(&spec.name)) else {
        return;
    };
    let original = result.error_msg.as_deref().unwrap_or("");
    let mut envelope = serde_json::from_str::<serde_json::Value>(original)
        .ok()
        .filter(serde_json::Value::is_object)
        .unwrap_or_else(|| serde_json::json!({"message": original}));
    envelope["definition"] = serde_json::json!({
        "name": spec.name,
        "description": spec.description,
        "parameters": serde_json::from_str::<serde_json::Value>(&spec.parameters_json)
            .unwrap_or(serde_json::Value::Null),
    });
    result.error_msg = Some(envelope.to_string());
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn full(verb: AgentControlVerbV1) -> (&'static str, Value) {
        let descriptor = verb.descriptor();
        (descriptor.description, descriptor.parameters())
    }

    fn compact(name: &str, verb: AgentControlVerbV1) -> (&'static str, Value) {
        let (description, schema) =
            abridged(name, verb.descriptor().parameters_json()).expect("abridged");
        (
            description,
            serde_json::from_str(schema).expect("valid JSON"),
        )
    }

    /// Every property the abridged schema names exists in the full schema at
    /// the same place, with the same enum where it has one.
    fn assert_subset(compact: &Value, full: &Value, path: &str) {
        let Some(properties) = compact["properties"].as_object() else {
            return;
        };
        for (key, property) in properties {
            let at = format!("{path}.{key}");
            let full_property = &full["properties"][key];
            assert!(full_property.is_object(), "{at} is not in the full schema");
            if let Some(values) = property.get("enum") {
                assert_eq!(Some(values), full_property.get("enum"), "{at}");
            }
            if property["properties"].is_object() && full_property["properties"].is_object() {
                assert_subset(property, full_property, &at);
            }
        }
    }

    #[test]
    fn the_abridged_definitions_mirror_the_full_schemas_and_point_at_them_7518() {
        for (name, verb, method) in [
            (SUBMIT_JOB, AgentControlVerbV1::SubmitJob, "SubmitJob"),
            (
                SCHEDULE_WAKE,
                AgentControlVerbV1::ScheduleWake,
                "ScheduleWake",
            ),
        ] {
            let (full_description, full_schema) = full(verb);
            let (description, schema) = compact(name, verb);
            assert_eq!(schema["required"], full_schema["required"], "{name}");
            assert_eq!(schema["additionalProperties"], json!(false), "{name}");
            assert_subset(&schema, &full_schema, name);
            assert!(
                description.contains(&format!(
                    "rsi_control_authority_catalog {{\"verb\":\"{method}\"}}"
                )),
                "{description}"
            );
            let full_bytes = full_description.len() + verb.descriptor().parameters_json().len();
            let compact_bytes = description.len() + schema.to_string().len();
            assert!(
                compact_bytes * 4 < full_bytes,
                "{name}: {full_bytes} -> {compact_bytes}"
            );
        }
        // when.* names every predicate the full schema accepts.
        let (_, full_wake) = full(AgentControlVerbV1::ScheduleWake);
        let (_, wake) = compact(SCHEDULE_WAKE, AgentControlVerbV1::ScheduleWake);
        let keys = |schema: &Value| -> Vec<String> {
            let mut keys: Vec<String> = schema["properties"]["when"]["properties"]
                .as_object()
                .expect("when")
                .keys()
                .cloned()
                .collect();
            keys.sort();
            keys
        };
        assert_eq!(keys(&wake), keys(&full_wake));
        assert_eq!(
            wake["properties"]["when"]["properties"]["health_anomaly"]["properties"]["ignore"]["maxItems"],
            full_wake["properties"]["when"]["properties"]["health_anomaly"]["properties"]["ignore"]
                ["maxItems"]
        );
    }

    /// The worker contract's calls fit the abridged schema and the full one.
    #[test]
    fn the_worker_contract_calls_fit_both_schemas_7518() {
        for (name, verb, args) in [
            (
                SUBMIT_JOB,
                AgentControlVerbV1::SubmitJob,
                json!({"kind":"test","wake":"none","params":{"scoped_test":{"base":"origin/rolling"}}}),
            ),
            (
                SUBMIT_JOB,
                AgentControlVerbV1::SubmitJob,
                json!({"kind":"test","params":{"package":"rsid","filters":["a::b"],"exact":true,"lib_only":true}}),
            ),
            (
                SCHEDULE_WAKE,
                AgentControlVerbV1::ScheduleWake,
                json!({"mode":"when","message":"read the receipt","when":{"jobs_terminal":["0bfc8a25-276a-58cd-a974-b83e87b9a1f2"]}}),
            ),
        ] {
            let (_, schema) = compact(name, verb);
            assert!(
                crate::arguments::validate_with_schema(&args, &schema).is_empty(),
                "{args}"
            );
            assert!(verb.schema_error(&args).is_none(), "{args}");
        }
    }

    #[test]
    fn the_abridged_submit_job_text_states_the_recipe_filter_bounds_8758() {
        let (description, _) = compact(SUBMIT_JOB, AgentControlVerbV1::SubmitJob);
        assert!(description.contains("PACKAGE=FILTER"), "{description}");
        assert!(
            description.contains(&JOB_RECIPE_MAX_FILTERS.to_string()),
            "{description}"
        );
        assert!(
            description.contains(&ROLLING_QUEUE_MAX_FILTER_BYTES.to_string()),
            "{description}"
        );
    }

    #[test]
    fn only_the_catalogs_full_definition_is_abridged_7518() {
        let wake = AgentControlVerbV1::ScheduleWake
            .descriptor()
            .parameters_json();
        assert!(abridged(SCHEDULE_WAKE, wake).is_some());
        // The argument-free schedule_wake of a session without watch rights.
        assert!(abridged(SCHEDULE_WAKE, r#"{"type":"object"}"#).is_none());
        let get_job = AgentControlVerbV1::GetJob.descriptor().parameters_json();
        assert!(abridged("rsi_control_get_job", get_job).is_none());
    }

    #[test]
    fn a_refusal_of_a_hidden_controls_arguments_carries_its_definition_7518() {
        let spec = |name: &str| HarnessToolSpec {
            name: name.to_string(),
            description: "List jobs".to_string(),
            parameters_json: r#"{"type":"object","properties":{"limit":{"type":"integer"}}}"#
                .to_string(),
            freeform: None,
            kind: crate::types::HarnessToolSpecKind::Function,
        };
        let mut refused = ToolResult {
            success: false,
            output: String::new(),
            error_msg: Some(r#"{"code":"invalid_input","field":"limit"}"#.to_string()),
        };
        attach_definition(&mut refused, Some(spec("rsi_control_list_jobs")));
        let envelope: Value = serde_json::from_str(refused.error_msg.as_deref().unwrap()).unwrap();
        assert_eq!(envelope["field"], "limit");
        assert_eq!(envelope["definition"]["name"], "rsi_control_list_jobs");
        assert_eq!(
            envelope["definition"]["parameters"]["properties"]["limit"]["type"],
            "integer"
        );
        // A non-control tool, or a success, is left as it was.
        let before = refused.clone();
        attach_definition(&mut refused, Some(spec("read_file")));
        assert_eq!(refused.error_msg, before.error_msg);
        let mut ok = ToolResult {
            success: true,
            output: "done".to_string(),
            error_msg: None,
        };
        attach_definition(&mut ok, Some(spec("rsi_control_list_jobs")));
        assert_eq!(ok.error_msg, None);
    }
}
