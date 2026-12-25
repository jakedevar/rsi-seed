#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::*;
use crate::agent_jobs::{AgentJobResultV1, ScopedToolProvenanceV1, ScopedToolSource};

const HEAD: &str = "15b4bca9287377963c4c73f514d7d4569c120bca";
const RED_TEST: &str =
    "session::rotation::tests::final_pipeline_handoff_from_epic_lead_still_rotates";

const RUNNER_EMITTED: [&str; 17] = [
    "offline_resolution_source_error",
    "infrastructure_budget_exhausted",
    "infrastructure_interrupted",
    "infrastructure_midrun_admission_timeout",
    "infrastructure_admission_timeout",
    "infrastructure_provenance_unverified",
    "infrastructure_host_restart",
    "infrastructure_browser",
    "infrastructure_network",
    "infrastructure_offline_unavailable",
    "infrastructure_target_growth_floor",
    "infrastructure_target_growth_ceiling",
    "runner_unavailable",
    "scoped_test_timeout",
    "changed_tests_not_run",
    "warning_gate_failed",
    "scoped_test_rust_tool_build_failed",
];

fn every_state() -> [JobState; 5] {
    let all = [
        JobState::Queued,
        JobState::Running,
        JobState::Succeeded,
        JobState::Failed,
        JobState::Lost,
    ];
    for state in all {
        match state {
            JobState::Queued
            | JobState::Running
            | JobState::Succeeded
            | JobState::Failed
            | JobState::Lost => {}
        }
    }
    all
}

fn declared_str_consts(source: &str, prefix: &str) -> Vec<String> {
    source
        .lines()
        .filter_map(|line| line.trim().strip_prefix("pub const "))
        .filter(|rest| rest.starts_with(prefix))
        .filter_map(|rest| rest.split_once(": &str = \""))
        .filter_map(|(_, value)| value.split_once('"'))
        .map(|(value, _)| value.to_owned())
        .collect()
}

fn job(state: JobState, result: Option<Value>, tool: Option<ScopedToolSource>) -> AgentJobV1 {
    let mut result: Option<AgentJobResultV1> =
        result.map(|value| serde_json::from_value(value).expect("result"));
    if let Some(result) = result.as_mut() {
        result.scoped_tool = tool.map(|source| ScopedToolProvenanceV1 {
            source,
            path: "/tool/scripts/scoped-test".into(),
            rev: None,
            files: Vec::new(),
            behind_rolling: None,
        });
    }
    serde_json::from_value(json!({
        "id": Uuid::new_v4(), "kind": "test", "name": null, "state": state.as_str(),
        "owner_session_id": Uuid::new_v4(), "unit_name": "u", "cwd": "/tmp", "log_path": "/tmp/log",
        "params": {"kind": "test", "scoped_test": {"base": "origin/rolling", "head": HEAD}},
        "exit_code": result.as_ref().and_then(|r| r.exit_code),
        "result": result, "created_at": "2026-12-05T00:00:00.000000000Z",
        "finished_at": null,
    }))
    .expect("job")
}

fn green() -> Value {
    json!({"exit_code": 0, "failing_tests": [], "refusal": null,
        "receipt": {"schema": 1, "base": "origin/rolling", "head": HEAD, "ok": true, "exit_code": 0,
            "plan": "precise", "failures": [], "packages": []}})
}

fn red(tests: &[&str], class: Option<&str>) -> Value {
    json!({"exit_code": 1, "refusal": null,
        "failing_tests": tests.iter().map(|test| format!("rsid {test}")).collect::<Vec<_>>(),
        "receipt": {"schema": 1, "base": "origin/rolling", "head": HEAD, "ok": false, "exit_code": 1,
            "plan": "targeted_subset", "failure_class": class,
            "failures": tests.iter().map(|test| json!({"kind": "lib", "package": "rsid", "target": "rsid", "test": test})).collect::<Vec<_>>(),
            "packages": [{"package": "rsid", "status": "failed", "phase": "test_failed", "completed": 9}]}})
}

fn judged(job: &AgentJobV1, known: &[(&str, u64)]) -> Option<Verdict> {
    let known = known
        .iter()
        .map(|(test, issue)| ((*test).to_owned(), *issue))
        .collect();
    verdict(job, &known)
}

