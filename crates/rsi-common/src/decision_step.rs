use crate::decision::{ChoiceQuestion, DecisionsRequest, DecisionsResponse, redact};
use crate::external_report::Redactions;
use crate::types::gate_path_node;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use uuid::Uuid;

// #7220: asked at the send boundary, so work cancelled after the call was built sends nothing.
pub type SendFence = Arc<dyn Fn() -> Pin<Box<dyn Future<Output = bool> + Send>> + Send + Sync>;

pub const DECISION_STEP_CATALOG_OP: &str = "decision";
const QUESTION: &str = "route";
const MIN_OPTIONS: usize = 2;
const MAX_OPTIONS: usize = 10;
const MAX_STATE_PATHS: usize = 8;
const NAME_CHARS: usize = 64;
const CRITERION_CHARS: usize = 500;
const INSTRUCTION_CHARS: usize = 1_000;
const STATE_VALUE_CHARS: usize = 4_000;

/// # Errors
/// A blank or oversize question or option, an option count or confidence out of range, or a bad state path.
pub fn validate_decision_step(
    question: &str,
    options: &BTreeMap<String, String>,
    state: &[String],
    min_confidence: f64,
) -> Result<BTreeSet<String>, String> {
    let fits = |text: &str, max: usize| !text.trim().is_empty() && text.chars().count() <= max;
    if !fits(question, INSTRUCTION_CHARS) {
        return Err(format!(
            "a decision question takes 1..={INSTRUCTION_CHARS} characters"
        ));
    }
    if !(MIN_OPTIONS..=MAX_OPTIONS).contains(&options.len()) {
        return Err(format!(
            "a decision takes {MIN_OPTIONS}..={MAX_OPTIONS} options"
        ));
    }
    // #7220: an option name is a segment of `nodes.<id>.probabilities.<name>`.
    let addressable = |name: &str| {
        name.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    };
    if options.iter().any(|(name, criterion)| {
        !fits(name, NAME_CHARS) || !addressable(name) || !fits(criterion, CRITERION_CHARS)
    }) {
        return Err(format!(
            "an option takes a name of 1..={NAME_CHARS} ASCII letters, digits, `_` or `-` and a criterion of 1..={CRITERION_CHARS} characters"
        ));
    }
    if !(0.0..=1.0).contains(&min_confidence) {
        return Err("min_confidence must be between 0 and 1".into());
    }
    if state.len() > MAX_STATE_PATHS {
        return Err(format!(
            "a decision reads at most {MAX_STATE_PATHS} state paths"
        ));
    }
    state
        .iter()
        .map(|path| gate_path_node(path).map(str::to_owned))
        .collect()
}

