use crate::external_report::{Redactions, scrub_report};
use crate::issue_related::{POSSIBLY_RELATED_MAX_ROWS, PossiblyRelatedIssueV1};
use crate::types::{Issue, NewIssue};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

pub const DUPLICATE_ISSUE_FIELD: &str = "decision_duplicate_issue";
pub const DUPLICATE_ISSUE_KIND: &str = "issue_duplicate_at_filing";
pub const OPENROUTER_DECISIONS_URL: &str = "https://openrouter.ai/api/alpha/decisions";
pub const MAX_CANDIDATES: usize = 10;
pub const HOLDOUT_PERCENT: u64 = 5;

const TITLE_CHARS: usize = 300;
const BODY_CHARS: usize = 3_000;
const EXCERPT_CHARS: usize = 500;
const MAX_LABELS: usize = 12;
const LABEL_CHARS: usize = 64;
const MODEL_ID_MAX: usize = 128;
const QUESTION: &str = "duplicate";
const NONE_CRITERION: &str = "No listed Issue reports the same underlying problem.";
const INSTRUCTIONS: &str = "Which option reports the same underlying problem as new_report, so \
                            that one fix would resolve both? Sharing a component or a topic is \
                            not enough.";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionMode {
    #[default]
    Off,
    Shadow,
    Act,
}

impl DecisionMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Shadow => "shadow",
            Self::Act => "act",
        }
    }

    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        [Self::Off, Self::Shadow, Self::Act]
            .into_iter()
            .find(|mode| mode.as_str() == value)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum DecisionEndpoint {
    // #8835: no silent destination; Issue text leaves the daemon only for an endpoint the operator named.
    #[default]
    Unset,
    OpenRouter,
    Local(String),
}

impl DecisionEndpoint {
    #[must_use]
    pub fn url(&self) -> &str {
        match self {
            Self::Unset => "",
            Self::OpenRouter => OPENROUTER_DECISIONS_URL,
            Self::Local(url) => url,
        }
    }

    /// # Errors
    /// Anything but the OpenRouter URL or a loopback http(s) URL without credentials or a query.
    pub fn parse(value: &str) -> Result<Self, String> {
        if value == OPENROUTER_DECISIONS_URL {
            return Ok(Self::OpenRouter);
        }
        let refusal = || {
            format!(
                "endpoint must be a loopback http(s) URL without credentials or a query, or \
                 {OPENROUTER_DECISIONS_URL}"
            )
        };
        let url = url::Url::parse(value).map_err(|_| refusal())?;
        let loopback = match url.host() {
            Some(url::Host::Domain(host)) => host == "localhost",
            Some(url::Host::Ipv4(address)) => address.is_loopback(),
            Some(url::Host::Ipv6(address)) => address.is_loopback(),
            None => false,
        };
        if !matches!(url.scheme(), "http" | "https")
            || !loopback
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(refusal());
        }
        Ok(Self::Local(url.to_string()))
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct DuplicatePolicy {
    pub mode: DecisionMode,
    pub model: Option<String>,
    pub endpoint: DecisionEndpoint,
    pub act: Option<f64>,
    pub related: Option<f64>,
    pub topology: bool,
}

impl DuplicatePolicy {
    /// Format: `shadow model=typesafe/jev-1.14 act=0.95 related=0.6 topology=on endpoint=http://127.0.0.1:8080/decisions`
    ///
    /// # Errors
    /// An unknown or repeated key, a bad value, `shadow`, `act` or `topology=on` without a model, or `related` above `act`.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let mut policy = Self::default();
        let mut seen = BTreeSet::new();
        for (key, value) in settings(raw) {
            if !seen.insert(key) {
                return Err(format!("`{key}` is set twice"));
            }
            match key {
                "mode" => {
                    policy.mode = DecisionMode::parse(value)
                        .ok_or_else(|| format!("`{value}` is not off, shadow or act"))?;
                }
                "model" => policy.model = Some(model_id(value)?),
                "endpoint" => policy.endpoint = DecisionEndpoint::parse(value)?,
                "act" => policy.act = Some(threshold(key, value)?),
                "related" => policy.related = Some(threshold(key, value)?),
                "topology" => {
                    policy.topology = match value {
                        "on" => true,
                        "off" => false,
                        _ => return Err(format!("topology=`{value}` is not on or off")),
                    };
                }
                _ => {
                    return Err(format!(
                        "unknown key `{key}`; expected mode, model, endpoint, act, related or topology"
                    ));
                }
            }
        }
        if policy.mode != DecisionMode::Off && policy.model.is_none() {
            return Err("shadow and act need model=<id>".into());
        }
        if policy.topology && policy.model.is_none() {
            return Err("topology=on needs model=<id>".into());
        }
        if let (Some(act), Some(related)) = (policy.act, policy.related)
            && related > act
        {
            return Err("related must not be above act".into());
        }
        Ok(policy)
    }

