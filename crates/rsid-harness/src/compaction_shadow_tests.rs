//! #7521: the shadow decision model's grouping, scoring and pre-registered verdicts.

use super::*;
use crate::types::ToolCall;

fn calling(id: &str, name: &str, text: &str) -> ChatMessage {
    let mut message = ChatMessage::assistant(text);
    message.tool_calls = vec![ToolCall {
        id: id.into(),
        name: name.into(),
        arguments: "{}".into(),
        hosted: false,
        hosted_result: None,
    }];
    message
}

fn dropped() -> Vec<ChatMessage> {
    vec![
        ChatMessage::user("fix the port"),
        calling("c1", "grep", "looking"),
        ChatMessage::tool_result("c1", "src/net.rs:12: const PORT: u16 = 4417;"),
        ChatMessage::assistant("The port is 4417."),
        ChatMessage::user("now the timeout"),
        calling("c2", "read_file", ""),
        ChatMessage::tool_result("c2", "fn timeout() {}"),
        ChatMessage::assistant("done"),
        ChatMessage::assistant("one more thing"),
    ]
}

fn sized(index: usize, tokens: u64, offset: usize, count: usize) -> Exchange {
    Exchange {
        index,
        tokens,
        event_offset: offset,
        event_count: count,
        keys: Vec::new(),
        preview: String::new(),
    }
}

fn set(items: &[usize]) -> BTreeSet<usize> {
    items.iter().copied().collect()
}

#[test]
fn exchanges_group_a_user_turn_with_its_calls_results_and_answer() {
    let groups = exchanges(&dropped());
    let spans: Vec<(usize, usize)> = groups
        .iter()
        .map(|group| (group.event_offset, group.event_count))
        .collect();
    assert_eq!(spans, vec![(0, 4), (4, 4), (8, 1)]);
    assert_eq!(groups[0].preview, "fix the port");
    assert_eq!(groups[1].keys.len(), 4);
    assert!(groups.iter().all(|group| group.tokens > 0));
}

#[test]
fn keep_newest_never_keeps_fewer_tokens_than_the_proposal() {
    let groups = vec![sized(0, 100, 0, 1), sized(1, 50, 1, 1), sized(2, 30, 2, 1)];
    assert_eq!(keep_newest(&groups, 60), set(&[1, 2]));
    assert_eq!(keep_newest(&groups, 30), set(&[2]));
    assert_eq!(keep_newest(&groups, 0), set(&[]));
    assert_eq!(keep_newest(&groups, 1_000), set(&[0, 1, 2]));
}

#[test]
fn proposal_parses_from_fenced_json_and_rejects_bad_indexes_and_grades() {
    let fenced =
        "```json\n{\"keep\":[0,2],\"recap_grade\":{\"score\":4,\"missing\":[\"port\"]}}\n```";
    let proposal = parse_proposal(fenced, 3).expect("parsed");
    assert_eq!(proposal.keep, set(&[0, 2]));
    assert_eq!(
        proposal.recap_grade,
        Some(RecapGrade {
            score: 4,
            missing: vec!["port".into()]
        })
    );
    assert_eq!(
        parse_proposal("{\"keep\":[3]}", 3),
        Err(ProposalError::ExchangeOutOfRange(3))
    );
    assert_eq!(
        parse_proposal("{\"keep\":[],\"recap_grade\":{\"score\":9}}", 3),
        Err(ProposalError::GradeOutOfRange(9))
    );
    assert_eq!(
        parse_proposal("no json here", 3),
        Err(ProposalError::NoJson)
    );
    assert!(matches!(
        parse_proposal("{\"keep\":\"all\"}", 3),
        Err(ProposalError::Malformed(_))
    ));
}

#[test]
fn needed_exchanges_map_recalled_event_numbers_through_the_archive_span() {
    let groups = exchanges(&dropped());
    assert_eq!(needed_exchanges(&groups, 11, &[12]), set(&[0]));
    assert_eq!(needed_exchanges(&groups, 11, &[15, 19]), set(&[1, 2]));
    assert_eq!(needed_exchanges(&groups, 11, &[10, 20]), set(&[]));
}

#[test]
fn a_boundary_the_session_never_looked_back_at_is_not_scored() {
    let groups = exchanges(&dropped());
    let proposal = ShadowProposal {
        keep: set(&[0]),
        recap_grade: None,
    };
    assert_eq!(score_boundary(&groups, &proposal, 1, &[]), None);
}

#[test]
fn shadow_scores_against_the_newest_rule_at_the_same_size() {
    let groups = vec![sized(0, 40, 0, 2), sized(1, 40, 2, 2), sized(2, 40, 4, 2)];
    let proposal = ShadowProposal {
        keep: set(&[0]),
        recap_grade: Some(RecapGrade {
            score: 3,
            missing: Vec::new(),
        }),
    };
    let score = score_boundary(&groups, &proposal, 1, &[2]).expect("scored");
    assert_eq!(score.shadow_coverage, 1.0);
    assert_eq!(score.newest_coverage, 0.0);
    assert_eq!(score.shadow_tokens, 40);
    assert_eq!(score.newest_tokens, 40);
    assert_eq!(score.recap_grade, Some(3));
    assert_eq!(score.later_recalls, 1);
}

