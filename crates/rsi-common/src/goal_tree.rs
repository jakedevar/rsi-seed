//! #9707: Typed project goal tree (`.seed/goal-tree.json`), well-formedness
//! validation, result storage types, derived `done` evaluation, leaf/Issue
//! label helpers, and operator RPC wire contracts.

use std::collections::{BTreeMap, HashSet};
use std::fmt;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

pub const GOAL_TREE_VERSION: u32 = 1;
pub const GOAL_LEAF_LABEL_PREFIX: &str = "goal-leaf:";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoalPolicy {
    pub tree_path: String,
    pub state_dir: String,
    pub scratch_parent: PathBuf,
    pub system_dirs: Vec<PathBuf>,
    pub max_tree_bytes: usize,
    pub max_label_bytes: usize,
    pub max_problems: usize,
    pub max_source_bytes: usize,
    pub max_files: usize,
    pub max_checks: usize,
    pub default_seconds: u64,
    pub max_seconds: u64,
    pub git_seconds: u64,
    pub max_events: usize,
    pub tail_bytes: usize,
    pub answer_bytes: usize,
    pub max_args: usize,
    pub arg_bytes: usize,
}

pub static POLICY: LazyLock<GoalPolicy> = LazyLock::new(|| {
    let p: GoalPolicy = serde_json::from_str(include_str!("../data/goal_tree.json"))
        .expect("embedded goal tree policy");
    assert!(
        relative_path(&p.tree_path) && relative_path(&p.state_dir) && !p.state_dir.contains('/')
    );
    assert!(p.scratch_parent.is_absolute() && !p.system_dirs.is_empty());
    assert!(p.system_dirs.iter().all(|dir| dir.is_absolute()
        && dir.parent().is_some()
        && !dir.starts_with(&p.scratch_parent)));
    assert!((1..=p.max_seconds).contains(&p.default_seconds) && p.git_seconds > 0);
    assert!(
        p.max_label_bytes
            <= crate::rpc::AGENT_ISSUE_LIST_LABEL_MAX_BYTES - GOAL_LEAF_LABEL_PREFIX.len()
            && p.max_source_bytes > p.max_tree_bytes
            && [
                p.max_tree_bytes,
                p.max_label_bytes,
                p.max_problems,
                p.max_files,
                p.max_checks,
                p.max_events,
                p.tail_bytes,
                p.answer_bytes,
                p.max_args,
                p.arg_bytes
            ]
            .into_iter()
            .all(|n| n > 0)
    );
    p
});

fn relative_path(path: &str) -> bool {
    path.split('/')
        .all(|part| !matches!(part, "" | "." | ".." | ".git"))
        && !path.contains(['\\', '\0'])
        && !Path::new(path).is_absolute()
}

/// Stable structured RPC refusal codes.
pub const ERR_GOAL_TREE_INVALID: &str = "goal_tree_invalid";
pub const ERR_GOAL_TREE_NOT_FOUND: &str = "goal_tree_not_found";
pub const ERR_GOAL_TREE_LEAF_NOT_FOUND: &str = "goal_tree_leaf_not_found";
pub const ERR_GOAL_TREE_QUESTION_NOT_FOUND: &str = "goal_tree_question_not_found";
pub const ERR_GOAL_TREE_ISSUE_NOT_FOUND: &str = "goal_tree_issue_not_found";

/// Bus event type emitted when a passing leaf regresses to failing.
pub const GOAL_TREE_LEAF_REGRESSED_EVENT: &str = "goal_tree_leaf_regressed";

/// Format the canonical Issue label for a goal-tree leaf (`goal-leaf:<id>`).
#[must_use]
pub fn goal_leaf_label(leaf_id: &str) -> String {
    format!("{GOAL_LEAF_LABEL_PREFIX}{leaf_id}")
}

/// Extract a leaf id from a `goal-leaf:<id>` Issue label.
#[must_use]
pub fn parse_goal_leaf_label(label: &str) -> Option<&str> {
    let rest = label.strip_prefix(GOAL_LEAF_LABEL_PREFIX)?;
    valid_label(rest).then_some(rest)
}

/// Return the first valid goal-tree leaf label carried on an Issue.
#[must_use]
pub fn issue_goal_leaf(labels: &[String]) -> Option<&str> {
    labels.iter().find_map(|l| parse_goal_leaf_label(l))
}

/// A project's typed goal tree file (`.seed/goal-tree.json`, version 1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoalTree {
    pub version: u32,
    pub project: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub as_of: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub say: Option<String>,
    #[serde(default)]
    pub questions: Vec<GoalQuestion>,
    pub goal: GoalNode,
    #[serde(default)]
    pub decisions: Vec<GoalDecision>,
    #[serde(default)]
    pub sources: Vec<GoalSource>,
}

impl GoalTree {
    /// Collect all leaf nodes in depth-first pre-order.
    #[must_use]
    pub fn leaves(&self) -> Vec<&GoalNode> {
        let mut out = Vec::new();
        self.goal.collect_leaves(&mut out);
        out
    }