    #[must_use]
    pub fn names_endpoint(raw: &str) -> bool {
        settings(raw).any(|(key, _)| key == "endpoint")
    }

    #[must_use]
    pub fn render(&self) -> String {
        if *self == Self::default() {
            return String::new();
        }
        let mut parts = vec![self.mode.as_str().to_string()];
        if let Some(model) = &self.model {
            parts.push(format!("model={model}"));
        }
        if let Some(act) = self.act {
            parts.push(format!("act={act}"));
        }
        if let Some(related) = self.related {
            parts.push(format!("related={related}"));
        }
        if self.topology {
            parts.push("topology=on".into());
        }
        if self.endpoint != DecisionEndpoint::Unset {
            parts.push(format!("endpoint={}", self.endpoint.url()));
        }
        parts.join(" ")
    }

    #[must_use]
    pub fn band(&self, answer: &DuplicateAnswer) -> DecisionBand {
        let reaches = |line: Option<f64>| line.is_some_and(|line| answer.confidence >= line);
        match answer.choice {
            Some(_) if reaches(self.act) => DecisionBand::Attach,
            Some(_) if reaches(self.related) => DecisionBand::Related,
            _ => DecisionBand::File,
        }
    }

    // #8016: a request goes out, and its answer counts, only while the setting still names its route.
    #[must_use]
    pub fn route_holds(&self, current: &Self, acting: bool) -> bool {
        let mode =
            current.mode == DecisionMode::Act || (!acting && current.mode != DecisionMode::Off);
        mode && current.endpoint == self.endpoint && current.model == self.model
    }
}

pub fn put_first_related(related: &mut Vec<PossiblyRelatedIssueV1>, issue: Issue, filed: &Issue) {
    let mut shared_labels: Vec<String> = issue
        .labels
        .iter()
        .filter(|label| filed.labels.contains(label))
        .cloned()
        .collect();
    shared_labels.sort();
    let shared_tokens = title_tokens(&issue.title)
        .intersection(&title_tokens(&filed.title))
        .cloned()
        .collect();
    related.retain(|row| row.display_number != issue.display_number);
    related.insert(
        0,
        PossiblyRelatedIssueV1 {
            display_number: issue.display_number,
            title: issue.title,
            status: issue.status,
            labels: issue.labels,
            created_at: issue.created_at,
            shared_labels,
            shared_tokens,
        },
    );
    related.truncate(POSSIBLY_RELATED_MAX_ROWS);
}

fn settings(raw: &str) -> impl Iterator<Item = (&str, &str)> {
    raw.split([',', ' ', '\t', '\n'])
        .filter(|token| !token.is_empty())
        .map(|token| token.split_once('=').unwrap_or(("mode", token)))
}

fn model_id(value: &str) -> Result<String, String> {
    let shaped = !value.is_empty()
        && value.len() <= MODEL_ID_MAX
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:/~@-".contains(&b));
    shaped
        .then(|| value.to_string())
        .ok_or_else(|| format!("`{value}` is not a model id"))
}