fn no_verdict_class(verdict: Option<Verdict>) -> String {
    match verdict {
        Some(Verdict::NoVerdict(evidence)) => evidence.class.unwrap_or_default(),
        other => panic!("expected no_verdict, got {other:?}"),
    }
}

fn failures_class(verdict: Option<Verdict>) -> Option<String> {
    match verdict {
        Some(Verdict::Failures(evidence)) => evidence.class,
        other => panic!("expected failures, got {other:?}"),
    }
}

#[test]
fn verdict_is_total_over_every_job_end_and_receipt_class() {
    let rolling = Some(ScopedToolSource::Rolling);
    for state in every_state() {
        let ended = judged(&job(state, None, rolling.clone()), &[]);
        assert_eq!(ended.is_some(), state.is_terminal(), "{state:?}");
    }
    assert_eq!(
        no_verdict_class(judged(&job(JobState::Lost, None, rolling.clone()), &[])),
        JOB_LOST
    );

    let contract = include_str!("../../rsi-scoped-receipt/src/contract.rs");
    let mut classes = declared_str_consts(contract, "FAILURE_CLASS_");
    assert!(classes.len() >= 9, "{classes:?}");
    classes.extend(RUNNER_EMITTED.map(str::to_owned));
    for class in &classes {
        let kind = class_rule(class).unwrap_or_else(|| panic!("{class} has no row"));
        let ended = judged(
            &job(
                JobState::Failed,
                Some(red(&[], Some(class))),
                rolling.clone(),
            ),
            &[],
        );
        match kind {
            Kind::Failures => assert_eq!(failures_class(ended).as_deref(), Some(class.as_str())),
            Kind::NoVerdict => assert_eq!(&no_verdict_class(ended), class),
        }
    }

    let refusals = declared_str_consts(include_str!("agent_jobs.rs"), "JOB_");
    assert!(refusals.len() >= 20, "{refusals:?}");
    for refusal in refusals {
        let result = json!({"exit_code": null, "refusal": refusal, "failing_tests": []});
        for state in [JobState::Failed, JobState::Succeeded, JobState::Lost] {
            assert_eq!(
                no_verdict_class(judged(
                    &job(state, Some(result.clone()), rolling.clone()),
                    &[]
                )),
                refusal
            );
        }
    }

    let green_job = job(JobState::Succeeded, Some(green()), rolling.clone());
    let Some(Verdict::Green(evidence)) = judged(&green_job, &[]) else {
        panic!("a green rolling-tool run is green");
    };
    assert_eq!(evidence.head, HEAD);
    assert_eq!(evidence.job_id, green_job.id);
    for (label, source) in [
        ("candidate", Some(ScopedToolSource::Candidate)),
        ("sandbox", Some(ScopedToolSource::Sandbox)),
        ("unstamped", None),
    ] {
        assert_eq!(
            no_verdict_class(judged(
                &job(JobState::Succeeded, Some(green()), source),
                &[]
            )),
            TOOL_UNTRUSTED,
            "{label}"
        );
    }

    let new_red = job(
        JobState::Failed,
        Some(red(&[RED_TEST], None)),
        rolling.clone(),
    );
    let Some(Verdict::Failures(evidence)) = judged(&new_red, &[]) else {
        panic!("a new red is failures");
    };
    assert_eq!(evidence.new_failures, vec![RED_TEST.to_owned()]);
    let Some(Verdict::Failures(evidence)) = judged(&new_red, &[(RED_TEST, 2123)]) else {
        panic!("a nonzero exit is never green, even when an open record names every red");
    };
    assert_eq!(evidence.class.as_deref(), Some(BASELINE_COMPARISON_MISSING));
    assert_eq!(evidence.known_failures, vec![(RED_TEST.to_owned(), 2123)]);
    let mut compared = red(&[RED_TEST], None);
    compared["receipt"]["new_failures"] = json!([]);
    let Some(Verdict::Failures(evidence)) = judged(
        &job(JobState::Failed, Some(compared), rolling.clone()),
        &[(RED_TEST, 2123)],
    ) else {
        panic!("a compared red that open records name is still failures");
    };
    assert_eq!(evidence.class.as_deref(), Some(BASELINE_REDS_ONLY));
    assert_eq!(evidence.known_failures, vec![(RED_TEST.to_owned(), 2123)]);

    let mut base_red = red(&[RED_TEST], None);
    base_red["receipt"]["baseline_reds"] = base_red["receipt"]["failures"].clone();
    base_red["receipt"]["new_failures"] = json!([]);
    let Some(Verdict::Failures(evidence)) =
        judged(&job(JobState::Failed, Some(base_red), rolling.clone()), &[])
    else {
        panic!("a red that is red on the base too is not green");
    };
    assert_eq!(evidence.class.as_deref(), Some(BASELINE_REDS_ONLY));
    assert_eq!(evidence.baseline_reds, vec![RED_TEST.to_owned()]);

    let blind = job(JobState::Failed, Some(red(&[], None)), rolling.clone());
    assert_eq!(
        failures_class(judged(&blind, &[])).as_deref(),
        Some(UNATTRIBUTED_RED)
    );
    for (phase, class) in [
        ("build_failed", BUILD_FAILED),
        ("list_failed", LIST_FAILED),
        ("no_tests_selected", NO_TESTS_SELECTED),
    ] {
        let mut value = red(&[], None);
        value["receipt"]["packages"][0]["phase"] = phase.into();
        let ended = judged(&job(JobState::Failed, Some(value), rolling.clone()), &[]);
        assert_eq!(failures_class(ended).as_deref(), Some(class), "{phase}");
    }
    let mut stopped = red(&[], None);
    stopped["receipt"]["partial"] = true.into();
    assert_eq!(
        no_verdict_class(judged(
            &job(JobState::Failed, Some(stopped), rolling.clone()),
            &[]
        )),
        PARTIAL
    );
    let no_receipt = json!({"exit_code": 1, "refusal": null, "failing_tests": []});
    assert_eq!(
        no_verdict_class(judged(
            &job(JobState::Failed, Some(no_receipt), rolling),
            &[]
        )),
        RECEIPT_MISSING
    );
}