    /// Find any node by its label.
    #[must_use]
    pub fn find_node(&self, id: &str) -> Option<&GoalNode> {
        self.goal.find(id)
    }

    /// Find a leaf node by its label (`None` for non-leaf goals or unknown labels).
    #[must_use]
    pub fn find_leaf(&self, id: &str) -> Option<&GoalNode> {
        self.find_node(id).filter(|node| node.is_leaf())
    }
}

/// One node in the goal tree (either a goal with `children` or a leaf with `checks`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoalNode {
    pub id: String,
    pub intent: String,
    pub holds: String,
    #[serde(default)]
    pub depends: Vec<String>,
    /// Optional project Issue display number (`#N`) working on this leaf.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<u64>,
    #[serde(default)]
    pub checks: Vec<GoalCheck>,
    #[serde(default)]
    pub children: Vec<GoalNode>,
}

impl GoalNode {
    #[must_use]
    pub fn is_leaf(&self) -> bool {
        self.children.is_empty()
    }

    fn collect_leaves<'a>(&'a self, out: &mut Vec<&'a GoalNode>) {
        if self.is_leaf() {
            out.push(self);
        } else {
            for child in &self.children {
                child.collect_leaves(out);
            }
        }
    }

    fn find(&self, id: &str) -> Option<&GoalNode> {
        if self.id == id {
            return Some(self);
        }
        for child in &self.children {
            if let Some(found) = child.find(id) {
                return Some(found);
            }
        }
        None
    }
}

/// One check attached to a leaf.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GoalCheck {
    Machine(MachineCheck),
    Human(HumanCheck),
}

/// A machine check Seed can execute in the project repository as a bounded job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MachineCheck {
    pub name: String,
    pub asserts: String,
    pub run: MachineCheckRun,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_seconds: Option<u64>,
}

impl MachineCheck {
    #[must_use]
    pub fn effective_timeout_seconds(&self) -> u64 {
        self.timeout_seconds.unwrap_or(POLICY.default_seconds)
    }
}

/// Typed command specification for a machine check (zero shell interpolation).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum MachineCheckRun {
    Command {
        program: String,
        #[serde(default)]
        args: Vec<String>,
    },
}