fn threshold(key: &str, value: &str) -> Result<f64, String> {
    value
        .parse::<f64>()
        .ok()
        .filter(|number| *number > 0.0 && *number <= 1.0)
        .ok_or_else(|| format!("`{key}` must be a confidence above 0 and at most 1"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionBand {
    Attach,
    Related,
    File,
}

// #7218: the Issue an acting answer chose, and whether the write used it.
#[derive(Debug, Clone, Copy)]
pub struct DecisionAttach {
    pub number: i64,
    pub applied: bool,
}

impl DecisionAttach {
    // #7218: a model never absorbs a stop-the-line, operator, P1 or failure-signature report.
    #[must_use]
    pub fn permits(&self, new: &NewIssue, distinct_from: &[u32]) -> bool {
        new.priority != Some(1)
            && !new
                .labels
                .iter()
                .any(|label| label == "andon" || label == "operator-request")
            && !new.body.contains(crate::failure_signature::FENCE_INFO)
            && !distinct_from
                .iter()
                .any(|number| i64::from(*number) == self.number)
    }
}

// #7218: removes session tokens, credential shapes, personal data and the operator's literals.
#[must_use]
pub fn redact(text: &str, redactions: &Redactions) -> String {
    let text = crate::session_token_redaction::redact_session_tokens(text);
    let text = crate::credential_file_guard::redact_registry_credentials(&text);
    let text = crate::credential_redaction::redact_aws_credentials(&text);
    let text = crate::daemon_handoff::redact_multiline_secret_spans(&text);
    let text = crate::daemon_handoff::redact_secrets(&text);
    scrub_phones(&scrub_report(&text, redactions), &redactions.literals)
}

pub const REDACTION_UNAVAILABLE: &str = "redaction_unavailable";
pub const ENDPOINT_UNSET: &str = "decision_endpoint_unset";
const REDACTED_PHONE: &str = "[REDACTED-PHONE]";
const PHONE_SHAPE_DIGITS: usize = 10;
const LISTED_PHONE_DIGITS: usize = 7;
const PHONE_SEPARATORS: &str =
    r"\p{Zs}\p{Pd}\p{Cf}\u{2212}().\u{00B7}\u{2024}\u{2027}\u{FF0E}\u{FF08}\u{FF09}\u{3002}";

static PHONE_LIKE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(&format!(
        r"[+(\u{{FF0B}}\u{{FF08}}]?\d[\d{PHONE_SEPARATORS}]{{5,}}\d"
    ))
    .expect("static phone pattern is valid")
});

static PHONE_LITERAL: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(&format!(r"^[\d+\u{{FF0B}}{PHONE_SEPARATORS}]+$"))
        .expect("static phone literal pattern is valid")
});

static DECIMAL_DIGIT: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r"^\d$").expect("static digit pattern is valid"));

fn is_decimal_digit(c: char) -> bool {
    let mut buffer = [0; 4];
    c.is_ascii_digit() || DECIMAL_DIGIT.is_match(c.encode_utf8(&mut buffer))
}

// #8217: Unicode keeps every decimal digit set as one contiguous run of tens, so a digit's value is its offset in that run.
fn digit_value(c: char) -> Option<char> {
    if c.is_ascii_digit() {
        return Some(c);
    }
    if !is_decimal_digit(c) {
        return None;
    }
    let mut first = u32::from(c);
    while let Some(previous) = first.checked_sub(1).and_then(char::from_u32)
        && is_decimal_digit(previous)
    {
        first -= 1;
    }
    char::from_digit((u32::from(c) - first) % 10, 10)
}

fn digits_of(text: &str) -> String {
    text.chars().filter_map(digit_value).collect()
}

// #8016: a phone number in any spelling: a listed one by its digits, any other by its length.
fn scrub_phones(text: &str, literals: &[String]) -> String {
    let listed: Vec<String> = literals
        .iter()
        .filter(|literal| PHONE_LITERAL.is_match(literal))
        .map(|literal| digits_of(literal.as_str()))
        .filter(|digits| digits.len() >= LISTED_PHONE_DIGITS)
        .map(|digits| digits[digits.len().saturating_sub(PHONE_SHAPE_DIGITS)..].to_string())
        .collect();
    PHONE_LIKE
        .replace_all(text, |caps: &regex::Captures<'_>| {
            let span = &caps[0];
            let digits = digits_of(span);
            let is_listed = digits.len() >= LISTED_PHONE_DIGITS
                && listed
                    .iter()
                    .any(|number| digits.contains(number.as_str()) || number.ends_with(&digits));
            if is_listed || digits.len() >= PHONE_SHAPE_DIGITS {
                REDACTED_PHONE.to_string()
            } else {
                span.to_string()
            }
        })
        .into_owned()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListSeal(Option<String>);