#[test]
fn a_red_receipt_is_never_no_verdict_over_the_receipt_corpus() {
    let goldens = rsi_scoped_receipt::corpus::goldens();
    assert!(goldens.len() > 40, "{}", goldens.len());
    let mut red = 0;
    for golden in goldens {
        let receipt = Receipt::new(&golden.receipt);
        let failing_test = receipt
            .failures()
            .is_some_and(|failures| !failures.is_empty());
        let compile_error = receipt
            .packages()
            .into_iter()
            .flatten()
            .any(|package| package.phase() == Some("build_failed"));
        let guard_red = receipt.failure_class()
            == Some(rsi_scoped_receipt::contract::FAILURE_CLASS_STATIC_GUARD_ONLY)
            || receipt.static_guards().is_some_and(|guards| {
                guards
                    .values()
                    .any(|guard| guard["status"] != "ok" && guard["status"] != "skipped")
            });
        let exit = golden.receipt["exit_code"].as_i64();
        let ok = receipt.ok() == Some(true) && exit == Some(0);
        let result = json!({
            "exit_code": exit, "refusal": null, "failing_tests": [], "receipt": golden.receipt,
        });
        let state = if ok {
            JobState::Succeeded
        } else {
            JobState::Failed
        };
        let ended = judged(
            &job(state, Some(result), Some(ScopedToolSource::Rolling)),
            &[],
        )
        .unwrap_or_else(|| panic!("{} ended with no verdict at all", golden.class));
        if failing_test || compile_error || guard_red {
            red += 1;
            assert!(
                !matches!(ended, Verdict::NoVerdict(_)),
                "{}: a red receipt is never no_verdict: {ended:?}",
                golden.class
            );
        }
        if ok
            && receipt.failure_class().is_none()
            && receipt.merges_cleanly_onto_rolling() != Some(false)
        {
            assert_eq!(ended.kind(), "green", "{}", golden.class);
        }
    }
    assert!(red > 5, "the corpus holds red receipts: {red}");
}

