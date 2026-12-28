//! #9693: Typed project goal tree (`.seed/goal-tree.json`), well-formedness
//! validation, result storage types, derived `done` evaluation, leaf/Issue
//! label helpers, and operator RPC wire contracts.

use std::collections::{BTreeMap, HashSet};
use std::fmt;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

/// Default relative path of a project's goal tree inside its repository.
pub const GOAL_TREE_REL_PATH: &str = ".seed/goal-tree.json";
/// Supported version of the goal tree file format.
pub const GOAL_TREE_VERSION: u32 = 1;
/// Hard size limit for `.seed/goal-tree.json` (1 MiB).
pub const GOAL_TREE_MAX_BYTES: usize = 1024 * 1024;
/// Issue label prefix that links an Issue to a goal tree leaf (`goal-leaf:<id>`).
pub const GOAL_LEAF_LABEL_PREFIX: &str = "goal-leaf:";
/// Default wall-clock timeout for one machine check job.
pub const GOAL_CHECK_DEFAULT_TIMEOUT_SECONDS: u64 = 120;
/// Minimum allowed wall-clock timeout for one machine check job.
pub const GOAL_CHECK_MIN_TIMEOUT_SECONDS: u64 = 1;
/// Maximum allowed wall-clock timeout for one machine check job.
pub const GOAL_CHECK_MAX_TIMEOUT_SECONDS: u64 = 600;
/// Maximum number of durable regression events retained per project.
pub const GOAL_TREE_MAX_EVENTS: usize = 256;
/// Maximum bytes of bounded output tail retained per machine check result.
pub const GOAL_CHECK_OUTPUT_TAIL_MAX_BYTES: usize = 4096;
/// Maximum bytes accepted for an operator's human-check answer.
pub const GOAL_ANSWER_MAX_BYTES: usize = 16 * 1024;
/// Maximum length of a node, decision, question, or source label.
pub const GOAL_LABEL_MAX_BYTES: usize = 64;
/// Maximum length of a Cargo package/bin/test/filter identifier.
pub const GOAL_IDENT_MAX_BYTES: usize = 128;
/// Maximum number of arguments on a `command` check.
pub const GOAL_COMMAND_MAX_ARGS: usize = 64;
/// Maximum length of one command program or argument string.
pub const GOAL_COMMAND_ARG_MAX_BYTES: usize = 512;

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

/// One check attached to a leaf (or advisory check on a goal).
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
        self.timeout_seconds
            .unwrap_or(GOAL_CHECK_DEFAULT_TIMEOUT_SECONDS)
    }
}

/// Typed command specification for a machine check (zero shell interpolation).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MachineCheckRun {
    CargoTest(CargoTestCheck),
    CargoBuild(CargoBuildCheck),
    Command(CommandCheck),
}