// #8016: one boundary for filing and replay; a hosted destination needs the operator's own list.
// #8216: the seal names the one read the terms came from; no seal means nothing may be sent.
#[must_use]
pub fn decision_redactions(
    endpoint: &DecisionEndpoint,
    operator_list: &std::path::Path,
) -> (Redactions, Option<ListSeal>) {
    let mut redactions = Redactions::literals(crate::external_report::local_identity_literals());
    let seal = match crate::outbound_guard::read_operator_list(operator_list) {
        Ok(Some(list)) => {
            redactions.literals.extend(list.terms.iter().cloned());
            redactions.identifiers.extend(list.terms);
            Some(ListSeal(Some(list.digest)))
        }
        Ok(None) if matches!(endpoint, DecisionEndpoint::Local(_)) => Some(ListSeal(None)),
        Ok(None) | Err(_) => None,
    };
    // #8835: an unset endpoint is no destination; the state is still redacted for the local log.
    let seal = seal.filter(|_| *endpoint != DecisionEndpoint::Unset);
    (redactions, seal)
}

// #8216: asked at the final send boundary; a list removed, unreadable or edited since the payload was redacted sends nothing.
#[must_use]
pub fn seal_holds(
    seal: &ListSeal,
    endpoint: &DecisionEndpoint,
    operator_list: &std::path::Path,
) -> bool {
    decision_redactions(endpoint, operator_list).1.as_ref() == Some(seal)
}

fn bounded(text: &str, redactions: &Redactions, max_chars: usize) -> String {
    redact(text, redactions).chars().take(max_chars).collect()
}

#[must_use]
pub fn title_tokens(title: &str) -> BTreeSet<String> {
    title
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| word.chars().count() >= 2)
        .map(str::to_lowercase)
        .collect()
}

