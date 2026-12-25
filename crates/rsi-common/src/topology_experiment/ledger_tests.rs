use super::*;

fn arm(name: &str, role: ArmRoleV1) -> ExperimentArmV1 {
    ExperimentArmV1 {
        arm: name.into(),
        role,
        digest: Some(format!("sha256:{name}")),
        weight_bp: 5000,
    }
}

fn row(arm: &str, cost: Option<f64>, clean: bool, runs: u32) -> ExperimentLedgerRowV1 {
    ExperimentLedgerRowV1 {
        execution_id: Uuid::new_v4(),
        issue_number: 1,
        arm: arm.into(),
        role: if arm == "control" {
            ArmRoleV1::Control
        } else {
            ArmRoleV1::Variant
        },
        status: "succeeded".into(),
        settled: true,
        assigned_at: "2026-11-19T00:00:00.000000000Z".into(),
        node_active_secs: 600,
        build_wait_secs: 0,
        on_call_wait_secs: 0,
        on_call_questions: 0,
        queue_wait_secs: Some(300),
        gate_wall_secs: Some(900),
        gate_entries: 1,
        published: clean,
        landed_sha: None,
        model_cost_usd: cost,
        cost_source: cost.map(|_| CostSourceV1::Sessions),
        scoped_test_runs: runs,
        scoped_test_red_runs: 0,
        scoped_test_secs: 0,
        refusals: Vec::new(),
        repair_attempted: false,
        review_route: false,
        clean_landing: Some(clean),
        unavailable: Vec::new(),
    }
}

fn rows(arm: &str, n: usize, clean: usize, cost: f64, runs: u32) -> Vec<ExperimentLedgerRowV1> {
    (0..n)
        .map(|i| row(arm, Some(cost), i < clean, runs))
        .collect()
}

/// Fixed inputs give fixed numbers: geometric mean, cost ratio, the envelope
/// table of report section 7.4 and the posterior at known points.
#[test]
fn rules_golden_numbers() {
    let mean = geometric_mean(&[1.0, 4.0]).unwrap();
    assert!((mean - 2.0).abs() < 1e-12, "{mean}");
    assert!((geometric_mean(&[0.0, 1.0]).unwrap() - 0.1).abs() < 1e-12);
    assert_eq!(geometric_mean(&[]), None);
    assert_eq!(median(vec![5, 1, 3]), Some(3));
    assert_eq!(median(vec![4, 1, 3, 2]), Some(2));

    assert_eq!(envelope_for(19), None);
    assert_eq!(envelope_for(20).unwrap().cost_ratio_low, 0.53);
    assert_eq!(envelope_for(39).unwrap().clean_points, 15);
    assert_eq!(envelope_for(40).unwrap().cost_ratio_high, 1.59);
    assert_eq!(envelope_for(79).unwrap().scoped_test_runs_delta, 0.53);
    assert_eq!(envelope_for(200).unwrap().per_arm, 80);

    // Identical counts with no margin: the arm is at least as clean half the
    // time (plus half the grid's tie mass).
    let even = p_clean_at_least(10, 20, 10, 20, 0.0);
    assert!((even - 0.5).abs() < 0.02, "{even}");
    // A far cleaner arm is non-inferior almost surely; a far dirtier one is
    // inferior by 0.15 almost surely.
    assert!(p_clean_at_least(18, 20, 10, 20, 0.10) > 0.99);
    assert!(1.0 - p_clean_at_least(5, 20, 18, 20, 0.15) > 0.95);
    // The margin only ever helps the arm.
    assert!(p_clean_at_least(10, 20, 12, 20, 0.10) > p_clean_at_least(10, 20, 12, 20, 0.0));

    let arms = [
        arm("control", ArmRoleV1::Control),
        arm("medium", ArmRoleV1::Variant),
    ];
    let mut all = rows("control", 40, 30, 2.0, 2);
    all.extend(rows("medium", 40, 32, 1.0, 2));
    let summary = summarize(ExperimentKindV1::Ab, &arms, &all);
    let control = &summary[0];
    assert_eq!(control.role, ArmRoleV1::Control);
    assert_eq!(control.cost_ratio, None, "the control has no comparison");
    assert_eq!(control.settled, 40);
    let medium = &summary[1];
    assert!((medium.cost_ratio.unwrap() - 0.5).abs() < 1e-12);
    assert_eq!(medium.clean_landings, 32);
    assert!((medium.clean_rate.unwrap() - 0.8).abs() < 1e-12);
    assert_eq!(medium.scoped_test_runs_delta, Some(0.0));
    assert_eq!(medium.envelope.unwrap().per_arm, 40);
    assert_eq!(medium.median_queue_wait_secs, Some(300));
    assert_eq!(medium.promote_rules_met, Some(true));
    assert_eq!(medium.stop_rule_met, Some(false));
    assert_eq!(
        medium.inside_envelope, None,
        "the envelope verdict is A/A only"
    );
}