impl MachineCheckRun {
    /// Short human-readable summary for display on the goal tree page and CLI.
    #[must_use]
    pub fn summary(&self) -> String {
        match self {
            Self::CargoTest(t) => {
                let mut parts = vec!["cargo test".to_string()];
                if let Some(pkg) = &t.package {
                    parts.push(format!("-p {pkg}"));
                }
                if t.lib {
                    parts.push("--lib".into());
                }
                if let Some(bin) = &t.bin {
                    parts.push(format!("--bin {bin}"));
                }
                if let Some(test) = &t.test {
                    parts.push(format!("--test {test}"));
                }
                if let Some(filter) = &t.filter {
                    parts.push("--".into());
                    parts.push(filter.clone());
                    if t.exact {
                        parts.push("--exact".into());
                    }
                }
                parts.join(" ")
            }
            Self::CargoBuild(b) => {
                let mut parts = vec![format!("cargo {}", b.command.as_str())];
                if let Some(pkg) = &b.package {
                    parts.push(format!("-p {pkg}"));
                }
                if b.all_targets {
                    parts.push("--all-targets".into());
                }
                if b.lib {
                    parts.push("--lib".into());
                }
                if let Some(bin) = &b.bin {
                    parts.push(format!("--bin {bin}"));
                }
                if let Some(test) = &b.test {
                    parts.push(format!("--test {test}"));
                }
                parts.join(" ")
            }
            Self::Command(c) => {
                if c.args.is_empty() {
                    c.program.clone()
                } else {
                    format!("{} {}", c.program, c.args.join(" "))
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalCargoBuildCommand {
    #[default]
    Check,
    Build,
    Clippy,
}

impl GoalCargoBuildCommand {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Check => "check",
            Self::Build => "build",
            Self::Clippy => "clippy",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CargoTestCheck {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<String>,
    #[serde(default)]
    pub lib: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<String>,
    #[serde(default)]
    pub exact: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CargoBuildCheck {
    #[serde(default)]
    pub command: GoalCargoBuildCommand,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<String>,
    #[serde(default)]
    pub all_targets: bool,
    #[serde(default)]
    pub lib: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandCheck {
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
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

/// Structured validation refusal listing every malformed item with its label.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoalTreeValidationError {
    pub problems: Vec<String>,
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
        && label.len() <= GOAL_LABEL_MAX_BYTES
        && label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        && !label.starts_with('.')
        && !label.contains("..")
}

fn valid_cargo_ident(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= GOAL_IDENT_MAX_BYTES
        && !value.starts_with('-')
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':' | b'.'))
}

fn valid_command_program(program: &str) -> Result<(), &'static str> {
    if program.trim().is_empty() {
        return Err("command program must not be empty");
    }
    if program.len() > GOAL_COMMAND_ARG_MAX_BYTES {
        return Err("command program exceeds length limit");
    }
    if program
        .bytes()
        .any(|b| b == 0 || b.is_ascii_control() || b == b'\\')
    {
        return Err("command program contains forbidden control or backslash character");
    }
    if program.starts_with('/') {
        return Err("command program must be repo-relative or a bare name, not an absolute path");
    }
    for segment in program.split('/') {
        if segment == ".." {
            return Err("command program must not traverse parent directories (`..`)");
        }
    }
    Ok(())
}

fn valid_command_arg(arg: &str) -> bool {
    arg.len() <= GOAL_COMMAND_ARG_MAX_BYTES && !arg.bytes().any(|b| b == 0)
}

/// Pre-inspect raw JSON so unknown or forbidden fields (such as typed-in `done`)
/// report the offending node's label before serde's generic error obscures it.
fn precheck_raw_value(raw: &Value, problems: &mut Vec<String>) {
    const TOP_KEYS: &[&str] = &[
        "version",
        "project",
        "stage",
        "as_of",
        "record",
        "say",
        "questions",
        "goal",
        "decisions",
        "sources",
    ];
    let Some(obj) = raw.as_object() else {
        problems.push("goal tree root must be a JSON object".into());
        return;
    };
    for key in obj.keys() {
        if !TOP_KEYS.contains(&key.as_str()) {
            problems.push(format!("root: unknown field `{key}`"));
        }
    }
    if let Some(goal) = obj.get("goal") {
        precheck_node(goal, "goal", problems);
    }
    if let Some(decisions) = obj.get("decisions").and_then(Value::as_array) {
        for (idx, dec) in decisions.iter().enumerate() {
            precheck_decision(dec, idx, problems);
        }
    }
}

fn precheck_node(val: &Value, fallback: &str, problems: &mut Vec<String>) {
    const NODE_KEYS: &[&str] = &[
        "id", "intent", "holds", "depends", "issue", "checks", "children",
    ];
    let Some(obj) = val.as_object() else {
        problems.push(format!("{fallback}: node must be a JSON object"));
        return;
    };
    let label = obj
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(fallback);
    for key in obj.keys() {
        if key == "done" {
            problems.push(format!(
                "{label}: `done` is derived from check results and may not be written in the tree"
            ));
        } else if key == "status" {
            problems.push(format!(
                "{label}: node `status` is derived from check results and may not be written in the tree"
            ));
        } else if !NODE_KEYS.contains(&key.as_str()) {
            problems.push(format!("{label}: unknown field `{key}`"));
        }
    }
    if let Some(checks) = obj.get("checks").and_then(Value::as_array) {
        for (i, check) in checks.iter().enumerate() {
            let Some(cobj) = check.as_object() else {
                problems.push(format!("{label}: check #{i} must be an object"));
                continue;
            };
            match cobj.get("kind").and_then(Value::as_str) {
                Some("machine") => {
                    for key in cobj.keys() {
                        if !matches!(
                            key.as_str(),
                            "kind" | "name" | "asserts" | "run" | "timeout_seconds"
                        ) {
                            problems.push(format!(
                                "{label}: unknown field `{key}` on machine check"
                            ));
                        }
                    }
                    if cobj.get("run").is_none() {
                        problems.push(format!(
                            "{label}: machine check must specify `run` (what Seed runs)"
                        ));
                    }
                }
                Some("human") => {
                    for key in cobj.keys() {
                        if !matches!(key.as_str(), "kind" | "question") {
                            problems.push(format!(
                                "{label}: unknown field `{key}` on human check"
                            ));
                        }
                    }
                }
                Some(other) => {
                    problems.push(format!("{label}: unknown kind of check `{other}`"));
                }
                None => {
                    problems.push(format!("{label}: check is missing `kind`"));
                }
            }
        }
    }
    if let Some(children) = obj.get("children").and_then(Value::as_array) {
        for (i, child) in children.iter().enumerate() {
            let child_fallback = format!("{label}.children[{i}]");
            precheck_node(child, &child_fallback, problems);
        }
    }
}

fn precheck_decision(val: &Value, idx: usize, problems: &mut Vec<String>) {
    const DEC_KEYS: &[&str] = &[
        "id",
        "question",
        "implied_by",
        "needs",
        "status",
        "guess",
        "otherwise",
        "looked_up",
        "sources",
        "changes",
    ];
    let fallback = format!("decisions[{idx}]");
    let Some(obj) = val.as_object() else {
        problems.push(format!("{fallback}: decision must be a JSON object"));
        return;
    };
    let label = obj
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&fallback);
    for key in obj.keys() {
        if !DEC_KEYS.contains(&key.as_str()) {
            problems.push(format!("{label}: unknown field `{key}`"));
        }
    }
}

/// Parse and strictly validate a `.seed/goal-tree.json` document.
pub fn parse_and_validate_goal_tree(raw: &str) -> Result<GoalTree, GoalTreeValidationError> {
    if raw.len() > GOAL_TREE_MAX_BYTES {
        return Err(GoalTreeValidationError {
            problems: vec![format!(
                "goal tree exceeds maximum size of {GOAL_TREE_MAX_BYTES} bytes"
            )],
        });
    }
    let json_val: Value = serde_json::from_str(raw).map_err(|err| GoalTreeValidationError {
        problems: vec![format!("invalid JSON: {err}")],
    })?;
    let mut pre_problems = Vec::new();
    precheck_raw_value(&json_val, &mut pre_problems);
    if !pre_problems.is_empty() {
        return Err(GoalTreeValidationError {
            problems: pre_problems,
        });
    }

    let tree: GoalTree = serde_json::from_str(raw).map_err(|err| GoalTreeValidationError {
        problems: vec![format!("invalid goal tree structure: {err}")],
    })?;
    validate_goal_tree(&tree)?;
    Ok(tree)
}

/// Validate all well-formedness rules on a parsed `GoalTree`.
pub fn validate_goal_tree(tree: &GoalTree) -> Result<(), GoalTreeValidationError> {
    let mut problems = Vec::new();
    if tree.version != GOAL_TREE_VERSION {
        problems.push(format!(
            "version: unsupported goal tree version {} (expected {GOAL_TREE_VERSION})",
            tree.version
        ));
    }
    if is_blank(&tree.project) {
        problems.push("project: project name must not be blank".into());
    }

    let mut node_ids = HashSet::new();
    let mut decision_ids = HashSet::new();
    let mut source_ids = HashSet::new();
    let mut question_ids = HashSet::new();

    for src in &tree.sources {
        let label = if is_blank(&src.id) { "<source>" } else { &src.id };
        if !valid_label(&src.id) {
            problems.push(format!("{label}: invalid source label"));
        } else if !source_ids.insert(src.id.as_str()) {
            problems.push(format!("{}: label used twice", src.id));
        }
        if is_blank(&src.title) {
            problems.push(format!("{label}: source title must not be blank"));
        }
    }

    for dec in &tree.decisions {
        let label = if is_blank(&dec.id) {
            "<decision>"
        } else {
            &dec.id
        };
        if !valid_label(&dec.id) {
            problems.push(format!("{label}: invalid decision label"));
        } else if !decision_ids.insert(dec.id.as_str()) {
            problems.push(format!("{}: label used twice", dec.id));
        }
    }

    validate_node(&tree.goal, &decision_ids, &mut node_ids, &mut problems);

    for dec in &tree.decisions {
        let label = if is_blank(&dec.id) {
            "<decision>"
        } else {
            &dec.id
        };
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
        if dec.status != DecisionStatus::Confirmed
            && dec.guess.as_deref().is_none_or(is_blank)
        {
            problems.push(format!("{label}: a guess must say what is guessed"));
        }
        if dec.changes.is_empty() {
            problems.push(format!("{label}: changes nothing in the tree"));
        }
        for target in &dec.changes {
            if !node_ids.contains(target.as_str()) {
                problems.push(format!(
                    "{label}: changes a node that is not in the tree, {target}"
                ));
            }
        }
        for src in &dec.sources {
            if !source_ids.contains(src.as_str()) {
                problems.push(format!(
                    "{label}: cites a source that is not listed, {src}"
                ));
            }
        }
    }

    for q in &tree.questions {
        let label = if is_blank(&q.id) { "<question>" } else { &q.id };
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
                    "{label}: asks about a decision that is not listed, {dep}"
                ));
            }
        }
    }