fn scores(shadow: f64, newest: f64, count: usize) -> Vec<BoundaryScore> {
    (0..count)
        .map(|_| BoundaryScore {
            shadow_coverage: shadow,
            newest_coverage: newest,
            shadow_tokens: 10,
            newest_tokens: 10,
            needed: 1,
            later_recalls: 1,
            recap_grade: Some(4),
        })
        .collect()
}

#[test]
fn the_margin_and_floor_are_fixed_in_advance() {
    assert_eq!(ACTING_MARGIN, 0.10);
    assert_eq!(CONTROL_TOOL_MARGIN, 0.10);
    assert_eq!(MIN_SCORED_BOUNDARIES, 30);
}

#[test]
fn verdict_waits_for_enough_scored_boundaries() {
    let report = shadow_report(40, &scores(1.0, 0.0, 29));
    assert_eq!(
        report.paired.verdict,
        Verdict::InsufficientData { have: 29, need: 30 }
    );
    let empty = shadow_report(0, &[]);
    assert_eq!(
        empty.paired.verdict,
        Verdict::InsufficientData { have: 0, need: 30 }
    );
}

#[test]
fn acting_version_is_proposed_only_past_the_margin() {
    let mut clear = scores(1.0, 0.5, 30);
    assert_eq!(
        shadow_report(30, &clear).paired.verdict,
        Verdict::ProposeActing
    );
    clear = scores(0.55, 0.5, 30);
    assert_eq!(
        shadow_report(30, &clear).paired.verdict,
        Verdict::KeepTheRule
    );
    let losing = scores(0.2, 0.9, 30);
    assert_eq!(
        shadow_report(30, &losing).paired.verdict,
        Verdict::KeepTheRule
    );
}

#[test]
fn a_noisy_gain_above_the_margin_still_keeps_the_rule() {
    let mut noisy = scores(1.0, 0.0, 18);
    noisy.extend(scores(0.0, 1.0, 12));
    let report = shadow_report(30, &noisy);
    assert!(report.paired.mean_difference >= ACTING_MARGIN);
    assert_eq!(report.paired.verdict, Verdict::KeepTheRule);
}

#[test]
fn report_names_the_verdict_and_both_coverages() {
    let report = shadow_report(31, &scores(1.0, 0.5, 30));
    let text = render_shadow_report(&report);
    assert!(text.contains("Boundaries observed: 31"));
    assert!(text.contains("shadow: 1.00"));
    assert!(text.contains("of the same size: 0.50"));
    assert!(text.contains("Verdict: propose an acting version"));
}

#[test]
fn recap_grades_split_by_whether_the_session_looked_back() {
    let mut mixed = scores(1.0, 0.0, 1);
    mixed[0].later_recalls = 0;
    mixed[0].recap_grade = Some(5);
    mixed.extend(scores(1.0, 0.0, 1));
    let report = shadow_report(2, &mixed);
    assert_eq!(report.mean_grade_without_recalls, Some(5.0));
    assert_eq!(report.mean_grade_with_recalls, Some(4.0));
}

const CATALOG: &[&str] = &[
    "rsi_control_get_issue",
    "rsi_control_update_issue",
    "rsi_control_submit_job",
    "rsi_control_list_issues",
];

#[test]
fn tool_prediction_keeps_only_catalog_names_once() {
    let text = "{\"tools\":[\"rsi_control_get_issue\",\"made_up\",\"rsi_control_get_issue\",\"rsi_control_list_issues\"]}";
    assert_eq!(
        parse_tool_prediction(text, CATALOG).expect("parsed"),
        vec!["rsi_control_get_issue", "rsi_control_list_issues"]
    );
    assert_eq!(
        parse_tool_prediction("none", CATALOG),
        Err(ProposalError::NoJson)
    );
    assert!(control_tool_prompt("fix the bug", CATALOG).contains("Brief:\nfix the bug"));
}

#[test]
fn hot_baseline_is_the_hot_set_cut_to_the_prediction_size() {
    assert_eq!(hot_baseline(2).len(), 2);
    assert_eq!(hot_baseline(2)[0], HOT_CONTROL_TOOLS[0]);
    assert_eq!(
        hot_baseline(1_000).len(),
        HOT_CONTROL_TOOLS.len() + MANAGER_HOT_CONTROL_TOOLS.len()
    );
}

fn case(predicted: &[&str], used: &[&str]) -> ControlToolCase {
    ControlToolCase {
        predicted: predicted.iter().map(ToString::to_string).collect(),
        used: used.iter().map(ToString::to_string).collect(),
    }
}

#[test]
fn control_tool_study_beats_the_hot_set_only_on_tools_it_would_miss() {
    let cases: Vec<ControlToolCase> = (0..30)
        .map(|_| case(&["rsi_control_list_issues"], &["rsi_control_list_issues"]))
        .collect();
    let report = control_tool_study(&cases);
    assert_eq!(report.mean_model_recall, 1.0);
    assert_eq!(report.mean_baseline_recall, 0.0);
    assert_eq!(report.paired.verdict, Verdict::ProposeActing);
    assert!(render_control_tool_report(&report).contains("Verdict: propose an acting version"));
}

#[test]
fn control_tool_study_skips_sessions_that_called_nothing() {
    let report = control_tool_study(&[case(&["rsi_control_get_issue"], &[])]);
    assert_eq!(report.cases, 1);
    assert_eq!(report.paired.count, 0);
    assert_eq!(
        report.paired.verdict,
        Verdict::InsufficientData { have: 0, need: 30 }
    );
}
