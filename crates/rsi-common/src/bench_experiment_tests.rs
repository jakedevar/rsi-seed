//! Synthetic records for the profile experiment comparator (#5962 slices 3 and 4). No run, no model.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::float_cmp)]

use super::*;
use crate::bench_record::{
    DEFAULT_BOOTSTRAP_SEED, EffectiveInputs, RunInfo, SCHEMA_VERSION, Timeouts, Totals, TrialRow,
    Verdict, compare,
};

const BASE_PROMPT: &str = "4bd0f4e1b0d6c1a7f2a2b3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718";

fn choice(text: &str) -> BenchProfileChoice {
    text.parse().unwrap()
}

fn declaration(baseline: &str, candidate: &str) -> ExperimentDeclaration {
    ExperimentDeclaration {
        baseline: choice(baseline),
        candidate: choice(candidate),
        split: "search".into(),
    }
}

fn evidence(profile: &BenchProfileChoice) -> ProfileEvidence {
    ProfileEvidence {
        base_prompt_digest: BASE_PROMPT.into(),
        base_prompt_version: 3,
        effective_digest: format!(
            "{:0>64}",
            profile.family.len() * 1000 + profile.revision as usize
        ),
        family: profile.family.clone(),
        prompt_addendum_digest: None,
        revision: profile.revision,
        selection_reason: Some(EXPLICIT_SELECTION.into()),
    }
}

fn trial(task: &str, attempt: u32, passed: bool, profile: &ProfileEvidence) -> TrialRow {
    TrialRow {
        attempt,
        build_sha: "1".repeat(40),
        cached_tokens: 600,
        cost_usd: 0.25,
        exception_type: None,
        failure_cause: (!passed).then(|| "verifier_failed".to_string()),
        harness_source_digest: format!("sha256:{}", "f".repeat(64)),
        harness_version_hash: format!("hvh-{task}"),
        image_digest: format!("sha256:{}", "a".repeat(64)),
        infra_interrupted: false,
        invalid_route: false,
        output_tokens: 300,
        passed,
        profile_digest: Some(profile.effective_digest.clone()),
        prompt_tokens: 1000,
        read_output_calls: 0,
        reasoning_tokens: 50,
        reward: if passed { 1.0 } else { 0.0 },
        reward_valid: true,
        session_id: Some(format!("session-{task}-{attempt}")),
        split: "search".into(),
        spills: 0,
        stop_reason: None,
        suspected_solution_lookup: false,
        task: task.into(),
        trace_sha256: None,
        turns: 4,
        wall_ms: 1000,
    }
}

/// One arm on the same pinned inputs, under `profile`, with these per-task outcomes (k = 1).
fn arm(profile: &str, outcomes: &[(&str, bool)]) -> BenchRunRecord {
    let profile = choice(profile);
    let evidence = evidence(&profile);
    let mut sampling = BTreeMap::new();
    sampling.insert("agent".to_string(), serde_json::json!("rsi"));
    sampling.insert("per_task_cap_usd".to_string(), serde_json::json!(0.4));
    sampling.insert(
        "profile".to_string(),
        serde_json::to_value(&profile).unwrap(),
    );
    let mut record = BenchRunRecord {
        run: RunInfo {
            adapter_tree_hash: "sha256:evaluator".into(),
            build_sha: "1".repeat(40),
            concurrency: 4,
            config_digest: format!("sha256:config-{profile}"),
            dataset_commit: "2fd12b88aafdd04a52c298e3940bcb189f9766d6".into(),
            dataset_repo: "harbor-framework/terminal-bench-2".into(),
            effective_inputs: EffectiveInputs {
                loop_knobs: "loop".into(),
                overlay: "overlay".into(),
                policy: "policy".into(),
                prompt: evidence.prompt_component_digest(),
                tool_spec: "tools".into(),
            },
            effort: "high".into(),
            finished_at: "2026-11-09T13:00:00.000000000Z".into(),
            harbor_version: "rsi-tb2/1;parity=harbor-0.24.0".into(),
            harness_build_digest: format!("build-{profile}"),
            harness_source_digest: format!("sha256:{}", "f".repeat(64)),
            host: "ssh://arch-laptop".into(),
            image_digests: outcomes
                .iter()
                .map(|(task, _)| ((*task).to_string(), format!("sha256:{}", "a".repeat(64))))
                .collect(),
            k: 1,
            model: "z-ai/glm-5.3-flashx".into(),
            observation_fingerprint: String::new(),
            profile: Some(evidence.clone()),
            route: "harness".into(),
            sampling,
            split: "search".into(),
            started_at: "2026-11-09T12:00:00.000000000Z".into(),
            tasks: outcomes
                .iter()
                .map(|(task, _)| (*task).to_string())
                .collect(),
            timeouts: Timeouts {
                agent_sec: 900,
                multiplier: 1.0,
                verifier_sec: 600,
            },
            totals: Totals::default(),
        },
        schema_version: SCHEMA_VERSION,
        trials: outcomes
            .iter()
            .map(|(task, passed)| trial(task, 1, *passed, &evidence))
            .collect(),
    };
    record.seal();
    record
}