fn rolling_admitted(job: &AgentJobV1) -> bool {
    let Some(receipt) = job
        .result
        .as_ref()
        .and_then(|result| result.receipt.as_ref())
    else {
        return false;
    };
    let Some(head) = receipt.get("head").and_then(Value::as_str) else {
        return false;
    };
    let clean = job.state == JobState::Succeeded && job.exit_code == Some(0);
    let codes = [
        job.exit_code.map(i64::from),
        job.result
            .as_ref()
            .and_then(|result| result.exit_code)
            .map(i64::from),
        receipt.get("exit_code").and_then(Value::as_i64),
    ];
    let baseline_pass = job.state != JobState::Lost
        && job.exit_code == Some(1)
        && codes.iter().flatten().all(|code| *code == 1)
        && receipt
            .get("ok_reason")
            .and_then(Value::as_str)
            .is_some_and(|reason| {
                rsi_scoped_receipt::contract::BASELINE_ONLY_OK_REASONS.contains(&reason)
            });
    (clean || baseline_pass)
        && receipt.get("ok").and_then(Value::as_bool) == Some(true)
        && receipt
            .get("new_failures")
            .is_none_or(|value| value.is_null() || value.as_array().is_some_and(Vec::is_empty))
        && crate::agent_landing_candidate::assess_candidate(job, head).ok
}

#[test]
fn green_implies_rolling_admitted_the_row_over_the_corpus_8504() {
    let mut greens = 0;
    for golden in rsi_scoped_receipt::corpus::goldens() {
        let exit = golden.receipt["exit_code"].as_i64();
        for state in [JobState::Succeeded, JobState::Failed] {
            let result = json!({
                "exit_code": exit, "refusal": null, "failing_tests": [], "receipt": golden.receipt,
            });
            let candidate = job(state, Some(result), Some(ScopedToolSource::Rolling));
            if judged(&candidate, &[]).is_some_and(|found| found.kind() == "green") {
                greens += 1;
                assert!(
                    rolling_admitted(&candidate),
                    "{} {state:?}: green where rolling refused",
                    golden.class
                );
            }
        }
    }
    assert!(greens > 5, "{greens}");
}

#[test]
fn green_needs_the_runners_ok_a_clean_merge_and_every_candidate_check_8504() {
    let rolling = Some(ScopedToolSource::Rolling);
    let mut no_ok = green();
    no_ok["receipt"].as_object_mut().unwrap().remove("ok");
    assert_eq!(
        no_verdict_class(judged(
            &job(JobState::Succeeded, Some(no_ok), rolling.clone()),
            &[]
        )),
        MALFORMED_RECEIPT
    );
    let mut stray = green();
    stray["receipt"]["new_failures"] = json!(["not an entry"]);
    assert_eq!(
        no_verdict_class(judged(
            &job(JobState::Succeeded, Some(stray), rolling.clone()),
            &[]
        )),
        MALFORMED_RECEIPT
    );

    let mut conflict = green();
    conflict["receipt"]["merges_cleanly_onto_rolling"] = false.into();
    conflict["receipt"]["conflict_paths"] = json!(["crates/a/src/lib.rs"]);
    let Some(Verdict::Failures(evidence)) = judged(
        &job(JobState::Succeeded, Some(conflict), rolling.clone()),
        &[],
    ) else {
        panic!("a head that does not merge onto rolling is failures");
    };
    assert_eq!(evidence.class.as_deref(), Some(MERGE_CONFLICT));
    assert_eq!(
        evidence.items,
        vec!["conflict: crates/a/src/lib.rs".to_owned()]
    );

    let untrusted_red = job(
        JobState::Failed,
        Some(red(&[RED_TEST], None)),
        Some(ScopedToolSource::Candidate),
    );
    assert_eq!(
        no_verdict_class(judged(&untrusted_red, &[])),
        TOOL_UNTRUSTED
    );

    let mut stopped_build = red(&[], None);
    stopped_build["receipt"]["partial"] = true.into();
    stopped_build["receipt"]["packages"][0]["phase"] = "build_failed".into();
    let ended = judged(
        &job(JobState::Failed, Some(stopped_build), rolling.clone()),
        &[],
    );
    assert_eq!(failures_class(ended).as_deref(), Some(BUILD_FAILED));

    let mut generic = green();
    generic["receipt"]["runner"] = "generic_cargo".into();
    let ended = judged(&job(JobState::Succeeded, Some(generic), rolling), &[]);
    assert!(
        matches!(ended, Some(Verdict::Failures(_))),
        "a generic Cargo receipt that fails its contract is never green: {ended:?}"
    );
}