    if problems.is_empty() {
        Ok(())
    } else {
        Err(GoalTreeValidationError { problems })
    }
}

fn validate_node<'a>(
    node: &'a GoalNode,
    decision_ids: &HashSet<&str>,
    seen_nodes: &mut HashSet<&'a str>,
    problems: &mut Vec<String>,
) {
    let label = if is_blank(&node.id) {
        "<node>"
    } else {
        node.id.as_str()
    };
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
        if issue == 0 {
            problems.push(format!("{label}: issue number must be at least 1"));
        }
        if !node.is_leaf() {
            problems.push(format!("{label}: only a leaf may carry an issue number"));
        }
    }
    if node.is_leaf() && node.checks.is_empty() {
        problems.push(format!("{label}: a leaf needs at least one check"));
    }
    for dep in &node.depends {
        if !decision_ids.contains(dep.as_str()) {
            problems.push(format!(
                "{label}: rests on a decision that is not listed, {dep}"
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
                        m.name
                    ));
                }
                if let Some(secs) = m.timeout_seconds
                    && !(GOAL_CHECK_MIN_TIMEOUT_SECONDS..=GOAL_CHECK_MAX_TIMEOUT_SECONDS)
                        .contains(&secs)
                {
                    problems.push(format!(
                        "{label}: timeout_seconds must be in {GOAL_CHECK_MIN_TIMEOUT_SECONDS}..={GOAL_CHECK_MAX_TIMEOUT_SECONDS}"
                    ));
                }
                validate_machine_run(label, &m.run, problems);
            }
            GoalCheck::Human(h) => {
                if is_blank(&h.question) {
                    problems.push(format!("{label}: a sign-off needs its question"));
                } else if !human_questions.insert(h.question.as_str()) {
                    problems.push(format!(
                        "{label}: duplicate human check question `{}`",
                        h.question
                    ));
                }
            }
        }
    }

    for child in &node.children {
        validate_node(child, decision_ids, seen_nodes, problems);
    }
}