const BASELINE: [(&str, bool); 4] = [("t1", false), ("t2", true), ("t3", false), ("t4", true)];
const CANDIDATE: [(&str, bool); 4] = [("t1", true), ("t2", true), ("t3", true), ("t4", false)];

fn refused(
    baseline: &BenchRunRecord,
    candidate: &BenchRunRecord,
    declared: &ExperimentDeclaration,
) -> Vec<Refusal> {
    match experiment_compare(baseline, candidate, declared, DEFAULT_BOOTSTRAP_SEED) {
        Err(ExperimentError::Refused(refusals)) => refusals,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

fn fields(refusals: &[Refusal]) -> Vec<&str> {
    refusals.iter().map(|r| r.field.as_str()).collect()
}

/// Mutate a record and reseal it, as a real run with that difference would have been sealed.
fn changed(mut record: BenchRunRecord, edit: impl FnOnce(&mut BenchRunRecord)) -> BenchRunRecord {
    edit(&mut record);
    record.seal();
    record
}

#[test]
fn a_clean_pair_is_accepted_with_its_deltas_fingerprints_and_cost() {
    let (a, b) = (arm("base:1", &BASELINE), arm("anthropic:1", &CANDIDATE));
    let declared = declaration("base:1", "anthropic:1");
    let experiment = experiment_compare(&a, &b, &declared, DEFAULT_BOOTSTRAP_SEED).unwrap();

    let deltas: Vec<&str> = experiment
        .allowed_deltas
        .iter()
        .map(|d| d.field.as_str())
        .collect();
    assert_eq!(
        deltas,
        [
            "effective_inputs.prompt",
            "harness_build_digest",
            "config_digest",
            "observation_fingerprint",
            "sampling.profile"
        ]
    );
    assert_eq!(
        experiment.allowed_deltas[4],
        Delta {
            field: "sampling.profile".into(),
            baseline: "base:1".into(),
            candidate: "anthropic:1".into(),
        }
    );
    // Both full fingerprints are carried, and they are the records' own.
    assert_eq!(
        experiment.baseline.observation_fingerprint,
        a.run.observation_fingerprint
    );
    assert_eq!(
        experiment.baseline.fingerprint_inputs,
        a.fingerprint_inputs()
    );
    assert_eq!(
        experiment.candidate.fingerprint_inputs,
        b.fingerprint_inputs()
    );
    assert_eq!(experiment.candidate.profile.id(), "anthropic:1");

    // The paired statistics are compare's: +1, 0, +1, -1 over four tasks.
    assert_eq!(experiment.comparison.improved, 2);
    assert_eq!(experiment.comparison.regressed, 1);
    assert_eq!(experiment.comparison.unchanged, 1);
    assert_eq!(experiment.comparison.mean_diff, 0.25);
    assert_eq!(experiment.comparison.verdict, Verdict::Inconclusive);

    let cost = &experiment.candidate.cost;
    assert_eq!(
        (cost.attempted_trials, cost.valid_trials, cost.passed_trials),
        (4, 4, 3)
    );
    assert_eq!(cost.recorded_usd, 1.0);
    assert_eq!(cost.usd_per_attempted_trial, Some(0.25));
    assert_eq!(cost.usd_per_success, Some(1.0 / 3.0));
    assert_eq!(
        (cost.prompt_tokens, cost.cached_tokens, cost.output_tokens),
        (4000, 2400, 1200)
    );
    assert_eq!(
        experiment.baseline.cost.failure_causes["verifier_failed"],
        2
    );
    assert_eq!(experiment.baseline.cost.unpriced_trials, 0);

    // The JSON report names everything an evaluator needs.
    let text = serde_json::to_string(&experiment).unwrap();
    for key in [
        "allowed_deltas",
        "fingerprint_inputs",
        "observation_fingerprint",
        "usd_per_success",
        "selection_reason",
        "per_task",
    ] {
        assert!(text.contains(key), "{key}");
    }
}

/// The ordinary compare is unchanged: it still refuses the experiment's pair on the prompt
/// digest, the first effective input that differs.
#[test]
fn the_ordinary_compare_still_refuses_a_profile_pair() {
    let (a, b) = (arm("base:1", &BASELINE), arm("anthropic:1", &CANDIDATE));
    match compare(&a, &b, DEFAULT_BOOTSTRAP_SEED) {
        Err(BenchError::NotComparable { field, .. }) => {
            assert_eq!(field, "effective_inputs.prompt");
        }
        other => panic!("compare must refuse, got {other:?}"),
    }
}

/// Every change to a pinned input refuses the experiment, and all of them are named at once.
#[test]
fn every_pinned_input_change_is_refused_and_every_mismatch_is_reported() {
    let a = arm("base:1", &BASELINE);
    let b = arm("anthropic:1", &CANDIDATE);
    let declared = declaration("base:1", "anthropic:1");
    type Edit = fn(&mut BenchRunRecord);
    let edits: [(&str, Edit); 18] = [
        ("dataset_repo", |r| r.run.dataset_repo = "other/repo".into()),
        ("dataset_commit", |r| r.run.dataset_commit = "0".repeat(40)),
        ("image_digests", |r| {
            r.run
                .image_digests
                .insert("t1".into(), format!("sha256:{}", "b".repeat(64)));
        }),
        ("harbor_version", |r| r.run.harbor_version = "0.25.0".into()),
        ("adapter_tree_hash", |r| {
            r.run.adapter_tree_hash = "other".into()
        }),
        ("model", |r| r.run.model = "z-ai/glm-5.4".into()),
        ("effort", |r| r.run.effort = "low".into()),
        ("route", |r| r.run.route = "direct".into()),
        ("sampling (without profile)", |r| {
            r.run
                .sampling
                .insert("per_task_cap_usd".into(), serde_json::json!(0.8));
        }),
        ("timeouts", |r| r.run.timeouts.agent_sec = 1800),
        ("host", |r| r.run.host = "ssh://other".into()),
        ("concurrency", |r| r.run.concurrency = 2),
        ("effective_inputs.tool_spec", |r| {
            r.run.effective_inputs.tool_spec = "tools-2".into();
        }),
        ("effective_inputs.policy", |r| {
            r.run.effective_inputs.policy = "policy-2".into();
        }),
        ("effective_inputs.loop_knobs", |r| {
            r.run.effective_inputs.loop_knobs = "loop-2".into();
        }),
        ("effective_inputs.overlay", |r| {
            r.run.effective_inputs.overlay = "overlay-2".into();
        }),
        ("build_sha", |r| {
            r.run.build_sha = "2".repeat(40);
            for t in &mut r.trials {
                t.build_sha = "2".repeat(40);
            }
        }),
        ("harness_source_digest", |r| {
            let digest = format!("sha256:{}", "e".repeat(64));
            r.run.harness_source_digest.clone_from(&digest);
            for t in &mut r.trials {
                t.harness_source_digest.clone_from(&digest);
            }
        }),
    ];
    for (field, edit) in edits {
        let refusals = refused(&a, &changed(b.clone(), edit), &declared);
        assert_eq!(fields(&refusals), [field], "{refusals:?}");
        assert!(refusals[0].detail.starts_with("baseline "), "{refusals:?}");
    }

    // Several at once: each is named, not only the first.
    let many = changed(b.clone(), |r| {
        r.run.model = "z-ai/glm-5.4".into();
        r.run.route = "direct".into();
        r.run.effort = "low".into();
    });
    let refusals = refused(&a, &many, &declared);
    assert_eq!(fields(&refusals), ["model", "effort", "route"]);
    let message = ExperimentError::Refused(refusals).to_string();
    assert!(message.contains("3 violation(s)"), "{message}");
    assert!(message.contains("model: baseline z-ai/glm-5.3-flashx, candidate z-ai/glm-5.4"));
}

/// k, the task set and the split are pinned too; a different task set also fails the
/// receipts check of the arm that lacks rows.
#[test]
fn k_tasks_and_split_are_pinned() {
    let a = arm("base:1", &BASELINE);
    let declared = declaration("base:1", "anthropic:1");
    let fewer = arm("anthropic:1", &CANDIDATE[..3]);
    let refusals = refused(&a, &fewer, &declared);
    assert!(fields(&refusals).contains(&"tasks"), "{refusals:?}");
    assert!(fields(&refusals).contains(&"image_digests"), "{refusals:?}");

    let doubled = changed(arm("anthropic:1", &CANDIDATE), |r| r.run.k = 2);
    let refusals = refused(&a, &doubled, &declared);
    assert!(fields(&refusals).contains(&"k"), "{refusals:?}");
    // k = 2 with one row per task is an incomplete receipt.
    assert!(
        fields(&refusals).contains(&"candidate.trials[t1].rows"),
        "{refusals:?}"
    );

    let held = ExperimentDeclaration {
        split: "held_out".into(),
        ..declared.clone()
    };
    let refusals = refused(&a, &arm("anthropic:1", &CANDIDATE), &held);
    assert!(
        fields(&refusals).contains(&"baseline.split"),
        "{refusals:?}"
    );
    assert!(
        fields(&refusals).contains(&"candidate.split"),
        "{refusals:?}"
    );
    let bogus = ExperimentDeclaration {
        split: "everything".into(),
        ..declared
    };
    let refusals = refused(&a, &arm("anthropic:1", &CANDIDATE), &bogus);
    assert!(
        fields(&refusals).contains(&"declaration.split"),
        "{refusals:?}"
    );
}

/// Profile evidence must be present, be the declared profile, be explicitly selected, be
/// named in the sampling, be carried by every trial and reproduce the prompt digest.
#[test]
fn missing_or_inconsistent_profile_evidence_is_refused() {
    let a = arm("base:1", &BASELINE);
    let b = arm("anthropic:1", &CANDIDATE);
    let declared = declaration("base:1", "anthropic:1");

    let none = changed(b.clone(), |r| r.run.profile = None);
    assert!(fields(&refused(&a, &none, &declared)).contains(&"candidate.profile"));

    let other = declaration("base:1", "open_ai:1");
    let refusals = refused(&a, &b, &other);
    assert_eq!(
        fields(&refusals),
        ["candidate.sampling.profile", "candidate.profile"],
        "{refusals:?}"
    );

    let resolved = changed(b.clone(), |r| {
        r.run.profile.as_mut().unwrap().selection_reason = Some("family_matched".into());
    });
    assert_eq!(
        fields(&refused(&a, &resolved, &declared)),
        ["candidate.profile.selection_reason"]
    );

    // A base prompt change hidden behind the profile: the recorded prompt digest no longer
    // reproduces from the evidence the record claims.
    let hidden = changed(b.clone(), |r| {
        r.run.effective_inputs.prompt = "f".repeat(64);
    });
    assert_eq!(
        fields(&refused(&a, &hidden, &declared)),
        ["candidate.effective_inputs.prompt"]
    );
    // And when the evidence itself names another base prompt, the arms disagree on it.
    let moved = changed(b.clone(), |r| {
        let profile = r.run.profile.as_mut().unwrap();
        profile.base_prompt_digest = "c".repeat(64);
        r.run.effective_inputs.prompt = profile.prompt_component_digest();
    });
    assert_eq!(
        fields(&refused(&a, &moved, &declared)),
        ["profile.base_prompt"]
    );

    let mixed = changed(b.clone(), |r| {
        r.trials[2].profile_digest = Some("9".repeat(64));
        r.trials[3].profile_digest = None;
    });
    assert_eq!(
        fields(&refused(&a, &mixed, &declared)),
        [
            "candidate.trials[t3#1].profile_digest",
            "candidate.trials[t4#1].profile_digest"
        ]
    );

    let unnamed = changed(b.clone(), |r| {
        r.run.sampling.remove("profile");
    });
    assert_eq!(
        fields(&refused(&a, &unnamed, &declared)),
        ["candidate.sampling.profile"]
    );

    let same = declaration("base:1", "base:1");
    assert!(fields(&refused(&a, &a, &same)).contains(&"declaration"));
}

/// Incomplete or unclean receipts refuse the experiment: a missing row, a valid trial with no
/// session, a suspected solution lookup, a held-out trial in a search experiment, a trial on
/// another build.
#[test]
fn incomplete_or_leaky_receipts_are_refused() {
    let a = arm("base:1", &BASELINE);
    let b = arm("anthropic:1", &CANDIDATE);
    let declared = declaration("base:1", "anthropic:1");

    let missing = changed(b.clone(), |r| {
        r.trials.pop();
    });
    assert_eq!(
        fields(&refused(&a, &missing, &declared)),
        ["candidate.trials[t4].rows"]
    );
    let sessionless = changed(b.clone(), |r| r.trials[0].session_id = None);
    assert_eq!(
        fields(&refused(&a, &sessionless, &declared)),
        ["candidate.trials[t1#1].session_id"]
    );
    // An invalid trial that never had a session is counted, not refused.
    let never_ran = changed(b.clone(), |r| {
        let t = &mut r.trials[0];
        t.session_id = None;
        t.profile_digest = None;
        t.reward_valid = false;
        t.passed = false;
        t.failure_cause = Some("budget_exhausted".into());
    });
    let experiment = experiment_compare(&a, &never_ran, &declared, DEFAULT_BOOTSTRAP_SEED).unwrap();
    assert_eq!(experiment.candidate.cost.invalid_trials, 1);
    assert_eq!(experiment.comparison.unscored_tasks, ["t1"]);

    let lookup = changed(b.clone(), |r| r.trials[1].suspected_solution_lookup = true);
    assert_eq!(
        fields(&refused(&a, &lookup, &declared)),
        ["candidate.trials[t2#1].suspected_solution_lookup"]
    );
    let leaked = changed(b.clone(), |r| r.trials[1].split = "held_out".into());
    assert_eq!(
        fields(&refused(&a, &leaked, &declared)),
        ["candidate.trials[t2#1].split"]
    );
    let redeployed = changed(b.clone(), |r| r.trials[1].build_sha = "3".repeat(40));
    assert_eq!(
        fields(&refused(&a, &redeployed, &declared)),
        ["candidate.trials[t2#1].build_sha"]
    );

    // A malformed record is a record error, before any experiment check.
    let mut stale = b.clone();
    stale.run.model = "tampered".into();
    assert!(matches!(
        experiment_compare(&a, &stale, &declared, DEFAULT_BOOTSTRAP_SEED),
        Err(ExperimentError::Record(
            BenchError::FingerprintMismatch { .. }
        ))
    ));
}

/// Many per-trial violations of one kind are listed up to the cap and then counted.
#[test]
fn per_trial_violations_are_listed_up_to_a_cap() {
    let outcomes: Vec<(String, bool)> = (0..12).map(|i| (format!("t{i:02}"), true)).collect();
    let outcomes: Vec<(&str, bool)> = outcomes.iter().map(|(t, p)| (t.as_str(), *p)).collect();
    let a = arm("base:1", &outcomes);
    let b = changed(arm("anthropic:1", &outcomes), |r| {
        for t in &mut r.trials {
            t.suspected_solution_lookup = true;
        }
    });
    let refusals = refused(&a, &b, &declaration("base:1", "anthropic:1"));
    assert_eq!(refusals.len(), MAX_LISTED + 1, "{refusals:?}");
    assert_eq!(
        refusals.last().unwrap(),
        &Refusal {
            field: "trials.suspected_solution_lookup".into(),
            detail: "4 more trial(s) not listed".into(),
        }
    );
}

/// A trial that used tokens but recorded no cost withholds every per-trial figure: spend is
/// never inferred.
#[test]
fn an_unpriced_trial_withholds_the_per_trial_cost() {
    let a = arm("base:1", &BASELINE);
    let b = changed(arm("anthropic:1", &CANDIDATE), |r| {
        r.trials[0].cost_usd = 0.0
    });
    let experiment = experiment_compare(
        &a,
        &b,
        &declaration("base:1", "anthropic:1"),
        DEFAULT_BOOTSTRAP_SEED,
    )
    .unwrap();
    let cost = &experiment.candidate.cost;
    assert_eq!(cost.unpriced_trials, 1);
    assert_eq!(cost.recorded_usd, 0.75);
    assert_eq!(
        (
            cost.usd_per_attempted_trial,
            cost.usd_per_valid_trial,
            cost.usd_per_success
        ),
        (None, None, None)
    );
    assert_eq!(experiment.baseline.cost.usd_per_valid_trial, Some(0.25));
}

const ADDENDUM: &str = "58df0cdf8415311cd016e2fe808be54aa0f8be54ede4b8e1cfba1e1511000c59";

/// An arm whose profile adds prompt text: the evidence carries the addendum digest and the
/// recorded prompt component is the one a launch with that addendum records.
fn prompt_seam_arm(profile: &str, outcomes: &[(&str, bool)]) -> BenchRunRecord {
    changed(arm(profile, outcomes), |r| {
        let evidence = r.run.profile.as_mut().unwrap();
        evidence.prompt_addendum_digest = Some(ADDENDUM.into());
        r.run.effective_inputs.prompt = evidence.prompt_component_digest();
    })
}

/// #5962 slice 4: a prompt-seam profile (`deep_seek:2` against `deep_seek:1`) is accepted with
/// `harness_version_hash` still equal task by task, and the text it adds is reported as the
/// `profile.prompt_addendum_digest` delta beside the profile's other allowed deltas.
#[test]
fn a_prompt_seam_profile_is_attributed_by_its_addendum_digest() {
    let a = arm("deep_seek:1", &BASELINE);
    let b = prompt_seam_arm("deep_seek:2", &CANDIDATE);
    assert_eq!(
        a.trials
            .iter()
            .map(|t| &t.harness_version_hash)
            .collect::<Vec<_>>(),
        b.trials
            .iter()
            .map(|t| &t.harness_version_hash)
            .collect::<Vec<_>>()
    );
    let experiment = experiment_compare(
        &a,
        &b,
        &declaration("deep_seek:1", "deep_seek:2"),
        DEFAULT_BOOTSTRAP_SEED,
    )
    .unwrap();
    let deltas: Vec<&str> = experiment
        .allowed_deltas
        .iter()
        .map(|d| d.field.as_str())
        .collect();
    assert_eq!(
        deltas,
        [
            "effective_inputs.prompt",
            "harness_build_digest",
            "config_digest",
            "observation_fingerprint",
            "sampling.profile",
            "profile.prompt_addendum_digest"
        ]
    );
    assert_eq!(
        experiment.allowed_deltas[5],
        Delta {
            field: "profile.prompt_addendum_digest".into(),
            baseline: "none".into(),
            candidate: ADDENDUM.into(),
        }
    );
    assert_eq!(
        experiment
            .candidate
            .profile
            .prompt_addendum_digest
            .as_deref(),
        Some(ADDENDUM)
    );
    assert!(
        serde_json::to_value(&experiment.baseline.profile)
            .unwrap()
            .get("prompt_addendum_digest")
            .is_none()
    );

    // Two arms with the same addendum report no addendum delta.
    let both = experiment_compare(
        &prompt_seam_arm("deep_seek:2", &BASELINE),
        &prompt_seam_arm("z_ai:1", &CANDIDATE),
        &declaration("deep_seek:2", "z_ai:1"),
        DEFAULT_BOOTSTRAP_SEED,
    )
    .unwrap();
    assert!(
        both.allowed_deltas
            .iter()
            .all(|d| d.field != "profile.prompt_addendum_digest")
    );
}

/// #5962 slice 4: evidence that drops, invents or alters the addendum digest no longer
/// reproduces the recorded prompt component and is refused; a task whose
/// `harness_version_hash` differs is still refused under a prompt-seam profile.
#[test]
fn addendum_evidence_that_does_not_reproduce_the_prompt_is_refused() {
    let a = arm("deep_seek:1", &BASELINE);
    let b = prompt_seam_arm("deep_seek:2", &CANDIDATE);
    let declared = declaration("deep_seek:1", "deep_seek:2");

    let dropped = changed(b.clone(), |r| {
        r.run.profile.as_mut().unwrap().prompt_addendum_digest = None;
    });
    let altered = changed(b.clone(), |r| {
        r.run.profile.as_mut().unwrap().prompt_addendum_digest = Some("c".repeat(64));
    });
    for candidate in [&dropped, &altered] {
        assert_eq!(
            fields(&refused(&a, candidate, &declared)),
            ["candidate.effective_inputs.prompt"]
        );
    }
    let invented = changed(a.clone(), |r| {
        r.run.profile.as_mut().unwrap().prompt_addendum_digest = Some(ADDENDUM.into());
    });
    assert_eq!(
        fields(&refused(&invented, &b, &declared)),
        ["baseline.effective_inputs.prompt"]
    );

    let other_text = changed(b, |r| {
        r.trials[0].harness_version_hash = "hvh-other-launch-text".into();
    });
    assert_eq!(
        fields(&refused(&a, &other_text, &declared)),
        ["harness_version_hash[t1]"]
    );
}