fn baseline_pass() -> Value {
    let mut value = red(&[RED_TEST], None);
    let receipt = &mut value["receipt"];
    receipt["ok"] = true.into();
    receipt["ok_reason"] = BASELINE_REDS_ONLY.into();
    receipt["baseline_reds"] = receipt["failures"].clone();
    receipt["new_failures"] = json!([]);
    value
}

#[test]
fn a_baseline_only_pass_the_runner_called_ok_is_green_whatever_the_job_state_8504() {
    let rolling = Some(ScopedToolSource::Rolling);
    for state in [JobState::Failed, JobState::Succeeded] {
        let ended = judged(&job(state, Some(baseline_pass()), rolling.clone()), &[]);
        let Some(Verdict::Green(evidence)) = ended else {
            panic!(
                "{state:?}: the runner's ok with exit 1 and its baseline reason is green: {ended:?}"
            );
        };
        assert_eq!(evidence.exit_code, Some(1));
        assert_eq!(evidence.baseline_reds, vec![RED_TEST.to_owned()]);
        assert_eq!(evidence.new_failures, Vec::<String>::new());
    }

    let mut unexplained = baseline_pass();
    unexplained["receipt"]
        .as_object_mut()
        .unwrap()
        .remove("ok_reason");
    let ended = judged(
        &job(JobState::Failed, Some(unexplained), rolling.clone()),
        &[],
    );
    assert!(matches!(ended, Some(Verdict::Failures(_))), "{ended:?}");

    assert_eq!(
        no_verdict_class(judged(
            &job(JobState::Failed, Some(green()), rolling.clone()),
            &[]
        )),
        EXIT_CODE_MISMATCH
    );

    let mut no_job_code = green();
    no_job_code["exit_code"] = Value::Null;
    assert_eq!(
        no_verdict_class(judged(
            &job(JobState::Succeeded, Some(no_job_code), rolling.clone()),
            &[]
        )),
        EXIT_CODE_MISMATCH
    );

    let mut disagreeing = baseline_pass();
    disagreeing["exit_code"] = 0.into();
    assert_eq!(
        no_verdict_class(judged(
            &job(JobState::Succeeded, Some(disagreeing), rolling.clone()),
            &[]
        )),
        EXIT_CODE_MISMATCH
    );

    let mut beside_a_guard = red(&[RED_TEST], None);
    beside_a_guard["receipt"]["baseline_reds"] = beside_a_guard["receipt"]["failures"].clone();
    beside_a_guard["receipt"]["static_guards"] = json!({"comment_policy": {"status": "failed"}});
    let ended = judged(&job(JobState::Failed, Some(beside_a_guard), rolling), &[]);
    let Some(Verdict::Failures(evidence)) = ended else {
        panic!("a failed guard beside a baseline red is failures: {ended:?}");
    };
    assert_eq!(evidence.items, vec!["guard: comment_policy".to_owned()]);
}

#[test]
fn a_reported_new_failure_is_failures_whatever_an_open_record_names_8504() {
    let rolling = Some(ScopedToolSource::Rolling);
    let entry = json!({"kind": "lib", "package": "rsid", "target": "rsid", "test": RED_TEST});
    let mut tracked = red(&[RED_TEST], None);
    tracked["receipt"]["new_failures"] = json!([entry.clone()]);
    let ended = judged(
        &job(JobState::Failed, Some(tracked), rolling.clone()),
        &[(RED_TEST, 2123)],
    );
    let Some(Verdict::Failures(evidence)) = ended else {
        panic!("a reported new failure is failures: {ended:?}");
    };
    assert_eq!(evidence.class.as_deref(), Some(NEW_FAILURES));
    assert_eq!(evidence.new_failures, vec![RED_TEST.to_owned()]);
    assert_eq!(evidence.known_failures, vec![(RED_TEST.to_owned(), 2123)]);

    let mut ok_beside_new = green();
    ok_beside_new["receipt"]["new_failures"] = json!([entry]);
    assert_eq!(
        failures_class(judged(
            &job(JobState::Succeeded, Some(ok_beside_new), rolling.clone()),
            &[(RED_TEST, 2123)]
        ))
        .as_deref(),
        Some(NEW_FAILURES)
    );

    let mut unparsed = green();
    unparsed["receipt"]["new_failures"] =
        json!([{"kind": "lib", "package": "rsid", "target": "rsid", "test": 7}]);
    assert_eq!(
        no_verdict_class(judged(
            &job(JobState::Succeeded, Some(unparsed), rolling.clone()),
            &[]
        )),
        MALFORMED_RECEIPT
    );

    let mut mistyped = green();
    mistyped["receipt"]["merges_cleanly_onto_rolling"] = "yes".into();
    assert_eq!(
        no_verdict_class(judged(
            &job(JobState::Succeeded, Some(mistyped), rolling.clone()),
            &[]
        )),
        MALFORMED_RECEIPT
    );
    let mut unprobed = green();
    unprobed["receipt"]["merges_cleanly_onto_rolling"] = Value::Null;
    let ended = judged(&job(JobState::Succeeded, Some(unprobed), rolling), &[]);
    assert!(matches!(ended, Some(Verdict::Green(_))), "{ended:?}");
}