#[derive(Debug, Clone, PartialEq)]
pub struct DecisionStepCall {
    pub project_id: Option<Uuid>,
    pub call_key: String,
    pub question: String,
    pub options: BTreeMap<String, String>,
    pub issue: Option<String>,
    pub outputs: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DecisionStepAnswer {
    pub choice: String,
    pub confidence: f64,
    pub probabilities: BTreeMap<String, f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DecisionStepQuestion {
    pub request: DecisionsRequest,
    keys: BTreeMap<String, String>,
}

impl DecisionStepCall {
    // #7220: option and output keys are generated, so no author identifier is sent as a key.
    #[must_use]
    pub fn wire(&self, model: &str, redactions: &Redactions) -> DecisionStepQuestion {
        let bounded = |text: &str, max: usize| -> String {
            redact(text, redactions).chars().take(max).collect()
        };
        let mut keys = BTreeMap::new();
        let mut criteria = BTreeMap::new();
        for (index, (name, criterion)) in self.options.iter().enumerate() {
            let key = format!("k{:02}", index + 1);
            keys.insert(key.clone(), name.clone());
            criteria.insert(key, bounded(criterion, CRITERION_CHARS));
        }
        let issue = self.issue.iter().map(|value| ("issue".to_string(), value));
        let outputs = self
            .outputs
            .iter()
            .enumerate()
            .map(|(index, value)| (format!("output_{:02}", index + 1), value));
        let state: serde_json::Map<String, Value> = issue
            .chain(outputs)
            .map(|(key, value)| (key, json!(bounded(value, STATE_VALUE_CHARS))))
            .collect();
        DecisionStepQuestion {
            request: DecisionsRequest {
                model: model.to_string(),
                state: Value::Object(state),
                questions: BTreeMap::from([(
                    QUESTION.to_string(),
                    ChoiceQuestion {
                        kind: "choice".into(),
                        instructions: bounded(&self.question, INSTRUCTION_CHARS),
                        criteria,
                    },
                )]),
            },
            keys,
        }
    }
}

impl DecisionStepQuestion {
    /// # Errors
    /// The failure code of a missing, refused or malformed answer.
    pub fn answer(&self, response: &DecisionsResponse) -> Result<DecisionStepAnswer, &'static str> {
        let raw = response.answers.get(QUESTION).ok_or("no_answer")?;
        match raw.kind.as_str() {
            "choice" => {}
            "refusal" => return Err("refused"),
            _ => return Err("not_a_choice"),
        }
        let key = raw.choice.as_deref().ok_or("no_answer")?;
        let choice = self.keys.get(key).ok_or("unknown_option")?.clone();
        let unit = |value: &f64| (0.0..=1.0).contains(value);
        // #7220: a gate may read any option's probability, so a partial set is no answer.
        let probabilities = self
            .keys
            .iter()
            .map(|(key, name)| {
                let value = raw.probabilities.as_ref()?.get(key)?.as_f64()?;
                unit(&value).then(|| (name.clone(), value))
            })
            .collect::<Option<BTreeMap<String, f64>>>()
            .ok_or("incomplete_probabilities")?;
        let confidence = raw
            .confidence
            .or_else(|| probabilities.get(&choice).copied())
            .ok_or("no_confidence")?;
        if !unit(&confidence) {
            return Err("invalid_confidence");
        }
        Ok(DecisionStepAnswer {
            choice,
            confidence,
            probabilities,
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn call() -> DecisionStepCall {
        DecisionStepCall {
            project_id: Some(Uuid::nil()),
            call_key: "k".into(),
            question: "Which implementer fits?".into(),
            options: BTreeMap::from([
                ("large".into(), "Several crates change.".into()),
                ("small".into(), "One file changes.".into()),
            ]),
            issue: Some("word ".repeat(STATE_VALUE_CHARS)),
            outputs: vec!["complete".into(), "true".into()],
        }
    }

    fn response(answer: Value) -> DecisionsResponse {
        serde_json::from_value(json!({"answers": {"route": answer}})).unwrap()
    }

    #[test]
    fn an_answer_names_the_author_option_and_its_probabilities() {
        let question = call().wire("m", &Redactions::default());
        assert_eq!(
            question.request.state["issue"].as_str().unwrap().len(),
            STATE_VALUE_CHARS
        );
        assert_eq!(question.request.state["output_01"], "complete");
        assert_eq!(question.request.state["output_02"], "true");
        let answer = question
            .answer(&response(json!({
                "type": "choice", "choice": "k02", "probabilities": {"k01": 0.1, "k02": 0.9}
            })))
            .unwrap();
        assert_eq!(answer.choice, "small");
        assert_eq!(answer.confidence, 0.9);
        assert_eq!(
            answer.probabilities,
            BTreeMap::from([("large".into(), 0.1), ("small".into(), 0.9)])
        );
        for (bad, code) in [
            (json!({"type": "refusal"}), "refused"),
            (json!({"type": "choice", "choice": "k09"}), "unknown_option"),
            (
                json!({"type": "choice", "choice": "k01", "confidence": 0.9}),
                "incomplete_probabilities",
            ),
            (
                json!({"type": "choice", "choice": "k01", "probabilities": {"k01": 0.9}}),
                "incomplete_probabilities",
            ),
            (
                json!({"type": "choice", "choice": "k01", "probabilities": {"k01": 0.9, "k02": "x"}}),
                "incomplete_probabilities",
            ),
            (
                json!({"type": "choice", "choice": "k01", "confidence": 1.5,
                       "probabilities": {"k01": 0.9, "k02": 0.1}}),
                "invalid_confidence",
            ),
        ] {
            assert_eq!(question.answer(&response(bad)), Err(code));
        }
    }

    #[test]
    fn the_step_shape_is_bounded() {
        let options = call().options;
        let read = vec!["nodes.plan.handoff.status".to_string()];
        assert_eq!(
            validate_decision_step("q", &options, &read, 0.5),
            Ok(BTreeSet::from(["plan".to_string()]))
        );
        let one = BTreeMap::from([("only".to_string(), "c".to_string())]);
        assert!(validate_decision_step("q", &one, &[], 0.5).is_err());
        let mut dotted = options.clone();
        dotted.insert("a.b".to_string(), "c".to_string());
        assert!(validate_decision_step("q", &dotted, &[], 0.5).is_err());
        assert!(validate_decision_step(" ", &options, &[], 0.5).is_err());
        assert!(validate_decision_step("q", &options, &[], 1.1).is_err());
        assert!(validate_decision_step("q", &options, &["issue".into()], 0.5).is_err());
    }
}