fn validate_machine_run(label: &str, run: &MachineCheckRun, problems: &mut Vec<String>) {
    match run {
        MachineCheckRun::CargoTest(t) => {
            if let Some(pkg) = &t.package
                && !valid_cargo_ident(pkg)
            {
                problems.push(format!("{label}: invalid cargo_test package `{pkg}`"));
            }
            if let Some(test) = &t.test
                && !valid_cargo_ident(test)
            {
                problems.push(format!("{label}: invalid cargo_test test target `{test}`"));
            }
            if let Some(bin) = &t.bin
                && !valid_cargo_ident(bin)
            {
                problems.push(format!("{label}: invalid cargo_test bin target `{bin}`"));
            }
            if let Some(filter) = &t.filter
                && !valid_cargo_ident(filter)
            {
                problems.push(format!("{label}: invalid cargo_test filter `{filter}`"));
            }
            if t.exact && t.filter.is_none() {
                problems.push(format!("{label}: cargo_test exact=true requires a filter"));
            }
        }
        MachineCheckRun::CargoBuild(b) => {
            if let Some(pkg) = &b.package
                && !valid_cargo_ident(pkg)
            {
                problems.push(format!("{label}: invalid cargo_build package `{pkg}`"));
            }
            if let Some(bin) = &b.bin
                && !valid_cargo_ident(bin)
            {
                problems.push(format!("{label}: invalid cargo_build bin target `{bin}`"));
            }
            if let Some(test) = &b.test
                && !valid_cargo_ident(test)
            {
                problems.push(format!("{label}: invalid cargo_build test target `{test}`"));
            }
        }
        MachineCheckRun::Command(c) => {
            if let Err(reason) = valid_command_program(&c.program) {
                problems.push(format!("{label}: {reason}"));
            }
            if c.args.len() > GOAL_COMMAND_MAX_ARGS {
                problems.push(format!(
                    "{label}: command args exceed maximum of {GOAL_COMMAND_MAX_ARGS}"
                ));
            }
            for arg in &c.args {
                if !valid_command_arg(arg) {
                    problems.push(format!("{label}: invalid command argument"));
                }
            }
        }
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
        if self.events.len() > GOAL_TREE_MAX_EVENTS {
            let drop_count = self.events.len() - GOAL_TREE_MAX_EVENTS;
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
    pub human_answers: BTreeMap<String, HumanCheckAnswer>,
    #[serde(default)]
    pub last_derived_status: Option<GoalStatus>,
    #[serde(default)]
    pub last_derived_commit: Option<String>,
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
    #[serde(default)]
    pub commit: Option<String>,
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
                    .and_then(|s| s.human_answers.get(&h.question))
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
        tree_path: GOAL_TREE_REL_PATH.to_string(),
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
        let linked_issues: Vec<LinkedIssueSummary> = project_issues
            .iter()
            .filter(|issue| {
                node.issue == Some(issue.display_number)
                    || issue.goal_leaf.as_deref() == Some(node.id.as_str())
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
    let (_, checks) = derive_leaf_checks(node, stored.leaves.get(&node.id), current_commit);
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
            checks,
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
        let s0 = derive_snapshot(pid, "Lantern".into(), tree.clone(), &stored, "c1".into(), &[]);
        assert_eq!(s0.nodes["L1.1"].status, GoalStatus::NotRun);
        assert_eq!(s0.nodes["L1.2"].status, GoalStatus::Waiting);
        assert_eq!(s0.nodes["G0"].status, GoalStatus::NotRun);
        assert!(!s0.nodes["G0"].done);

        // Machine leaf passes at c1, human leaf still waiting -> root is waiting.
        stored.leaves.entry("L1.1".into()).or_default().machine_checks.insert(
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
        let s1 = derive_snapshot(pid, "Lantern".into(), tree.clone(), &stored, "c1".into(), &[]);
        assert!(s1.nodes["L1.1"].done);
        assert_eq!(s1.nodes["G0"].status, GoalStatus::Waiting);
        assert!(!s1.nodes["G0"].done);

        // Operator settles human leaf -> root becomes passing (done).
        stored.leaves.entry("L1.2".into()).or_default().human_answers.insert(
            "Does the greeting read well?".into(),
            HumanCheckAnswer {
                question: "Does the greeting read well?".into(),
                approved: true,
                answer: "Yes".into(),
                answered_at: Utc::now(),
                commit: Some("c1".into()),
            },
        );
        let s2 = derive_snapshot(pid, "Lantern".into(), tree.clone(), &stored, "c1".into(), &[]);
        assert!(s2.nodes["L1.2"].done);
        assert_eq!(s2.nodes["G0"].status, GoalStatus::Passing);
        assert!(s2.nodes["G0"].done);

        // Moving to commit c2 invalidates c1 machine pass -> L1.1 and G0 become not_run again.
        let s3 = derive_snapshot(pid, "Lantern".into(), tree, &stored, "c2".into(), &[]);
        assert_eq!(s3.nodes["L1.1"].status, GoalStatus::NotRun);
        assert!(!s3.nodes["L1.1"].done);
        assert_eq!(s3.nodes["G0"].status, GoalStatus::NotRun);
        assert!(!s3.nodes["G0"].done);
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
}