#[test]
fn a_partial_or_unfinished_receipt_is_never_green_8504() {
    let rolling = Some(ScopedToolSource::Rolling);
    let mut partial = green();
    partial["receipt"]["partial"] = true.into();
    assert_eq!(
        no_verdict_class(judged(
            &job(JobState::Succeeded, Some(partial), rolling.clone()),
            &[]
        )),
        PARTIAL
    );
    let mut running = green();
    running["receipt"]["packages"] = json!([{"package": "rsid", "status": "running"}]);
    assert_eq!(
        no_verdict_class(judged(
            &job(JobState::Succeeded, Some(running), rolling),
            &[]
        )),
        UNFINISHED
    );
}

fn profile_job(params: Value, state: JobState, exit: i32) -> AgentJobV1 {
    use crate::agent_jobs::{
        ProfileVerificationBindingV1, ProfileVerificationV1, ScopedToolFileV1,
    };
    let result = json!({"exit_code": exit, "refusal": null, "failing_tests": []});
    let mut job = job(state, Some(result), None);
    job.params = serde_json::from_value(params).expect("params");
    job.finished_at = Some("2026-12-05T00:01:00.000000000Z".into());
    job.result.as_mut().unwrap().profile_verification = Some(ProfileVerificationV1 {
        binding: ProfileVerificationBindingV1 {
            version: 1,
            head: HEAD.into(),
            cwd: job.cwd.clone(),
            clean: true,
            profile_digest: "a".repeat(64),
            tools: vec![ScopedToolFileV1 {
                path: "/usr/bin/make".into(),
                blob: Some("b".repeat(64)),
            }],
            argv: vec!["/bin/sh".into()],
            commands: 1,
            warning_policy: "generic".into(),
        },
        completed_commands: 1,
        warning_verdict: "generic_command_exit".into(),
    });
    job
}

#[test]
fn a_profile_backed_job_is_judged_at_its_bound_head_in_both_forms_8504() {
    for params in [
        json!({"kind": "test", "scoped_test": {"base": "origin/rolling"}}),
        json!({"kind": "test", "recipe": "test"}),
    ] {
        let passed = profile_job(params.clone(), JobState::Succeeded, 0);
        let ended = judged(&passed, &[]);
        let Some(Verdict::Green(evidence)) = ended else {
            panic!("{params}: a successful profile run is green: {ended:?}");
        };
        assert_eq!(evidence.head, HEAD);
        assert_eq!(evidence.job_id, passed.id);

        let ended = judged(&profile_job(params.clone(), JobState::Failed, 1), &[]);
        assert_eq!(
            failures_class(ended).as_deref(),
            Some(crate::agent_landing_candidate::CANDIDATE_JOB_NOT_GREEN),
            "{params}"
        );
    }
}

#[test]
fn an_offline_source_resolution_error_counts_and_an_unavailable_offline_does_not_7294() {
    let rolling = Some(ScopedToolSource::Rolling);
    let counted = judged(
        &job(
            JobState::Failed,
            Some(red(&[], Some("offline_resolution_source_error"))),
            rolling.clone(),
        ),
        &[],
    );
    assert_eq!(
        failures_class(counted).as_deref(),
        Some("offline_resolution_source_error")
    );
    let unavailable = judged(
        &job(
            JobState::Failed,
            Some(red(&[], Some("infrastructure_offline_unavailable"))),
            rolling,
        ),
        &[],
    );
    assert_eq!(
        no_verdict_class(unavailable),
        "infrastructure_offline_unavailable"
    );
}

