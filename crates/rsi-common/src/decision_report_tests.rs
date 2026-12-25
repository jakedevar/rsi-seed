use super::*;
use chrono::TimeZone;

fn at(minute: i64) -> DateTime<Utc> {
    Utc.timestamp_opt(1_800_000_000 + minute * 60, 0)
        .single()
        .unwrap()
}

fn filed(n: i64, choice: Option<i64>, confidence: f64, note: Option<&str>) -> DecisionRecord {
    DecisionRecord {
        id: Uuid::from_u128(n as u128),
        created_at: at(n),
        mode: DecisionMode::Shadow,
        holdout: false,
        action: DecisionAction::Filed,
        action_issue: Some(1_000 + n),
        model: Some("m".into()),
        endpoint: Some(crate::decision::OPENROUTER_DECISIONS_URL.into()),
        candidates: vec![7, 8],
        answer: Some(DuplicateAnswer { choice, confidence }),
        failure: None,
        outcome: Some(
            if note.is_some() {
                "Cancelled"
            } else {
                "Closed"
            }
            .into(),
        ),
        outcome_note: note.map(str::to_string),
    }
}

#[test]
fn a_closing_note_names_the_duplicate_target_or_stays_unlabelled() {
    assert_eq!(duplicate_target("Duplicate of #42"), Some(Some(42)));
    assert_eq!(duplicate_target("merged into #7; see #9"), Some(Some(7)));
    assert_eq!(duplicate_target("Covered by #12"), Some(Some(12)));
    assert_eq!(duplicate_target("moot: the code is gone"), Some(None));
    assert_eq!(duplicate_target("landed in abc123 (#5)"), Some(None));
    assert_eq!(duplicate_target("covered by abc123"), None);
}

#[test]
fn truth_comes_from_the_rule_or_the_later_outcome() {
    assert_eq!(
        filed(1, None, 0.9, Some("duplicate of #7")).truth(),
        Some(Some(7))
    );
    assert_eq!(filed(1, None, 0.9, None).truth(), Some(None));
    let open = DecisionRecord {
        outcome: Some("Open".into()),
        ..filed(1, None, 0.9, None)
    };
    assert_eq!(open.truth(), None);
    let rule = DecisionRecord {
        action: DecisionAction::EvidenceAdded,
        action_issue: Some(8),
        outcome: None,
        ..filed(1, None, 0.9, None)
    };
    assert_eq!(rule.truth(), Some(Some(8)));
    let applied = DecisionRecord {
        action: DecisionAction::ModelAttached,
        ..rule
    };
    assert_eq!(applied.truth(), None, "the model never labels itself");
}

fn drifting_records() -> Vec<DecisionRecord> {
    (0..80)
        .map(|n| {
            let confident = n % 4 != 3;
            let right = confident && (n < 40 || n % 2 == 0);
            let target = if right { 7 } else { 8 };
            filed(
                n,
                Some(7),
                if confident { 0.92 } else { 0.55 },
                Some(&format!("duplicate of #{target}")),
            )
        })
        .collect()
}

#[test]
fn the_report_fits_on_earlier_rows_and_measures_on_later_ones() {
    let report = DecisionReportV1::build("logged", &drifting_records(), Some(at(40)));
    assert_eq!((report.split.fit_rows, report.split.test_rows), (40, 40));
    assert_eq!(report.split.fitted_threshold, Some(0.92));
    let test = report.split.test.as_ref().unwrap();
    assert_eq!(test.proposed, 30);
    assert!(test.precision.unwrap() < PRECISION_TARGET);
    assert_eq!(report.labelled, 80);
    assert_eq!(report.duplicates, 80);
    assert_eq!(report.retrieved, 80);
    assert_eq!(report.base_rate_accuracy, Some(0.0));
    let top = report
        .reliability
        .iter()
        .find(|row| row.from == 0.9)
        .unwrap();
    assert_eq!(top.answered, 60);
    let doubtful = report
        .reliability
        .iter()
        .find(|row| row.from == 0.5)
        .unwrap();
    assert_eq!((doubtful.answered, doubtful.correct), (20, 0));
    let markdown = report.markdown();
    assert!(markdown.contains("## Reliability"), "{markdown}");
    assert!(markdown.contains("| 0.90-0.95 | 60 |"), "{markdown}");
}

#[test]
fn act_stays_closed_until_shadow_is_long_enough_and_precise() {
    let chosen = |setting: &str| {
        let url = crate::decision::OPENROUTER_DECISIONS_URL;
        DuplicatePolicy::parse(&format!("{setting} endpoint={url}")).unwrap()
    };
    let policy = chosen("act model=m act=0.9");
    let right: Vec<DecisionRecord> = (0..SHADOW_MINIMUM as i64)
        .map(|n| filed(n, Some(7), 0.95, Some("duplicate of #7")))
        .collect();
    assert_eq!(act_gate(&right, &policy), Ok(()));
    assert_eq!(act_gate(&right[1..], &policy), Err("shadow_incomplete"));
    let unfitted = chosen("act model=m");
    assert_eq!(act_gate(&right, &unfitted), Err("no_act_threshold"));
    let other = chosen("act model=other act=0.9");
    assert_eq!(
        act_gate(&right, &other),
        Err("shadow_incomplete"),
        "another model's shadow proves nothing"
    );
    let mut drifted = right.clone();
    drifted.extend((0..20).map(|n| filed(200 + n, Some(7), 0.95, None)));
    assert_eq!(act_gate(&drifted, &policy), Err("precision_unproven"));
}

#[test]
fn the_remap_comparison_pairs_the_same_rows() {
    let original: Vec<DecisionRecord> = (0..10)
        .map(|n| filed(n, Some(7), 0.9, Some("duplicate of #7")))
        .collect();
    let mut remapped = original.clone();
    remapped[0].answer = Some(DuplicateAnswer {
        choice: None,
        confidence: 0.9,
    });
    remapped[9].answer = None;
    let comparison = compare_remap(&original, &remapped, None);
    assert_eq!((comparison.compared, comparison.same_choice), (9, 8));
    let delta = comparison.accuracy_delta_points.unwrap();
    assert!((delta + 100.0 / 9.0).abs() < 1e-9, "{delta}");
}