impl MachineCheckRun {
    #[must_use]
    pub fn summary(&self) -> String {
        let Self::Command { program, args } = self;
        std::iter::once(program.as_str())
            .chain(args.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// A check that only the operator can settle by answering the question.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HumanCheck {
    pub question: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionStatus {
    Guess,
    Confirmed,
    Blocked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DataAccess {
    Requested,
    Granted,
    Denied,
    Public,
    Yours,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DataNeed {
    pub what: String,
    pub source: String,
    pub access: DataAccess,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoalDecision {
    pub id: String,
    pub question: String,
    pub implied_by: Vec<String>,
    pub needs: Vec<DataNeed>,
    pub status: DecisionStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guess: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub otherwise: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub looked_up: Option<String>,
    #[serde(default)]
    pub sources: Vec<String>,
    pub changes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoalQuestion {
    pub id: String,
    pub decisions: Vec<String>,
    pub text: String,
    pub default: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoalSource {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub read: String,
}

/// Structured validation refusal listing up to the policy limit of labelled problems.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoalTreeValidationError {
    pub problems: Vec<String>,
}

impl GoalTreeValidationError {
    fn push(&mut self, problem: String) {
        if self.problems.len() < POLICY.max_problems {
            self.problems.push(problem);
        }
    }
}

fn problem_label<'a>(id: &'a str, fallback: &'a str) -> &'a str {
    if is_blank(id) {
        fallback
    } else {
        &id[..id.floor_char_boundary(POLICY.max_label_bytes)]
    }
}

impl fmt::Display for GoalTreeValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.problems.join("; "))
    }
}

impl std::error::Error for GoalTreeValidationError {}

fn is_blank(s: &str) -> bool {
    s.trim().is_empty()
}

/// Valid node/decision/question/source label: non-empty ASCII `[A-Za-z0-9._-]`.
#[must_use]
pub fn valid_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= POLICY.max_label_bytes
        && label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        && !label.starts_with(['.', '-'])
        && !label.contains("..")
}

// Resolve the nearest labelled object only on a decoding error. Keep serde as
// the single definition of the schema, including duplicate-field rejection.
fn labelled_error(raw: &str, err: serde_path_to_error::Error<serde_json::Error>) -> String {
    use serde_path_to_error::Segment;
    let value = serde_json::from_str::<Value>(raw).unwrap_or_default();
    let mut at = &value;
    let mut label = "root";
    for segment in err.path() {
        at = match segment {
            Segment::Map { key } => &at[key],
            Segment::Seq { index } => &at[*index],
            _ => break,
        };
        if let Some(id) = at["id"].as_str() {
            label = problem_label(id, "root");
        }
    }
    format!("{label}: {err}")
}

/// Parse and strictly validate a `.seed/goal-tree.json` document.
pub fn parse_and_validate_goal_tree(raw: &str) -> Result<GoalTree, GoalTreeValidationError> {
    let invalid = |reason| GoalTreeValidationError {
        problems: vec![reason],
    };
    if raw.len() > POLICY.max_tree_bytes {
        return Err(invalid(format!(
            "goal tree exceeds {} bytes",
            POLICY.max_tree_bytes
        )));
    }
    let mut decoder = serde_json::Deserializer::from_str(raw);
    let tree: GoalTree = serde_path_to_error::deserialize(&mut decoder)
        .map_err(|err| invalid(labelled_error(raw, err)))?;
    decoder.end().map_err(|err| invalid(err.to_string()))?;
    validate_goal_tree(&tree)?;
    Ok(tree)
}

/// Validate all well-formedness rules on a parsed `GoalTree`.
pub fn validate_goal_tree(tree: &GoalTree) -> Result<(), GoalTreeValidationError> {
    let mut problems = GoalTreeValidationError {
        problems: Vec::new(),
    };
    if tree.version != GOAL_TREE_VERSION {
        problems.push(format!(
            "version: unsupported goal tree version {} (expected {GOAL_TREE_VERSION})",
            tree.version
        ));
    }
    if is_blank(&tree.project) {
        problems.push("project: project name must not be blank".into());
    }

    if tree.leaves().iter().map(|l| l.checks.len()).sum::<usize>() > POLICY.max_checks {
        problems.push(format!(
            "{}: too many checks (maximum {})",
            problem_label(&tree.goal.id, "<node>"),
            POLICY.max_checks
        ));
    }
    let mut node_ids = HashSet::new();
    let mut decision_ids = HashSet::new();
    let mut source_ids = HashSet::new();
    let mut question_ids = HashSet::new();

    for src in &tree.sources {
        let label = problem_label(&src.id, "<source>");
        if !valid_label(&src.id) {
            problems.push(format!("{label}: invalid source label"));
        } else if !source_ids.insert(src.id.as_str()) {
            problems.push(format!("{}: label used twice", src.id));
        }
        if !src.url.is_empty()
            && !url::Url::parse(&src.url).is_ok_and(|u| matches!(u.scheme(), "http" | "https"))
        {
            problems.push(format!("{label}: expected an HTTP or HTTPS source URL"));
        }
        if is_blank(&src.title) {
            problems.push(format!("{label}: source title must not be blank"));
        }
    }

    for dec in &tree.decisions {
        let label = problem_label(&dec.id, "<decision>");
        if !valid_label(&dec.id) {
            problems.push(format!("{label}: invalid decision label"));
        } else if !decision_ids.insert(dec.id.as_str()) {
            problems.push(format!("{}: label used twice", dec.id));
        }
    }

    validate_node(&tree.goal, &decision_ids, &mut node_ids, &mut problems);

    for dec in &tree.decisions {
        let label = problem_label(&dec.id, "<decision>");
        if is_blank(&dec.question) {
            problems.push(format!("{label}: decision question must not be blank"));
        }
        if dec.implied_by.is_empty() || dec.implied_by.iter().any(|s| is_blank(s)) {
            problems.push(format!("{label}: none of your words imply it"));
        }
        if dec.needs.is_empty() {
            problems.push(format!("{label}: does not list the data it needs"));
        }
        for need in &dec.needs {
            if is_blank(&need.what) || is_blank(&need.source) {
                problems.push(format!("{label}: a data need has what, source and access"));
            }
        }
        if dec.status != DecisionStatus::Confirmed && dec.guess.as_deref().is_none_or(is_blank) {
            problems.push(format!("{label}: a guess must say what is guessed"));
        }
        if dec.changes.is_empty() {
            problems.push(format!("{label}: changes nothing in the tree"));
        }
        for target in &dec.changes {
            if !node_ids.contains(target.as_str()) {
                problems.push(format!(
                    "{label}: changes a node that is not in the tree, {}",
                    problem_label(target, "<reference>")
                ));
            }
        }
        for src in &dec.sources {
            if !source_ids.contains(src.as_str()) {
                problems.push(format!(
                    "{label}: cites a source that is not listed, {}",
                    problem_label(src, "<reference>")
                ));
            }
        }
    }

    for q in &tree.questions {
        let label = problem_label(&q.id, "<question>");
        if !valid_label(&q.id) {
            problems.push(format!("{label}: invalid question label"));
        } else if !question_ids.insert(q.id.as_str()) {
            problems.push(format!("{}: label used twice", q.id));
        }
        if is_blank(&q.text) {
            problems.push(format!("{label}: question text must not be blank"));
        }
        if is_blank(&q.default) {
            problems.push(format!("{label}: question default must not be blank"));
        }
        if q.decisions.is_empty() {
            problems.push(format!("{label}: asks about no decision"));
        }
        for dep in &q.decisions {
            if !decision_ids.contains(dep.as_str()) {
                problems.push(format!(
                    "{label}: asks about a decision that is not listed, {}",
                    problem_label(dep, "<reference>")
                ));
            }
        }
    }

    if problems.problems.is_empty() {
        Ok(())
    } else {
        Err(problems)
    }
}

fn validate_node<'a>(
    node: &'a GoalNode,
    decision_ids: &HashSet<&str>,
    seen_nodes: &mut HashSet<&'a str>,
    problems: &mut GoalTreeValidationError,
) {
    let label = problem_label(&node.id, "<node>");
    if !valid_label(&node.id) {
        problems.push(format!("{label}: invalid node label"));
    } else if !seen_nodes.insert(node.id.as_str()) {
        problems.push(format!("{}: label used twice", node.id));
    }
    if is_blank(&node.intent) {
        problems.push(format!("{label}: no intent"));
    }
    if is_blank(&node.holds) {
        problems.push(format!("{label}: does not say what must stay true"));
    }
    if let Some(issue) = node.issue {
        if issue == 0 || i64::try_from(issue).is_err() {
            problems.push(format!(
                "{label}: issue number must be a positive signed integer"
            ));
        }
        if !node.is_leaf() {
            problems.push(format!("{label}: only a leaf may carry an issue number"));
        }
    }
    if !node.is_leaf() && !node.checks.is_empty() {
        problems.push(format!("{label}: only leaves may have checks"));
    }
    if node.is_leaf() && node.checks.is_empty() {
        problems.push(format!("{label}: a leaf needs at least one check"));
    }
    for dep in &node.depends {
        if !decision_ids.contains(dep.as_str()) {
            problems.push(format!(
                "{label}: rests on a decision that is not listed, {}",
                problem_label(dep, "<reference>")
            ));
        }
    }

    let mut check_names = HashSet::new();
    let mut human_questions = HashSet::new();
    for check in &node.checks {
        match check {
            GoalCheck::Machine(m) => {
                if is_blank(&m.name) || is_blank(&m.asserts) {
                    problems.push(format!(
                        "{label}: a machine check needs a name and what it asserts"
                    ));
                } else if !check_names.insert(m.name.as_str()) {
                    problems.push(format!(
                        "{label}: duplicate machine check name `{}`",
                        problem_label(&m.name, "<check>")
                    ));
                }
                if !(1..=POLICY.max_seconds).contains(&m.effective_timeout_seconds()) {
                    problems.push(format!(
                        "{label}: timeout_seconds must be in 1..={}",
                        POLICY.max_seconds
                    ));
                }
                let MachineCheckRun::Command { program, args } = &m.run;
                if !relative_path(program)
                    || !program.contains('/')
                    || program.len() > POLICY.arg_bytes
                    || program.chars().any(char::is_control)
                {
                    problems.push(format!(
                        "{label}: expected a repository-relative executable in a directory"
                    ));
                }
                if args.len() > POLICY.max_args
                    || args
                        .iter()
                        .any(|arg| arg.len() > POLICY.arg_bytes || arg.contains('\0'))
                {
                    problems.push(format!("{label}: invalid command arguments"));
                }
            }
            GoalCheck::Human(h) => {
                if is_blank(&h.question) {
                    problems.push(format!("{label}: a sign-off needs its question"));
                } else if !human_questions.insert(h.question.as_str()) {
                    problems.push(format!(
                        "{label}: duplicate human check question `{}`",
                        problem_label(&h.question, "<question>")
                    ));
                }
            }
        }
    }

    for child in &node.children {
        validate_node(child, decision_ids, seen_nodes, problems);
    }
}

/// Derived status of a check, leaf, or goal. Never stored as user input in `.seed/goal-tree.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalStatus {
    Passing,
    Failing,
    NotRun,
    Waiting,
}

impl GoalStatus {
    #[must_use]
    pub const fn is_done(self) -> bool {
        matches!(self, Self::Passing)
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Passing => "passing",
            Self::Failing => "failing",
            Self::NotRun => "not run",
            Self::Waiting => "waiting for you",
        }
    }
}