fn cut_receipt() -> Value {
    json!({"exit_code": 124, "refusal": null, "failing_tests": [],
        "receipt": {"schema": 1, "base": "origin/rolling", "head": HEAD, "ok": false, "exit_code": 124,
            "plan": "targeted_subset", "failures": [],
            "packages": [
                {"package": "rsi-common", "status": "passed", "phase": "complete", "completed": 9},
                {"package": "rsid", "status": "failed", "phase": "timed_out", "completed": 807}
            ],
            "test_time_box": {"limit_sec": 600.0, "lanes": [{"package": "rsid", "box_expired": true}]},
            "resumable": {"head": HEAD, "finished_packages": ["rsi-common"], "rerun_packages": ["rsid"], "failure_class": null}}})
}

#[test]
fn a_time_box_cut_with_no_red_is_no_verdict_and_resumable_8943() {
    let rolling = Some(ScopedToolSource::Rolling);
    let ended = judged(
        &job(JobState::Failed, Some(cut_receipt()), rolling.clone()),
        &[],
    );
    assert_eq!(no_verdict_class(ended), TIME_BOX_CUT);

    let mut classed = cut_receipt();
    classed["receipt"]["failure_class"] = json!("scoped_test_timeout");
    let ended = judged(&job(JobState::Failed, Some(classed), rolling.clone()), &[]);
    assert_eq!(no_verdict_class(ended), TIME_BOX_CUT);

    let mut fresh = cut_receipt();
    fresh["receipt"]
        .as_object_mut()
        .unwrap()
        .remove("resumable");
    let ended = judged(&job(JobState::Failed, Some(fresh), rolling), &[]);
    assert_eq!(
        failures_class(ended).as_deref(),
        Some(UNATTRIBUTED_RED),
        "nothing to resume: the red stays blocking"
    );
}

#[test]
fn a_time_box_cut_resumes_only_when_every_red_is_named_8943() {
    let rolling = Some(ScopedToolSource::Rolling);
    let entry = json!({"kind": "lib", "package": "rsid", "target": "rsid", "test": RED_TEST});
    let mut stale = cut_receipt();
    stale["failing_tests"] = json!([format!("rsid {RED_TEST}")]);
    stale["receipt"]["failures"] = json!([entry.clone()]);
    stale["receipt"]["new_failures"] = json!([entry]);

    let ended = judged(
        &job(JobState::Failed, Some(stale.clone()), rolling.clone()),
        &[(RED_TEST, 8946)],
    );
    let Some(Verdict::NoVerdict(evidence)) = ended else {
        panic!("a cut beside a recorded red resumes: {ended:?}");
    };
    assert_eq!(evidence.class.as_deref(), Some(TIME_BOX_CUT));
    assert_eq!(evidence.known_failures, vec![(RED_TEST.to_owned(), 8946)]);
    assert!(evidence.new_failures.is_empty());

    let ended = judged(&job(JobState::Failed, Some(stale), rolling), &[]);
    let Some(Verdict::Failures(evidence)) = ended else {
        panic!("an unrecorded red beside a cut blocks at once: {ended:?}");
    };
    assert_eq!(evidence.class.as_deref(), Some(NEW_FAILURES));
    assert_eq!(evidence.new_failures, vec![RED_TEST.to_owned()]);
}

fn cut_with_package_red() -> Value {
    let mut cut = cut_receipt();
    cut["receipt"]["packages"] = json!([
        {"package": "rsi-common", "status": "passed", "phase": "complete", "completed": 9},
        {"package": "rsid", "status": "failed", "phase": "timed_out", "completed": 807,
            "failed_tests": [{"kind": "lib", "package": "rsid", "target": "rsid", "test": RED_TEST}]}
    ]);
    cut
}

