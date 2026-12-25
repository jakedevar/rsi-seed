// #8678: one opening grammar for manager reports up, operator notices and review verdicts.
// Format: line 1 the result; line 2 `Operator: none` or `Operator: <what the operator must do>`.
// Format: then `Changed:`, `Watch:`, `Next:`, at most three `- ` items each; the rest goes under `Detail:`.

/// Format: the longest of the two opening lines, in characters.
pub const MANAGER_REPORT_MAX_OPENING_CHARS: usize = 160;

/// Format: `manager_report_opening_required: <problem>; fix: <shape>`.
pub const MANAGER_REPORT_OPENING_REQUIRED: &str = "manager_report_opening_required";

/// Format: `Operator: none`.
const OPERATOR_LABEL: &str = "Operator:";

/// Format: `Detail:` opens the folded part.
const DETAIL_LABEL: &str = "Detail:";

/// Format: the labels that may not stand in for the result on line 1.
const LABELS: [&str; 5] = [OPERATOR_LABEL, "Changed:", "Watch:", "Next:", DETAIL_LABEL];

/// Format: `Operator: log in` on line 2 gives `log in`; `Operator: none` or no such line gives nothing.
#[must_use]
pub fn operator_need(report: &str) -> Option<&str> {
    let need = report.lines().nth(1)?.strip_prefix(OPERATOR_LABEL)?.trim();
    (!need.is_empty() && !is_none(need)).then_some(need)
}

/// Format: `a\nb\nDetail:\nc` gives `("a\nb", Some("c"))`.
#[must_use]
pub fn split_detail(report: &str) -> (&str, Option<&str>) {
    let mut start = 0;
    for (index, line) in report.split_inclusive('\n').enumerate() {
        if index >= 2
            && let Some(first) = line.strip_prefix(DETAIL_LABEL)
        {
            let after = start + line.len() - first.len();
            let detail = report[after..].trim_start_matches([' ', '\r', '\n']);
            let detail = detail.trim_end();
            if detail.is_empty() {
                break;
            }
            return (report[..start].trim_end(), Some(detail));
        }
        start += line.len();
    }
    (report.trim_end(), None)
}

/// # Errors
/// [`MANAGER_REPORT_OPENING_REQUIRED`], followed by the problem and the fix.
pub fn check_report_opening(report: &str) -> Result<(), String> {
    let mut lines = report.lines().map(str::trim_end);
    let result = lines.next().unwrap_or_default();
    let operator = lines.next().unwrap_or_default();
    let too_long = |line: &str| line.chars().count() > MANAGER_REPORT_MAX_OPENING_CHARS;
    let problem = if result.trim().is_empty() {
        "line 1 is blank"
    } else if LABELS.iter().any(|label| result.starts_with(label)) {
        "line 1 is a section label, not the result"
    } else if too_long(result) {
        "line 1 is over 160 characters"
    } else if too_long(operator) {
        "line 2 is over 160 characters"
    } else {
        match operator.strip_prefix(OPERATOR_LABEL).map(str::trim) {
            None => "line 2 does not start with `Operator:`",
            Some("") => "line 2 does not say whether the operator is needed",
            Some(need) if starts_with_none(need) && !is_none(need) => {
                "line 2 adds words after `none`"
            }
            Some(_) => return Ok(()),
        }
    };
    Err(format!(
        "{MANAGER_REPORT_OPENING_REQUIRED}: {problem}; fix: line 1 the result, line 2 `Operator: none` or `Operator: <what the operator must do>`, then `Changed:`, `Watch:`, `Next:` (at most three `- ` items each), the rest under `Detail:`"
    ))
}

fn is_none(need: &str) -> bool {
    need.trim_end_matches('.').eq_ignore_ascii_case("none")
}

fn starts_with_none(need: &str) -> bool {
    let word_end = need
        .find(|c: char| !c.is_alphanumeric())
        .unwrap_or(need.len());
    need[..word_end].eq_ignore_ascii_case("none")
        && !need[word_end..]
            .trim_start()
            .starts_with(|c: char| c.is_alphanumeric())
}

#[cfg(test)]
mod tests {
    use super::*;

    const REPORT: &str = "Landed #12 on rolling.\nOperator: none\nChanged:\n- #12 reports open with the result\nWatch:\n- the next full QA\nNext:\n- start #13\nDetail:\nsha 0123456\nlog /tmp/gate.log\n";

    #[test]
    fn a_report_opens_with_the_result_and_the_operator_line_8678() {
        for report in [
            REPORT,
            "Landed #12.\nOperator: none.",
            "Blocked on the main push.\r\nOperator: authorize the main push for 0123456\r\n",
        ] {
            assert_eq!(check_report_opening(report), Ok(()), "{report:?}");
        }
        assert_eq!(
            check_report_opening(
                "Canary deploy blocked.\nOperator: none of the Codex profiles are logged in; run codex login"
            ),
            Ok(())
        );
        let long = "x".repeat(MANAGER_REPORT_MAX_OPENING_CHARS + 1);
        for (report, problem) in [
            ("Landed #12.".to_string(), "does not start with `Operator:`"),
            (
                "Landed #12.\n\nOperator: none".to_string(),
                "does not start with `Operator:`",
            ),
            ("\nOperator: none".to_string(), "line 1 is blank"),
            (
                "Operator: none\nOperator: none".to_string(),
                "section label",
            ),
            ("Landed #12.\nOperator:".to_string(), "does not say"),
            (
                "Landed #12.\nOperator: none, but log in".to_string(),
                "after `none`",
            ),
            (format!("{long}\nOperator: none"), "line 1 is over"),
            (format!("Landed.\nOperator: {long}"), "line 2 is over"),
        ] {
            let error = check_report_opening(&report).unwrap_err();
            assert!(
                error.starts_with(MANAGER_REPORT_OPENING_REQUIRED)
                    && error.contains(problem)
                    && error.contains("fix: "),
                "{report:?} -> {error}"
            );
        }
    }

    #[test]
    fn only_a_named_need_is_the_operators_8678() {
        assert_eq!(operator_need(REPORT), None);
        assert_eq!(
            operator_need("Blocked.\nOperator: log in to codex\nNext:\n- wait"),
            Some("log in to codex")
        );
        assert_eq!(operator_need("An older report."), None);
    }

    #[test]
    fn detail_folds_below_the_sections_8678() {
        let (head, detail) = split_detail(REPORT);
        assert!(head.ends_with("Next:\n- start #13"), "{head}");
        assert_eq!(detail, Some("sha 0123456\nlog /tmp/gate.log"));
        assert_eq!(
            split_detail("Done.\nOperator: none\nDetail: one line"),
            ("Done.\nOperator: none", Some("one line"))
        );
        assert_eq!(
            split_detail("An older report.\n"),
            ("An older report.", None)
        );
        assert_eq!(
            split_detail("Done.\nOperator: none\nDetail:\n"),
            ("Done.\nOperator: none\nDetail:", None)
        );
    }
}