/// Daemon-persisted goal tree state for one project (`<SEED_HOME>/goal-trees/<project_id>.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalTreeStoredState {
    pub version: u32,
    pub project_id: Uuid,
    #[serde(default)]
    pub last_run: Option<StoredRunMeta>,
    #[serde(default)]
    pub leaves: BTreeMap<String, StoredLeafState>,
    #[serde(default)]
    pub events: Vec<GoalTreeEvent>,
}

impl GoalTreeStoredState {
    #[must_use]
    pub fn empty(project_id: Uuid) -> Self {
        Self {
            version: GOAL_TREE_VERSION,
            project_id,
            last_run: None,
            leaves: BTreeMap::new(),
            events: Vec::new(),
        }
    }

    pub fn push_event(&mut self, event: GoalTreeEvent) {
        self.events.push(event);
        if self.events.len() > POLICY.max_events {
            let drop_count = self.events.len() - POLICY.max_events;
            self.events.drain(0..drop_count);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredRunMeta {
    pub run_id: Uuid,
    pub commit: String,
    pub started_at: DateTime<Utc>,
    pub finished_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct StoredLeafState {
    #[serde(default)]
    pub machine_checks: BTreeMap<String, MachineCheckResult>,
    #[serde(default)]
    pub human_answers: Vec<HumanCheckAnswer>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineCheckResult {
    pub name: String,
    pub passed: bool,
    pub timed_out: bool,
    pub exit_code: Option<i32>,
    pub ran_at: DateTime<Utc>,
    pub commit: String,
    pub duration_ms: u64,
    #[serde(default)]
    pub output_tail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HumanCheckAnswer {
    pub question: String,
    pub approved: bool,
    pub answer: String,
    pub answered_at: DateTime<Utc>,
    pub commit: String,
}

/// Durable goal-tree state change event (e.g., passing -> failing regression).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalTreeEvent {
    pub id: Uuid,
    pub kind: String,
    pub project_id: Uuid,
    pub leaf_id: String,
    pub leaf_intent: String,
    pub previous_status: GoalStatus,
    pub new_status: GoalStatus,
    pub previous_commit: Option<String>,
    pub commit: String,
    pub failed_checks: Vec<String>,
    pub issue: Option<u64>,
    pub occurred_at: DateTime<Utc>,
}

/// Summary of a project Issue linked to a goal-tree leaf.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkedIssueSummary {
    pub id: Uuid,
    pub display_number: u64,
    pub title: String,
    pub status: String,
    pub goal_leaf: Option<String>,
    pub labels: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DerivedCheckState {
    Machine {
        name: String,
        asserts: String,
        run_summary: String,
        status: GoalStatus,
        done: bool,
        result: Option<MachineCheckResult>,
        stale: bool,
    },
    Human {
        question: String,
        status: GoalStatus,
        done: bool,
        answer: Option<HumanCheckAnswer>,
    },
}

impl DerivedCheckState {
    #[must_use]
    pub const fn status(&self) -> GoalStatus {
        match self {
            Self::Machine { status, .. } | Self::Human { status, .. } => *status,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct LeafCounts {
    pub total: usize,
    pub passing: usize,
    pub failing: usize,
    pub not_run: usize,
    pub waiting: usize,
}

impl LeafCounts {
    fn add_status(&mut self, status: GoalStatus) {
        self.total += 1;
        match status {
            GoalStatus::Passing => self.passing += 1,
            GoalStatus::Failing => self.failing += 1,
            GoalStatus::NotRun => self.not_run += 1,
            GoalStatus::Waiting => self.waiting += 1,
        }
    }

    fn merge(&mut self, other: Self) {
        self.total += other.total;
        self.passing += other.passing;
        self.failing += other.failing;
        self.not_run += other.not_run;
        self.waiting += other.waiting;
    }

    #[must_use]
    pub const fn derived_goal_status(self) -> GoalStatus {
        if self.failing > 0 {
            GoalStatus::Failing
        } else if self.not_run > 0 {
            GoalStatus::NotRun
        } else if self.waiting > 0 {
            GoalStatus::Waiting
        } else {
            GoalStatus::Passing
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DerivedNodeState {
    pub id: String,
    pub is_leaf: bool,
    pub status: GoalStatus,
    pub done: bool,
    pub issue: Option<u64>,
    pub linked_issues: Vec<LinkedIssueSummary>,
    pub leaf_counts: LeafCounts,
    pub checks: Vec<DerivedCheckState>,
}

/// Complete derived view of a project's goal tree at its current commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalTreeSnapshot {
    pub project_id: Uuid,
    pub project_name: String,
    pub tree_path: String,
    pub commit: String,
    pub last_run: Option<StoredRunMeta>,
    pub tree: GoalTree,
    pub nodes: BTreeMap<String, DerivedNodeState>,
    pub tally: LeafCounts,
    pub events: Vec<GoalTreeEvent>,
}

/// Derive a leaf's check states and overall status at `current_commit`.
#[must_use]
pub fn derive_leaf_checks(
    leaf: &GoalNode,
    stored_leaf: Option<&StoredLeafState>,
    current_commit: &str,
) -> (GoalStatus, Vec<DerivedCheckState>) {
    let mut derived = Vec::with_capacity(leaf.checks.len());
    for check in &leaf.checks {
        match check {
            GoalCheck::Machine(m) => {
                let recorded = stored_leaf
                    .and_then(|s| s.machine_checks.get(&m.name))
                    .cloned();
                let (status, stale) = match &recorded {
                    Some(res) if res.commit == current_commit => {
                        let st = if res.passed {
                            GoalStatus::Passing
                        } else {
                            GoalStatus::Failing
                        };
                        (st, false)
                    }
                    Some(_) => (GoalStatus::NotRun, true),
                    None => (GoalStatus::NotRun, false),
                };
                derived.push(DerivedCheckState::Machine {
                    name: m.name.clone(),
                    asserts: m.asserts.clone(),
                    run_summary: m.run.summary(),
                    status,
                    done: status.is_done(),
                    result: recorded,
                    stale,
                });
            }
            GoalCheck::Human(h) => {
                let answer = stored_leaf
                    .and_then(|s| {
                        s.human_answers
                            .iter()
                            .rev()
                            .find(|a| a.question == h.question && a.commit == current_commit)
                    })
                    .cloned();
                let status = match &answer {
                    Some(ans) if ans.approved => GoalStatus::Passing,
                    Some(_) => GoalStatus::Failing,
                    None => GoalStatus::Waiting,
                };
                derived.push(DerivedCheckState::Human {
                    question: h.question.clone(),
                    status,
                    done: status.is_done(),
                    answer,
                });
            }
        }
    }
    let status = aggregate_check_statuses(&derived);
    (status, derived)
}

fn aggregate_check_statuses(checks: &[DerivedCheckState]) -> GoalStatus {
    if checks.iter().any(|c| c.status() == GoalStatus::Failing) {
        GoalStatus::Failing
    } else if checks.iter().any(|c| c.status() == GoalStatus::NotRun) {
        GoalStatus::NotRun
    } else if checks.iter().any(|c| c.status() == GoalStatus::Waiting) {
        GoalStatus::Waiting
    } else {
        GoalStatus::Passing
    }
}

/// Derive a full `GoalTreeSnapshot` from the parsed tree, stored results, current
/// commit, and active project issues.
#[must_use]
pub fn derive_snapshot(
    project_id: Uuid,
    project_name: String,
    tree: GoalTree,
    stored: &GoalTreeStoredState,
    current_commit: String,
    project_issues: &[LinkedIssueSummary],
) -> GoalTreeSnapshot {
    let mut nodes = BTreeMap::new();
    let root_counts = derive_node_recursive(
        &tree.goal,
        stored,
        &current_commit,
        project_issues,
        &mut nodes,
    );
    GoalTreeSnapshot {
        project_id,
        project_name,
        tree_path: POLICY.tree_path.clone(),
        commit: current_commit,
        last_run: stored.last_run.clone(),
        tree,
        nodes,
        tally: root_counts,
        events: stored.events.clone(),
    }
}

fn derive_node_recursive(
    node: &GoalNode,
    stored: &GoalTreeStoredState,
    current_commit: &str,
    project_issues: &[LinkedIssueSummary],
    out: &mut BTreeMap<String, DerivedNodeState>,
) -> LeafCounts {
    if node.is_leaf() {
        let stored_leaf = stored.leaves.get(&node.id);
        let (status, checks) = derive_leaf_checks(node, stored_leaf, current_commit);
        let mut counts = LeafCounts::default();
        counts.add_status(status);
        let label = goal_leaf_label(&node.id);
        let linked_issues: Vec<LinkedIssueSummary> = project_issues
            .iter()
            .filter(|issue| {
                node.issue == Some(issue.display_number) || issue.labels.contains(&label)
            })
            .cloned()
            .collect();
        out.insert(
            node.id.clone(),
            DerivedNodeState {
                id: node.id.clone(),
                is_leaf: true,
                status,
                done: status.is_done(),
                issue: node.issue,
                linked_issues,
                leaf_counts: counts,
                checks,
            },
        );
        return counts;
    }

    let mut counts = LeafCounts::default();
    for child in &node.children {
        let child_counts =
            derive_node_recursive(child, stored, current_commit, project_issues, out);
        counts.merge(child_counts);
    }
    let status = counts.derived_goal_status();

    out.insert(
        node.id.clone(),
        DerivedNodeState {
            id: node.id.clone(),
            is_leaf: false,
            status,
            done: status.is_done(),
            issue: node.issue,
            linked_issues: Vec::new(),
            leaf_counts: counts,
            checks: Vec::new(),
        },
    );
    counts
}

// --- Wire RPC request / response structs ---

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoalTreeProjectParams {
    pub project_id: Uuid,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalTreeRunResult {
    pub run_id: Uuid,
    pub commit: String,
    pub started_at: DateTime<Utc>,
    pub finished_at: DateTime<Utc>,
    pub regressed: Vec<GoalTreeEvent>,
    pub snapshot: GoalTreeSnapshot,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoalTreeAnswerParams {
    pub commit: String,
    pub project_id: Uuid,
    pub leaf_id: String,
    pub answer: String,
    #[serde(default = "default_true")]
    pub approved: bool,
    #[serde(default)]
    pub question: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalTreeAnswerResult {
    pub leaf_id: String,
    pub answer: HumanCheckAnswer,
    pub regressed: Vec<GoalTreeEvent>,
    pub snapshot: GoalTreeSnapshot,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalTreeRenderResult {
    pub html: String,
    pub snapshot: GoalTreeSnapshot,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoalTreeLinkIssueParams {
    pub project_id: Uuid,
    pub leaf_id: String,
    pub display_number: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalTreeLinkIssueResult {
    pub leaf_id: String,
    pub label: String,
    pub issue: LinkedIssueSummary,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_tree_json() -> Value {
        json!({
            "version": 1,
            "project": "Lantern",
            "goal": {
                "id": "G0",
                "intent": "Ship Lantern",
                "holds": "Checks pass and operator signs off.",
                "children": [
                    {
                        "id": "L1.1",
                        "intent": "Core passes",
                        "holds": "Core check exits 0.",
                        "depends": ["D1"],
                        "checks": [
                            {
                                "kind": "machine",
                                "name": "core_passes",
                                "asserts": "Core test exits 0.",
                                "run": { "kind": "command", "program": "checks/pass.sh" }
                            }
                        ]
                    },
                    {
                        "id": "L1.2",
                        "intent": "Greeting reads well",
                        "holds": "Operator approves.",
                        "issue": 7,
                        "checks": [
                            { "kind": "human", "question": "Does the greeting read well?" }
                        ]
                    }
                ]
            },
            "decisions": [
                {
                    "id": "D1",
                    "question": "How do checks run?",
                    "implied_by": ["Every leaf carries a check."],
                    "needs": [{ "what": "Scripts", "source": "checks/", "access": "public" }],
                    "status": "confirmed",
                    "changes": ["L1.1"]
                }
            ]
        })
    }

    #[test]
    fn parses_valid_tree_and_derives_done_only_from_results() {
        let raw = serde_json::to_string(&sample_tree_json()).unwrap();
        let tree = parse_and_validate_goal_tree(&raw).expect("valid tree");
        let pid = Uuid::new_v4();
        let mut stored = GoalTreeStoredState::empty(pid);

        // Before any run: machine leaf is not_run, human leaf is waiting, root is not_run.
        let s0 = derive_snapshot(
            pid,
            "Lantern".into(),
            tree.clone(),
            &stored,
            "c1".into(),
            &[],
        );
        assert_eq!(s0.nodes["L1.1"].status, GoalStatus::NotRun);
        assert_eq!(s0.nodes["L1.2"].status, GoalStatus::Waiting);
        assert_eq!(s0.nodes["G0"].status, GoalStatus::NotRun);
        assert!(!s0.nodes["G0"].done);

        // Machine leaf passes at c1, human leaf still waiting -> root is waiting.
        stored
            .leaves
            .entry("L1.1".into())
            .or_default()
            .machine_checks
            .insert(
                "core_passes".into(),
                MachineCheckResult {
                    name: "core_passes".into(),
                    passed: true,
                    timed_out: false,
                    exit_code: Some(0),
                    ran_at: Utc::now(),
                    commit: "c1".into(),
                    duration_ms: 5,
                    output_tail: String::new(),
                },
            );
        let s1 = derive_snapshot(
            pid,
            "Lantern".into(),
            tree.clone(),
            &stored,
            "c1".into(),
            &[],
        );
        assert!(s1.nodes["L1.1"].done);
        assert_eq!(s1.nodes["G0"].status, GoalStatus::Waiting);
        assert!(!s1.nodes["G0"].done);

        // Operator settles human leaf -> root becomes passing (done).
        stored
            .leaves
            .entry("L1.2".into())
            .or_default()
            .human_answers
            .push(HumanCheckAnswer {
                question: "Does the greeting read well?".into(),
                approved: true,
                answer: "Yes".into(),
                answered_at: Utc::now(),
                commit: "c1".into(),
            });
        let s2 = derive_snapshot(
            pid,
            "Lantern".into(),
            tree.clone(),
            &stored,
            "c1".into(),
            &[],
        );
        assert!(s2.nodes["L1.2"].done);
        assert_eq!(s2.nodes["G0"].status, GoalStatus::Passing);
        assert!(s2.nodes["G0"].done);

        // Moving to commit c2 invalidates c1 machine pass -> L1.1 and G0 become not_run again.
        let s3 = derive_snapshot(pid, "Lantern".into(), tree, &stored, "c2".into(), &[]);
        assert_eq!(s3.nodes["L1.1"].status, GoalStatus::NotRun);
        assert!(!s3.nodes["L1.1"].done);
        assert_eq!(s3.nodes["G0"].status, GoalStatus::NotRun);
        assert!(!s3.nodes["G0"].done);
        assert_eq!(s3.nodes["L1.2"].status, GoalStatus::Waiting);
        assert!(!s3.nodes["L1.2"].done);
    }

    #[test]
    fn invalid_labels_and_many_problems_have_a_short_refusal() {
        // Exercise the small case first so a regression fails before the large allocation.
        for size in [4096, 256 * 1024] {
            let id = "x".repeat(size / 2);
            let mut raw = format!(
                r#"{{"version":1,"project":"p","goal":{{"id":"{id}","intent":"i","holds":"h","depends":["a""#
            );
            raw.push_str(&r#","a""#.repeat((size - raw.len() - 3) / 4));
            raw.push_str("]}}");
            raw.push_str(&" ".repeat(size - raw.len()));
            let err = parse_and_validate_goal_tree(&raw).unwrap_err();
            assert!(err.problems[0].ends_with(": invalid node label"));
            assert!(
                err.problems
                    .iter()
                    .all(|p| valid_label(p.split_once(':').unwrap().0))
            );
            assert_eq!(err.problems.len(), POLICY.max_problems);
            assert!(err.to_string().len() < 4096);
        }
    }

    #[test]
    fn refuses_typed_in_done_and_malformed_nodes_with_label() {
        let mut with_done = sample_tree_json();
        with_done["goal"]["children"][0]["done"] = json!(true);
        let err = parse_and_validate_goal_tree(&with_done.to_string()).unwrap_err();
        assert!(err.to_string().contains("L1.1"), "{err}");

        let mut no_checks = sample_tree_json();
        no_checks["goal"]["children"][0]["checks"] = json!([]);
        let err = parse_and_validate_goal_tree(&no_checks.to_string()).unwrap_err();
        assert!(err.to_string().contains("L1.1"), "{err}");

        let mut no_needs = sample_tree_json();
        no_needs["decisions"][0]["needs"] = json!([]);
        let err = parse_and_validate_goal_tree(&no_needs.to_string()).unwrap_err();
        assert!(err.to_string().contains("D1"), "{err}");

        let mut traversal = sample_tree_json();
        traversal["goal"]["children"][0]["checks"][0]["run"]["program"] = json!("../bad.sh");
        let err = parse_and_validate_goal_tree(&traversal.to_string()).unwrap_err();
        assert!(err.to_string().contains("L1.1"), "{err}");
    }

    #[test]
    fn leaf_label_helpers_round_trip() {
        let label = goal_leaf_label("L1.2");
        assert_eq!(label, "goal-leaf:L1.2");
        assert_eq!(parse_goal_leaf_label(&label), Some("L1.2"));
        assert_eq!(parse_goal_leaf_label("goal-leaf:../bad"), None);
        assert_eq!(
            issue_goal_leaf(&["bug".into(), "goal-leaf:L1.2".into()]),
            Some("L1.2")
        );
    }

    #[test]
    fn a_goal_cannot_hide_a_check_that_will_never_run() {
        let mut raw = sample_tree_json();
        raw["goal"]["checks"] = json!([{"kind":"human","question":"Ready?"}]);
        let err = parse_and_validate_goal_tree(&raw.to_string()).unwrap_err();
        assert!(err.to_string().contains("G0"));
    }

    #[test]
    fn missing_decision_data_is_refused_with_its_label() {
        let mut raw = sample_tree_json();
        raw["decisions"][0].as_object_mut().unwrap().remove("needs");
        let err = parse_and_validate_goal_tree(&raw.to_string()).unwrap_err();
        assert!(err.to_string().contains("D1"), "{err}");
    }

    #[test]
    fn only_repository_executables_can_be_named_by_checks() {
        for run in [
            json!({"kind":"command","program":"sh"}),
            json!({"kind":"command","program":"checks//run"}),
            json!({"kind":"cargo_test"}),
            json!({"kind":"cargo_build"}),
        ] {
            let mut raw = sample_tree_json();
            raw["goal"]["children"][0]["checks"][0]["run"] = run;
            let err = parse_and_validate_goal_tree(&raw.to_string()).unwrap_err();
            assert!(err.to_string().contains("L1.1"), "{err}");
        }
    }

    #[test]
    fn the_number_of_checks_per_run_is_bounded() {
        let mut raw = sample_tree_json();
        raw["goal"]["children"][0]["checks"] = Value::Array(
            (0..1024)
                .map(|n| {
                    json!({"kind":"machine","name":n.to_string(),"asserts":"passes",
                   "run":{"kind":"command","program":"checks/pass.sh"}})
                })
                .collect(),
        );
        let err = parse_and_validate_goal_tree(&raw.to_string()).unwrap_err();
        assert!(err.to_string().contains("checks"), "{err}");
    }

    #[test]
    fn source_links_are_http_or_https_only() {
        for url in [
            "javascript:void(0)",
            "data:text/plain,hello",
            "file:///tmp/test",
        ] {
            let mut raw = sample_tree_json();
            raw["sources"] = json!([{"id":"S1","title":"Notes","url":url}]);
            let err = parse_and_validate_goal_tree(&raw.to_string()).unwrap_err();
            assert!(err.to_string().contains("S1"), "{err}");
        }
    }
}