#[test]
fn a_cut_run_whose_red_lives_only_in_a_package_entry_is_judged_by_that_red_8943() {
    let rolling = Some(ScopedToolSource::Rolling);
    let ended = judged(
        &job(
            JobState::Failed,
            Some(cut_with_package_red()),
            rolling.clone(),
        ),
        &[],
    );
    let Some(Verdict::Failures(evidence)) = ended else {
        panic!("an unrecorded package red blocks a cut run: {ended:?}");
    };
    assert_eq!(evidence.new_failures, vec![RED_TEST.to_owned()]);

    let ended = judged(
        &job(JobState::Failed, Some(cut_with_package_red()), rolling),
        &[(RED_TEST, 8946)],
    );
    let Some(Verdict::NoVerdict(evidence)) = ended else {
        panic!("a recorded package red beside a cut resumes: {ended:?}");
    };
    assert_eq!(evidence.class.as_deref(), Some(TIME_BOX_CUT));
    assert_eq!(evidence.known_failures, vec![(RED_TEST.to_owned(), 8946)]);
}

#[test]
fn a_cut_run_with_an_unnamed_package_red_or_a_red_lane_still_blocks_8943() {
    let rolling = Some(ScopedToolSource::Rolling);
    let mut unnamed = cut_receipt();
    unnamed["receipt"]["packages"][0] = json!({"package": "rsi-common", "status": "failed", "phase": "test_failed", "completed": 9});
    let ended = judged(&job(JobState::Failed, Some(unnamed), rolling.clone()), &[]);
    assert!(
        matches!(ended, Some(Verdict::Failures(_))),
        "a red package that names no test is no cut: {ended:?}"
    );

    let mut lane = cut_receipt();
    lane["receipt"]["desktop"] = json!([{"lane": "desktop", "status": "failed"}]);
    let ended = judged(&job(JobState::Failed, Some(lane), rolling.clone()), &[]);
    assert!(
        matches!(ended, Some(Verdict::Failures(_))),
        "a red desktop lane is a real red: {ended:?}"
    );

    let mut partial = cut_receipt();
    partial["receipt"]["packages"][1]["status"] = json!("running");
    let ended = judged(&job(JobState::Failed, Some(partial), rolling), &[]);
    assert!(
        !matches!(ended, Some(Verdict::NoVerdict(ref evidence)) if evidence.class.as_deref() == Some(TIME_BOX_CUT)),
        "an unfinished package is not the cut verdict: {ended:?}"
    );
}

#[test]
fn a_run_red_only_on_the_warning_gate_names_it_8943() {
    let rolling = Some(ScopedToolSource::Rolling);
    let value = json!({"exit_code": 1, "refusal": null, "failing_tests": [],
        "receipt": {"schema": 1, "base": "origin/rolling", "head": HEAD, "ok": false, "exit_code": 1,
            "plan": "targeted_subset", "failures": [], "new_failures": [], "baseline_reds": [],
            "warnings": {"status": "new_warnings"},
            "packages": [{"package": "rsid", "status": "passed", "phase": "complete", "completed": 853}]}});
    let ended = judged(&job(JobState::Failed, Some(value), rolling), &[]);
    let Some(Verdict::Failures(evidence)) = ended else {
        panic!("a warning-gate red blocks: {ended:?}");
    };
    assert_eq!(evidence.class.as_deref(), Some("warning_gate_failed"));
    assert_eq!(evidence.items, vec!["warnings: new_warnings".to_owned()]);
}

#[test]
fn finished_packages_reads_names_and_objects_from_the_resumable_block_9123() {
    let rolling = Some(ScopedToolSource::Rolling);
    let mut cut = cut_receipt();
    assert_eq!(
        finished_packages(&job(JobState::Failed, Some(cut.clone()), rolling.clone())),
        ["rsi-common".to_owned()].into()
    );
    cut["receipt"]["resumable"]["finished_packages"] = json!([
        {"package": "rsi-common", "completed": 9, "plan_digest": "d"},
        {"package": "rsid-store", "completed": 4, "plan_digest": "e"}
    ]);
    assert_eq!(
        finished_packages(&job(JobState::Failed, Some(cut), rolling.clone())),
        ["rsi-common".to_owned(), "rsid-store".to_owned()].into()
    );
    assert!(finished_packages(&job(JobState::Failed, Some(green()), rolling)).is_empty());
    assert!(finished_packages(&job(JobState::Failed, None, None)).is_empty());
}