// #7218: title-token Jaccard, newest first on a tie; an Issue sharing no token is not offered.
#[must_use]
pub fn rank_candidates<T>(
    title: &str,
    issues: impl IntoIterator<Item = (T, i64, String)>,
) -> Vec<T> {
    let wanted = title_tokens(title);
    let mut scored: Vec<(f64, i64, T)> = issues
        .into_iter()
        .filter_map(|(issue, number, other)| {
            let other = title_tokens(&other);
            let shared = wanted.intersection(&other).count();
            let union = wanted.len() + other.len() - shared;
            (shared > 0).then(|| (shared as f64 / union as f64, number, issue))
        })
        .collect();
    scored.sort_by(|a, b| b.0.total_cmp(&a.0).then(b.1.cmp(&a.1)));
    scored
        .into_iter()
        .take(MAX_CANDIDATES)
        .map(|(_, _, issue)| issue)
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilingState {
    pub title: String,
    pub body: String,
    pub labels: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateState {
    pub number: i64,
    pub title: String,
    pub excerpt: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DuplicateState {
    pub new_report: FilingState,
    pub candidates: Vec<CandidateState>,
}

impl DuplicateState {
    #[must_use]
    pub fn build(
        title: &str,
        body: &str,
        labels: &[String],
        candidates: &[(i64, String, String)],
        redactions: &Redactions,
    ) -> Self {
        Self {
            new_report: FilingState {
                title: bounded(title, redactions, TITLE_CHARS),
                body: bounded(body, redactions, BODY_CHARS),
                labels: labels
                    .iter()
                    .take(MAX_LABELS)
                    .map(|label| bounded(label, redactions, LABEL_CHARS))
                    .collect(),
            },
            candidates: candidates
                .iter()
                .take(MAX_CANDIDATES)
                .map(|(number, title, body)| CandidateState {
                    number: *number,
                    title: bounded(title, redactions, TITLE_CHARS),
                    excerpt: bounded(body, redactions, EXCERPT_CHARS),
                })
                .collect(),
        }
    }

    // #7218: a logged state is redacted again before a replay sends it, under the terms of that day.
    #[must_use]
    pub fn redacted_again(&self, redactions: &Redactions) -> Self {
        let candidates: Vec<(i64, String, String)> = self
            .candidates
            .iter()
            .map(|c| (c.number, c.title.clone(), c.excerpt.clone()))
            .collect();
        let report = &self.new_report;
        Self::build(
            &report.title,
            &report.body,
            &report.labels,
            &candidates,
            redactions,
        )
    }

    #[must_use]
    pub fn to_json(&self) -> String {
        serde_json::to_value(self).map_or_else(|_| "{}".into(), |value| value.to_string())
    }

    #[must_use]
    pub fn digest(&self) -> String {
        format!("sha256:{}", hex::encode(Sha256::digest(self.to_json())))
    }

    // #7218: keys carry no meaning; `remap` reverses them so a replay shows whether the model follows keys.
    #[must_use]
    pub fn question(&self, model: &str, remap: bool) -> DuplicateQuestion {
        let mut options: Vec<(Option<i64>, String)> = self
            .candidates
            .iter()
            .map(|candidate| {
                (
                    Some(candidate.number),
                    format!("{}\n{}", candidate.title, candidate.excerpt),
                )
            })
            .collect();
        options.push((None, NONE_CRITERION.to_string()));
        if remap {
            options.reverse();
        }
        let mut keys = BTreeMap::new();
        let mut criteria = BTreeMap::new();
        for (index, (meaning, criterion)) in options.into_iter().enumerate() {
            let key = format!("k{:02}", index + 1);
            keys.insert(key.clone(), meaning);
            criteria.insert(key, criterion);
        }
        DuplicateQuestion {
            request: DecisionsRequest {
                model: model.to_string(),
                state: json!({ "new_report": self.new_report }),
                questions: BTreeMap::from([(
                    QUESTION.to_string(),
                    ChoiceQuestion {
                        kind: "choice".into(),
                        instructions: INSTRUCTIONS.into(),
                        criteria,
                    },
                )]),
            },
            keys,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DecisionsRequest {
    pub model: String,
    pub state: Value,
    pub questions: BTreeMap<String, ChoiceQuestion>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ChoiceQuestion {
    #[serde(rename = "type")]
    pub kind: String,
    pub instructions: String,
    pub criteria: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct DecisionsResponse {
    pub answers: BTreeMap<String, RawAnswer>,
    #[serde(default)]
    pub usage: DecisionUsage,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct RawAnswer {
    #[serde(rename = "type", default)]
    pub kind: String,
    #[serde(default)]
    pub choice: Option<String>,
    #[serde(default)]
    pub confidence: Option<f64>,
    #[serde(default)]
    pub probabilities: Option<Value>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Deserialize)]
pub struct DecisionUsage {
    #[serde(default)]
    pub input_tokens: Option<u64>,
    #[serde(default)]
    pub output_tokens: Option<u64>,
    #[serde(default)]
    pub cost: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DuplicateAnswer {
    pub choice: Option<i64>,
    pub confidence: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DuplicateQuestion {
    pub request: DecisionsRequest,
    keys: BTreeMap<String, Option<i64>>,
}

impl DuplicateQuestion {
    /// # Errors
    /// The failure code the log records: a missing, refused or malformed answer.
    pub fn answer(&self, response: &DecisionsResponse) -> Result<DuplicateAnswer, &'static str> {
        let raw = response.answers.get(QUESTION).ok_or("no_answer")?;
        match raw.kind.as_str() {
            "choice" => {}
            "refusal" => return Err("refused"),
            _ => return Err("not_a_choice"),
        }
        let key = raw.choice.as_deref().ok_or("no_answer")?;
        let choice = *self.keys.get(key).ok_or("unknown_option")?;
        let confidence = raw
            .confidence
            .or_else(|| raw.probabilities.as_ref()?.get(key)?.as_f64())
            .ok_or("no_confidence")?;
        if !(0.0..=1.0).contains(&confidence) {
            return Err("invalid_confidence");
        }
        Ok(DuplicateAnswer { choice, confidence })
    }
}

// #7218: a stable 5% of filings keeps the old path while the decision acts.
#[must_use]
pub fn in_holdout(subject: &str) -> bool {
    let digest = Sha256::digest(subject.as_bytes());
    let mut head = [0_u8; 8];
    head.copy_from_slice(&digest[..8]);
    u64::from_be_bytes(head) % 100 < HOLDOUT_PERCENT
}

#[cfg(test)]
#[path = "decision_tests.rs"]
mod tests;