/// A/A: a twin inside the n=20 envelope passes; one whose cost ratio is
/// outside it fails, and fewer than 20 per arm gives no verdict.
#[test]
fn aa_envelope_verdicts() {
    let arms = [
        arm("control", ArmRoleV1::Control),
        arm("twin", ArmRoleV1::Variant),
    ];
    let mut inside = rows("control", 20, 12, 2.0, 1);
    inside.extend(rows("twin", 20, 11, 2.4, 1));
    let summary = summarize(ExperimentKindV1::Aa, &arms, &inside);
    assert_eq!(summary[1].inside_envelope, Some(true));
    assert_eq!(summary[1].promote_rules_met, None);

    let mut costly = rows("control", 20, 12, 1.0, 1);
    costly.extend(rows("twin", 20, 12, 2.5, 1));
    assert_eq!(
        summarize(ExperimentKindV1::Aa, &arms, &costly)[1].inside_envelope,
        Some(false)
    );

    let mut short = rows("control", 19, 12, 1.0, 1);
    short.extend(rows("twin", 20, 12, 1.0, 1));
    assert_eq!(
        summarize(ExperimentKindV1::Aa, &arms, &short)[1].inside_envelope,
        None
    );
}

/// Unsettled executions and missing costs never count as zero: they are left
/// out of the comparison, and an arm with no costed row has no mean.
#[test]
fn unsettled_or_uncosted_rows_are_left_out_not_zero() {
    let arms = [
        arm("control", ArmRoleV1::Control),
        arm("twin", ArmRoleV1::Variant),
    ];
    let mut all = vec![row("control", Some(2.0), true, 1)];
    let mut running = row("twin", Some(0.0), false, 9);
    running.settled = false;
    running.clean_landing = None;
    all.push(running);
    all.push(row("twin", None, true, 1));
    let summary = summarize(ExperimentKindV1::Ab, &arms, &all);
    let twin = &summary[1];
    assert_eq!(twin.enrolled, 2);
    assert_eq!(twin.settled, 1);
    assert_eq!(twin.cost_n, 0);
    assert_eq!(twin.geo_mean_cost_usd, None);
    assert_eq!(twin.cost_ratio, None);
    assert_eq!(twin.scoped_test_runs_per_execution, Some(1.0));
    assert_eq!(twin.promote_rules_met, None, "below n=40 nothing is judged");
}

/// Rule 5: a clearly dirtier arm meets the stop rule once 15 have settled.
#[test]
fn stop_rule_needs_fifteen_settled() {
    let arms = [
        arm("control", ArmRoleV1::Control),
        arm("bad", ArmRoleV1::Variant),
    ];
    let mut all = rows("control", 15, 14, 1.0, 1);
    all.extend(rows("bad", 15, 3, 1.0, 1));
    assert_eq!(
        summarize(ExperimentKindV1::Ab, &arms, &all)[1].stop_rule_met,
        Some(true)
    );
    let mut early = rows("control", 15, 14, 1.0, 1);
    early.extend(rows("bad", 14, 3, 1.0, 1));
    assert_eq!(
        summarize(ExperimentKindV1::Ab, &arms, &early)[1].stop_rule_met,
        None
    );
}

#[test]
fn ledger_wire_shapes_are_stable() {
    let request: TopologyExperimentLedgerRequestV1 =
        serde_json::from_str(r#"{"experiment_id":"00000000-0000-4000-8000-000000000001"}"#)
            .unwrap();
    assert_eq!(request.fields, LedgerFieldsV1::Summary);
    assert!(
        serde_json::from_str::<TopologyExperimentLedgerRequestV1>(
            r#"{"experiment_id":"00000000-0000-4000-8000-000000000001","fields":"all"}"#
        )
        .is_err()
    );
    assert_eq!(
        serde_json::to_value(CostSourceV1::Invocations).unwrap(),
        "invocations"
    );
}
