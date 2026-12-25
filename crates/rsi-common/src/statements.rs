use std::collections::{BTreeMap, BTreeSet};

use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

pub const DIR: &str = "tools/statements";
pub const MAX_STATEMENTS: usize = 512;
pub const MAX_TEXT_BYTES: usize = 400;
pub const MAX_TESTS: usize = 16;
pub const MAX_DEPTH: usize = 16;
pub const IGNORE_MARKER: &str = "statement:";
pub const ISSUE_LABEL: &str = "statement";
pub const ACTOR_PREFIX: &str = "rsi:statement:";
pub const PAGE_TITLE: &str = "Statements about RSI";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Statement {
    pub id: String,
    pub parent: Option<String>,
    pub text: String,
    pub check: Check,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Check {
    Test(Vec<TestRef>),
    Probe(ProbeKind),
    Gate,
    All,
    None,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TestRef {
    pub package: String,
    pub file: String,
    pub name: String,
}

impl TestRef {
    #[must_use]
    pub fn function(&self) -> &str {
        self.name.rsplit("::").next().unwrap_or(&self.name)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeKind {
    DoorSlow,
    HubBehindRolling,
    RustGrew,
}

impl ProbeKind {
    pub const ALL: [Self; 3] = [Self::DoorSlow, Self::HubBehindRolling, Self::RustGrew];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DoorSlow => "door_slow",
            Self::HubBehindRolling => "hub_behind_rolling",
            Self::RustGrew => "rust_grew",
        }
    }

    // #8510: a deploy is a manager's act, so no worker run can make the hub current.
    #[must_use]
    pub const fn worker_can_act(self) -> bool {
        !matches!(self, Self::HubBehindRolling)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum CheckKind {
    Test,
    Probe,
    Gate,
    All,
    None,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCheck {
    kind: CheckKind,
    #[serde(default)]
    tests: Option<Vec<TestRef>>,
    #[serde(default)]
    probe: Option<ProbeKind>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawStatement {
    id: String,
    #[serde(default)]
    parent: Option<String>,
    text: String,
    check: RawCheck,
}

#[must_use]
pub fn valid_id(id: &str) -> bool {
    let mut bytes = id.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_alphanumeric())
        && id.len() <= 48
        && bytes.all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

fn valid_path(path: &str) -> bool {
    path.starts_with("crates/")
        && path.ends_with(".rs")
        && path.len() <= 200
        && !path
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
        && path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b))
}

fn valid_test(test: &TestRef) -> bool {
    !test.package.is_empty()
        && test
            .package
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
        && valid_path(&test.file)
        && crate::rolling_queue::valid_test_name(&test.name)
        && test.name.contains("::")
}

impl TryFrom<RawCheck> for Check {
    type Error = String;

    fn try_from(raw: RawCheck) -> Result<Self, String> {
        match (raw.kind, raw.tests, raw.probe) {
            (CheckKind::Test, Some(tests), None) => {
                if tests.is_empty() || tests.len() > MAX_TESTS {
                    return Err(format!("a test check names 1 to {MAX_TESTS} tests"));
                }
                if let Some(bad) = tests.iter().find(|test| !valid_test(test)) {
                    return Err(format!(
                        "test {:?} needs a package, a crates/**.rs file and a module::path::name",
                        bad.name
                    ));
                }
                let distinct: BTreeSet<&TestRef> = tests.iter().collect();
                if distinct.len() != tests.len() {
                    return Err("a test is listed twice".into());
                }
                Ok(Self::Test(tests))
            }
            (CheckKind::Probe, None, Some(probe)) => Ok(Self::Probe(probe)),
            (CheckKind::Gate, None, None) => Ok(Self::Gate),
            (CheckKind::All, None, None) => Ok(Self::All),
            (CheckKind::None, None, None) => Ok(Self::None),
            (CheckKind::Test, ..) => Err("a test check has `tests` and nothing else".into()),
            (CheckKind::Probe, ..) => Err("a probe check has `probe` and nothing else".into()),
            _ => Err("this check kind takes no other field".into()),
        }
    }
}

impl Check {
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Test(_) => "test",
            Self::Probe(_) => "probe",
            Self::Gate => "gate",
            Self::All => "all",
            Self::None => "none",
        }
    }

    #[must_use]
    pub fn describe(&self) -> String {
        match self {
            Self::Test(tests) => format!(
                "test: {} (true when the newest full QA on rolling is green at a commit where each one runs)",
                tests
                    .iter()
                    .map(|test| format!("{} {}", test.package, test.name))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Self::Probe(kind) => format!(
                "probe: {} (true while the daemon's probe of that kind finds nothing)",
                kind.as_str()
            ),
            Self::Gate => "gate: the operator's stored answer".into(),
            Self::All => "all: true when every part is true".into(),
            Self::None => "none: no check yet, so the status is unknown".into(),
        }
    }

    #[must_use]
    pub const fn real(&self) -> bool {
        matches!(self, Self::Test(_) | Self::Probe(_))
    }

    #[must_use]
    pub const fn dispatched(&self) -> bool {
        match self {
            Self::Test(_) | Self::None => true,
            Self::Probe(kind) => kind.worker_can_act(),
            Self::Gate | Self::All => false,
        }
    }

    #[must_use]
    pub fn dispatched_from_description(description: &str) -> Option<bool> {
        let description = description.trim();
        if description.starts_with("test:") || description.starts_with("none:") {
            Some(true)
        } else if description.starts_with("gate:") || description.starts_with("all:") {
            Some(false)
        } else if let Some(rest) = description.strip_prefix("probe:") {
            let name = rest.split_whitespace().next()?;
            ProbeKind::ALL
                .into_iter()
                .find(|kind| kind.as_str() == name)
                .map(ProbeKind::worker_can_act)
        } else {
            None
        }
    }
}

/// # Errors
/// The reason the text is not one statement.
pub fn parse_one(text: &str) -> Result<Statement, String> {
    let raw: RawStatement = serde_json::from_str(text).map_err(|error| error.to_string())?;
    statement(raw)
}

fn statement(raw: RawStatement) -> Result<Statement, String> {
    if !valid_id(&raw.id) {
        return Err(format!("id {:?} is not [A-Za-z0-9][A-Za-z0-9._-]*", raw.id));
    }
    if raw
        .parent
        .as_deref()
        .is_some_and(|parent| !valid_id(parent))
    {
        return Err(format!("{}: parent is not a statement id", raw.id));
    }
    let text = raw.text.trim();
    if text.is_empty() || text.len() > MAX_TEXT_BYTES || text.chars().any(char::is_control) {
        return Err(format!(
            "{}: text is 1 to {MAX_TEXT_BYTES} bytes on one line",
            raw.id
        ));
    }
    let check = Check::try_from(raw.check).map_err(|error| format!("{}: {error}", raw.id))?;
    Ok(Statement {
        id: raw.id,
        parent: raw.parent,
        text: text.to_owned(),
        check,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Phi {
    statements: Vec<Statement>,
    parts: BTreeMap<String, Vec<String>>,
}

impl Phi {
    /// # Errors
    /// The first rule the set breaks.
    pub fn new(mut statements: Vec<Statement>) -> Result<Self, String> {
        if statements.len() > MAX_STATEMENTS {
            return Err(format!("more than {MAX_STATEMENTS} statements"));
        }
        statements.sort_by(|a, b| a.id.cmp(&b.id));
        let mut folded = BTreeSet::new();
        for statement in &statements {
            if !folded.insert(statement.id.to_ascii_lowercase()) {
                return Err(format!("{}: the id is used twice", statement.id));
            }
        }
        let by_id: BTreeMap<&str, &Statement> = statements
            .iter()
            .map(|statement| (statement.id.as_str(), statement))
            .collect();
        let mut parts: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for statement in &statements {
            let Some(parent) = statement.parent.as_deref() else {
                continue;
            };
            let Some(found) = by_id.get(parent) else {
                return Err(format!(
                    "{}: parent {parent} is not a statement",
                    statement.id
                ));
            };
            if found.check != Check::All {
                return Err(format!(
                    "{}: parent {parent} must have the check `all`",
                    statement.id
                ));
            }
            parts
                .entry(parent.to_owned())
                .or_default()
                .push(statement.id.clone());
        }
        for statement in &statements {
            if statement.check == Check::All && !parts.contains_key(&statement.id) {
                return Err(format!("{}: the check `all` needs a part", statement.id));
            }
            let mut seen = BTreeSet::from([statement.id.as_str()]);
            let mut at = statement.parent.as_deref();
            while let Some(parent) = at {
                if !seen.insert(parent) {
                    return Err(format!("{}: its parents form a cycle", statement.id));
                }
                if seen.len() > MAX_DEPTH + 1 {
                    return Err(format!(
                        "{}: more than {MAX_DEPTH} levels below a root",
                        statement.id
                    ));
                }
                at = by_id.get(parent).and_then(|found| found.parent.as_deref());
            }
        }
        Ok(Self { statements, parts })
    }

    /// # Errors
    /// The first statement that does not parse, or the first rule the set breaks.
    pub fn parse_stream(blobs: &str) -> Result<Self, String> {
        let mut statements = Vec::new();
        for raw in serde_json::Deserializer::from_str(blobs).into_iter::<RawStatement>() {
            statements.push(statement(raw.map_err(|error| error.to_string())?)?);
        }
        Self::new(statements)
    }

    #[must_use]
    pub fn statements(&self) -> &[Statement] {
        &self.statements
    }

    #[must_use]
    pub fn get(&self, id: &str) -> Option<&Statement> {
        self.statements.iter().find(|statement| statement.id == id)
    }

    #[must_use]
    pub fn parts(&self, id: &str) -> &[String] {
        self.parts.get(id).map_or(&[], Vec::as_slice)
    }

    fn leaves<'a>(&'a self, id: &'a str, found: &mut Vec<&'a Statement>) {
        let parts = self.parts(id);
        if parts.is_empty() {
            found.extend(self.get(id));
        }
        for part in parts {
            self.leaves(part, found);
        }
    }

    /// #9411: `(leaves without a test or probe, all leaves)` below a statement, itself included when it has no parts.
    #[must_use]
    pub fn unchecked_leaves(&self, id: &str) -> (usize, usize) {
        let mut found = Vec::new();
        self.leaves(id, &mut found);
        let unchecked = found.iter().filter(|leaf| !leaf.check.real()).count();
        (unchecked, found.len())
    }

    /// #9411: a split, of a root or of a part, none of whose leaves has a test or probe; a gate records an answer and measures nothing.
    #[must_use]
    pub fn unchecked_splits(&self) -> Vec<&Statement> {
        self.statements
            .iter()
            .filter(|statement| {
                statement.check == Check::All
                    && matches!(self.unchecked_leaves(&statement.id), (none, all) if none == all)
            })
            .collect()
    }

    #[must_use]
    pub fn tests(&self) -> Vec<&TestRef> {
        self.statements
            .iter()
            .filter_map(|statement| match &statement.check {
                Check::Test(tests) => Some(tests.iter()),
                _ => None,
            })
            .flatten()
            .collect()
    }
}

#[must_use]
pub fn issue_id(project: Uuid, statement: &str) -> Uuid {
    Uuid::new_v5(&project, format!("statement:{statement}").as_bytes())
}

#[must_use]
pub fn page_item_id(project: Uuid) -> Uuid {
    Uuid::new_v5(&project, b"statements-page")
}

#[must_use]
pub fn actor_label(statement: &str) -> String {
    format!("{ACTOR_PREFIX}{statement}")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    True,
    False,
    Unknown,
}

impl Status {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::True => "true",
            Self::False => "false",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    pub status: Status,
    pub why: String,
}

impl Verdict {
    #[must_use]
    pub fn new(status: Status, why: impl Into<String>) -> Self {
        Self {
            status,
            why: why.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QaReceipt {
    pub sha: String,
    pub passed: bool,
    pub failing: BTreeSet<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Site {
    Absent,
    Ignored,
    Runnable,
    Unreadable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Run {
    Runs,
    Ignored(String),
    Unjudged(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestSite {
    pub module: Vec<String>,
    pub run: Run,
}

#[cfg(feature = "rust-syntax")]
mod reader;
#[cfg(feature = "rust-syntax")]
pub use reader::{mount_run, site, test_sites};

fn short(sha: &str) -> &str {
    sha.get(..10).unwrap_or(sha)
}

// #8510: R1, true only where a green full QA ran the test's package at a commit the test was runnable in.
#[must_use]
pub fn test_verdict(
    test: &TestRef,
    at_tip: Site,
    receipts: &[QaReceipt],
    at_receipt: impl Fn(&str) -> Site,
) -> Verdict {
    let name = &test.name;
    match at_tip {
        Site::Absent => {
            return Verdict::new(
                Status::False,
                format!("{name} is not in {} at the tip of rolling", test.file),
            );
        }
        Site::Ignored => {
            return Verdict::new(
                Status::False,
                format!("{name} is ignored at the tip of rolling, so no run can pass it"),
            );
        }
        Site::Unreadable => {
            return Verdict::new(
                Status::Unknown,
                format!(
                    "{name} is not one test in {} at the tip whose attributes the daemon can judge",
                    test.file
                ),
            );
        }
        Site::Runnable => {}
    }
    let Some(newest) = receipts.first() else {
        return Verdict::new(Status::Unknown, "no full-QA receipt on rolling yet");
    };
    let at = short(&newest.sha);
    if newest.failing.contains(name) {
        return if receipts
            .get(1)
            .is_some_and(|older| older.failing.contains(name))
        {
            Verdict::new(
                Status::False,
                format!("{name} failed in the newest two full-QA runs (newest at {at})"),
            )
        } else {
            Verdict::new(
                Status::Unknown,
                format!("{name} failed in the full QA at {at}; a second run decides"),
            )
        };
    }
    if !newest.passed {
        return Verdict::new(
            Status::Unknown,
            format!(
                "the full QA at {at} is red and cannot show that {} ran",
                test.package
            ),
        );
    }
    match at_receipt(&newest.sha) {
        Site::Runnable => Verdict::new(
            Status::True,
            format!("{name} ran in the green full QA at {at}"),
        ),
        _ => Verdict::new(
            Status::Unknown,
            format!("the green full QA at {at} is older than the runnable test or its check"),
        ),
    }
}

#[must_use]
pub fn combine(parts: impl IntoIterator<Item = Verdict>) -> Verdict {
    let mut unknown: Option<Verdict> = None;
    let mut reasons = Vec::new();
    for verdict in parts {
        match verdict.status {
            Status::False => return verdict,
            Status::Unknown => unknown = unknown.or(Some(verdict)),
            Status::True => reasons.push(verdict.why),
        }
    }
    unknown.unwrap_or_else(|| Verdict::new(Status::True, reasons.join("; ")))
}

pub trait Facts {
    fn test(&self, statement: &Statement, test: &TestRef) -> Verdict;
    fn probe(&self, kind: ProbeKind) -> Verdict;
    fn gate(&self, statement: &str) -> Verdict;
}

#[must_use]
pub fn statuses(phi: &Phi, facts: &impl Facts) -> BTreeMap<String, Verdict> {
    fn of(
        phi: &Phi,
        facts: &impl Facts,
        statement: &Statement,
        done: &mut BTreeMap<String, Verdict>,
    ) -> Verdict {
        if let Some(found) = done.get(&statement.id) {
            return found.clone();
        }
        let verdict = match &statement.check {
            Check::Test(tests) => combine(tests.iter().map(|test| facts.test(statement, test))),
            Check::Probe(kind) => facts.probe(*kind),
            Check::Gate => facts.gate(&statement.id),
            Check::None => Verdict::new(Status::Unknown, "no check yet"),
            Check::All => {
                let parts: Vec<(String, Verdict)> = phi
                    .parts(&statement.id)
                    .iter()
                    .filter_map(|part| phi.get(part))
                    .map(|part| (part.id.clone(), of(phi, facts, part, done)))
                    .collect();
                let named = |status: Status| {
                    parts
                        .iter()
                        .filter(|(_, verdict)| verdict.status == status)
                        .map(|(id, _)| id.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                let (no, open) = (named(Status::False), named(Status::Unknown));
                if !no.is_empty() {
                    Verdict::new(Status::False, format!("false parts: {no}"))
                } else if !open.is_empty() {
                    Verdict::new(Status::Unknown, format!("parts not known: {open}"))
                } else {
                    Verdict::new(Status::True, "every part is true")
                }
            }
        };
        done.insert(statement.id.clone(), verdict.clone());
        verdict
    }
    let mut done = BTreeMap::new();
    for statement in phi.statements() {
        of(phi, facts, statement, &mut done);
    }
    done
}

#[must_use]
pub fn weights(phi: &Phi, reports: &BTreeMap<String, u64>) -> BTreeMap<String, u64> {
    fn of(phi: &Phi, reports: &BTreeMap<String, u64>, id: &str) -> u64 {
        reports.get(id).copied().unwrap_or(0)
            + phi
                .parts(id)
                .iter()
                .map(|part| of(phi, reports, part))
                .sum::<u64>()
    }
    phi.statements()
        .iter()
        .map(|statement| (statement.id.clone(), of(phi, reports, &statement.id)))
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Act {
    pub number: i64,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub statement: Statement,
    pub verdict: Verdict,
    pub weight: u64,
    pub act: Option<Act>,
}

fn clip(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let mut end = max.saturating_sub(3);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &text[..end])
}

// #9431: the leaf statements below a row, split into the ones with no check at all and the ones whose check is a gate, counted from the rows themselves.
fn leaves_below(rows: &[Row], id: &str) -> (usize, usize, usize) {
    let parts: Vec<&Row> = rows
        .iter()
        .filter(|row| row.statement.parent.as_deref() == Some(id))
        .collect();
    if parts.is_empty() {
        let mut none = 0;
        let mut gate = 0;
        for row in rows.iter().filter(|row| row.statement.id == id) {
            match row.statement.check {
                Check::None => none += 1,
                Check::Gate => gate += 1,
                _ => {}
            }
        }
        return (none, gate, 1);
    }
    parts.iter().fold((0, 0, 0), |(none, gate, all), part| {
        let (n, g, a) = leaves_below(rows, &part.statement.id);
        (none + n, gate + g, all + a)
    })
}

const EXPLANATION_MAX: usize = 600;

// #9411: the count and the Work reference stay whole; the statement text and the reason are clipped to the room left.
fn explanation(rows: &[Row], row: &Row) -> String {
    let act = row.act.as_ref().map_or_else(
        || "no Issue yet".to_owned(),
        |act| format!("#{} {}", act.number, act.status),
    );
    let below = if row.statement.check == Check::All {
        let (none, gate, all) = leaves_below(rows, &row.statement.id);
        format!("\nNo test or probe yet: none {none}, gate {gate} of {all} leaf statements below")
    } else {
        String::new()
    };
    let tail = format!(
        "\nCheck: {}{below}\nWeight: {} reports. Work: {act}",
        row.statement.check.kind(),
        row.weight,
    );
    let head = format!(
        "{}\nStatus: {}. {}",
        row.statement.text,
        row.verdict.status.as_str(),
        row.verdict.why,
    );
    format!(
        "{}{tail}",
        clip(&head, EXPLANATION_MAX.saturating_sub(tail.len()))
    )
}

// Format: a graph3d Canvas object; groups false | true | unknown; one node per statement; one edge parent -> part.
#[must_use]
pub fn page_graph(rows: &[Row]) -> Value {
    let count = |status: Status| {
        rows.iter()
            .filter(|row| row.verdict.status == status)
            .count()
    };
    let groups: Vec<Value> = [
        (Status::False, "False today"),
        (Status::True, "True"),
        (Status::Unknown, "Not known yet"),
    ]
    .into_iter()
    .map(|(status, label)| json!({"id": status.as_str(), "label": format!("{label} ({})", count(status))}))
    .collect();
    let roots: Vec<&Row> = rows
        .iter()
        .filter(|row| row.statement.parent.is_none())
        .collect();
    let mut position: BTreeMap<&str, [f64; 3]> = BTreeMap::new();
    let columns = roots.len().max(1).isqrt().max(1);
    for (index, root) in roots.iter().enumerate() {
        let at = [
            (index % columns) as f64 * 400.0,
            0.0,
            (index / columns) as f64 * 400.0,
        ];
        position.insert(&root.statement.id, at);
        place_parts(rows, &root.statement.id, at, 1, &mut position);
    }
    let nodes: Vec<Value> = rows
        .iter()
        .map(|row| {
            json!({
                "id": row.statement.id,
                "label": clip(&format!("{} {}", row.statement.id, row.statement.text), 160),
                "position": position.get(row.statement.id.as_str()).copied().unwrap_or([0.0; 3]),
                "group": row.verdict.status.as_str(),
                "explanation": explanation(rows, row),
                "path": format!("{DIR}/{}.json", row.statement.id),
            })
        })
        .collect();
    let edges: Vec<Value> = rows
        .iter()
        .filter_map(|row| {
            row.statement
                .parent
                .as_ref()
                .map(|parent| json!({"source": parent, "target": row.statement.id}))
        })
        .collect();
    json!({"version": 1, "groups": groups, "nodes": nodes, "edges": edges})
}

fn place_parts<'a>(
    rows: &'a [Row],
    parent: &str,
    at: [f64; 3],
    depth: u32,
    position: &mut BTreeMap<&'a str, [f64; 3]>,
) {
    let parts: Vec<&Row> = rows
        .iter()
        .filter(|row| row.statement.parent.as_deref() == Some(parent))
        .collect();
    let radius = 150.0 / f64::from(depth);
    for (index, part) in parts.iter().enumerate() {
        let angle = std::f64::consts::TAU * index as f64 / parts.len() as f64;
        let here = [
            at[0] + radius * angle.cos(),
            at[1] - 140.0,
            at[2] + radius * angle.sin(),
        ];
        position.insert(&part.statement.id, here);
        place_parts(rows, &part.statement.id, here, depth + 1, position);
    }
}

// #8510: S8, the page is one Canvas item with a fixed id, rendered from the rows when read.
#[must_use]
pub fn page_item(
    project: Uuid,
    rows: &[Row],
    computed_at: &str,
) -> Option<(crate::canvas::CanvasItemV1, Vec<u8>)> {
    if rows.is_empty() {
        return None;
    }
    let count = |status: Status| {
        rows.iter()
            .filter(|row| row.verdict.status == status)
            .count()
    };
    let title = format!(
        "{PAGE_TITLE}: {} true, {} false, {} not known",
        count(Status::True),
        count(Status::False),
        count(Status::Unknown),
    );
    let id = page_item_id(project);
    let canvas = crate::canvas::ValidatedCanvas::from_value(&json!({
        "idempotency_key": id,
        "title": title,
        "kind": "graph3d",
        "content": page_graph(rows),
    }))
    .ok()?;
    let kind = canvas.kind();
    Some((
        crate::canvas::CanvasItemV1 {
            id,
            project_id: project,
            source_session_id: Uuid::nil(),
            issue_id: None,
            title: canvas.title().to_owned(),
            kind,
            version: 1,
            content_type: kind.content_type().into(),
            byte_length: u32::try_from(canvas.payload().len()).ok()?,
            sha256: canvas.sha256().to_owned(),
            created_at: computed_at.to_owned(),
        },
        canvas.payload().to_vec(),
    ))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn test_ref() -> TestRef {
        TestRef {
            package: "rsid-topology".into(),
            file: "crates/rsid-topology/src/topology/retry.rs".into(),
            name: "topology::retry::tests::every_class_has_a_row".into(),
        }
    }

    fn receipt(sha: &str, passed: bool, failing: &[&str]) -> QaReceipt {
        QaReceipt {
            sha: sha.into(),
            passed,
            failing: failing.iter().map(|name| (*name).to_owned()).collect(),
        }
    }

    #[test]
    fn a_check_is_a_closed_enum_and_names_nothing_to_run_8510() {
        let ok = r#"{"id":"P2","parent":"F2","text":"A stuck run is tried again.","check":{"kind":"probe","probe":"door_slow"}}"#;
        assert_eq!(
            parse_one(ok).unwrap().check,
            Check::Probe(ProbeKind::DoorSlow)
        );
        for refused in [
            r#"{"id":"a","text":"t","check":{"kind":"shell"}}"#,
            r#"{"id":"a","text":"t","check":{"kind":"none","command":"rm -rf /"}}"#,
            r#"{"id":"a","text":"t","check":{"kind":"probe","probe":"anything"}}"#,
            r#"{"id":"a","text":"t","check":{"kind":"probe","probe":"door_slow","tests":[]}}"#,
            r#"{"id":"a","text":"t","check":{"kind":"test","tests":[]}}"#,
            r#"{"id":"a","text":"t","check":{"kind":"all","probe":"door_slow"}}"#,
            r#"{"id":"a","text":"t","check":{"kind":"none"},"run":"x"}"#,
            r#"{"id":"../a","text":"t","check":{"kind":"none"}}"#,
            r#"{"id":"a","text":"t","check":{"kind":"test","tests":[{"package":"p","file":"/etc/passwd","name":"a::b"}]}}"#,
        ] {
            assert!(parse_one(refused).is_err(), "{refused}");
        }
    }

    #[test]
    fn a_parent_is_the_and_of_its_parts_and_nothing_else_8510() {
        let parse = |texts: &[&str]| Phi::parse_stream(&texts.join("\n"));
        let part = r#"{"id":"b","parent":"a","text":"t","check":{"kind":"none"}}"#;
        assert!(parse(&[r#"{"id":"a","text":"t","check":{"kind":"all"}}"#, part]).is_ok());
        for (refused, why) in [
            (
                vec![r#"{"id":"a","text":"t","check":{"kind":"none"}}"#, part],
                "must have the check `all`",
            ),
            (
                vec![r#"{"id":"a","text":"t","check":{"kind":"all"}}"#],
                "needs a part",
            ),
            (vec![part], "is not a statement"),
            (
                vec![
                    r#"{"id":"A","text":"t","check":{"kind":"none"}}"#,
                    r#"{"id":"a","text":"t","check":{"kind":"none"}}"#,
                ],
                "used twice",
            ),
        ] {
            let error = parse(&refused).unwrap_err();
            assert!(error.contains(why), "{error}");
        }
    }

    struct Fixed(Status);

    impl Facts for Fixed {
        fn test(&self, _: &Statement, _: &TestRef) -> Verdict {
            Verdict::new(self.0, "test")
        }
        fn probe(&self, _: ProbeKind) -> Verdict {
            Verdict::new(Status::True, "probe")
        }
        fn gate(&self, _: &str) -> Verdict {
            Verdict::new(Status::Unknown, "gate")
        }
    }

    #[test]
    fn status_is_computed_down_the_tree_8510() {
        let phi = Phi::parse_stream(
            r#"{"id":"a","text":"t","check":{"kind":"all"}}
               {"id":"b","parent":"a","text":"t","check":{"kind":"probe","probe":"rust_grew"}}
               {"id":"c","parent":"a","text":"t","check":{"kind":"test","tests":[{"package":"p","file":"crates/p/src/a.rs","name":"a::t"}]}}
               {"id":"d","text":"t","check":{"kind":"none"}}"#,
        )
        .unwrap();
        let of = |test: Status| statuses(&phi, &Fixed(test));
        assert_eq!(of(Status::True)["a"].status, Status::True);
        assert_eq!(of(Status::Unknown)["a"].status, Status::Unknown);
        let no = of(Status::False);
        assert_eq!(no["a"].status, Status::False);
        assert!(no["a"].why.contains('c'), "{}", no["a"].why);
        assert_eq!(no["d"].status, Status::Unknown);
    }

    #[test]
    fn r1_a_test_is_true_only_where_a_green_full_qa_ran_it_8510() {
        let test = test_ref();
        let name = test.name.as_str();
        let runnable = |_: &str| Site::Runnable;
        let verdict = |tip, receipts: &[QaReceipt]| test_verdict(&test, tip, receipts, runnable);

        assert_eq!(verdict(Site::Runnable, &[]).status, Status::Unknown);
        assert_eq!(
            verdict(Site::Runnable, &[receipt("a1", true, &[])]).status,
            Status::True
        );
        let red_elsewhere = [
            receipt("b2", false, &["other::test"]),
            receipt("a1", true, &[]),
        ];
        let unknown = verdict(Site::Runnable, &red_elsewhere);
        assert_eq!(unknown.status, Status::Unknown);
        assert!(unknown.why.contains("cannot show"), "{}", unknown.why);

        let once = [receipt("b2", false, &[name]), receipt("a1", true, &[])];
        assert_eq!(verdict(Site::Runnable, &once).status, Status::Unknown);
        let twice = [receipt("c3", false, &[name]), receipt("b2", false, &[name])];
        assert_eq!(verdict(Site::Runnable, &twice).status, Status::False);

        for tip in [Site::Absent, Site::Ignored] {
            assert_eq!(
                verdict(tip, &[receipt("a1", true, &[])]).status,
                Status::False
            );
        }
        let before_it_ran =
            test_verdict(&test, Site::Runnable, &[receipt("a1", true, &[])], |_| {
                Site::Ignored
            });
        assert_eq!(before_it_ran.status, Status::Unknown);
    }

    #[test]
    fn x7_a_chain_past_the_depth_cap_is_refused_and_the_deepest_page_fits_the_canvas_8510() {
        let chain = |levels: usize| {
            let row = |level: usize| Statement {
                id: format!("s{level}"),
                parent: level.checked_sub(1).map(|above| format!("s{above}")),
                text: "t".into(),
                check: if level == levels {
                    Check::None
                } else {
                    Check::All
                },
            };
            Phi::new((0..=levels).map(row).collect())
        };
        let refused = chain(MAX_DEPTH + 1).unwrap_err();
        assert!(refused.contains("levels below a root"), "{refused}");

        let mut rows: Vec<Row> = Vec::new();
        for statement in chain(MAX_DEPTH).unwrap().statements() {
            rows.push(Row {
                statement: statement.clone(),
                verdict: Verdict::new(Status::Unknown, "no check yet"),
                weight: 0,
                act: None,
            });
        }
        while rows.len() < MAX_STATEMENTS {
            let mut root = rows[0].clone();
            root.statement.id = format!("root{}", rows.len());
            root.statement.parent = None;
            rows.push(root);
        }
        let at = "2026-01-01T00:00:00.000000000Z";
        assert!(page_item(Uuid::new_v4(), &rows, at).is_some());
    }

    #[test]
    fn weight_is_summed_up_the_tree_and_the_page_is_a_valid_graph_8510() {
        let phi = Phi::parse_stream(
            r#"{"id":"a","text":"The parent.","check":{"kind":"all"}}
               {"id":"b","parent":"a","text":"A part.","check":{"kind":"none"}}
               {"id":"c","parent":"a","text":"Another part.","check":{"kind":"none"}}"#,
        )
        .unwrap();
        let reports = BTreeMap::from([
            ("a".to_owned(), 1),
            ("b".to_owned(), 2),
            ("c".to_owned(), 4),
        ]);
        let weight = weights(&phi, &reports);
        assert_eq!((weight["a"], weight["b"], weight["c"]), (7, 2, 4));

        let rows: Vec<Row> = phi
            .statements()
            .iter()
            .map(|statement| Row {
                statement: statement.clone(),
                verdict: Verdict::new(Status::Unknown, "no check yet"),
                weight: weight[&statement.id],
                act: (statement.id == "b").then(|| Act {
                    number: 12,
                    status: "Open".into(),
                }),
            })
            .collect();
        let graph = page_graph(&rows);
        let canvas = crate::canvas::ValidatedCanvas::from_value(&json!({
            "idempotency_key": Uuid::new_v4(),
            "title": PAGE_TITLE,
            "kind": "graph3d",
            "content": graph,
        }))
        .expect("the page is a graph3d object the Canvas accepts");
        let text = String::from_utf8(canvas.payload().to_vec()).unwrap();
        assert!(text.contains("#12 Open"), "{text}");
        assert!(text.contains("Not known yet (3)"), "{text}");
        assert_eq!(graph["edges"].as_array().unwrap().len(), 2);
    }

    fn tree(lines: &[(&str, Option<&str>, &str)]) -> Phi {
        Phi::new(
            lines
                .iter()
                .map(|(id, parent, kind)| Statement {
                    id: (*id).into(),
                    parent: parent.map(str::to_owned),
                    text: "t".into(),
                    check: match *kind {
                        "all" => Check::All,
                        "gate" => Check::Gate,
                        "probe" => Check::Probe(ProbeKind::DoorSlow),
                        _ => Check::None,
                    },
                })
                .collect(),
        )
        .unwrap()
    }

    fn rows_of(phi: &Phi, why: &str) -> Vec<Row> {
        phi.statements()
            .iter()
            .map(|statement| Row {
                statement: statement.clone(),
                verdict: Verdict::new(Status::Unknown, why),
                weight: 0,
                act: None,
            })
            .collect()
    }

    fn explained(graph: &Value, id: &str) -> String {
        graph["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|node| node["id"] == id)
            .unwrap()["explanation"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    #[test]
    fn a_split_with_no_test_or_probe_below_it_is_found_whether_root_or_part_9411() {
        let root = tree(&[
            ("r", None, "all"),
            ("a", Some("r"), "none"),
            ("b", Some("r"), "none"),
        ]);
        let found = |phi: &Phi| -> Vec<String> {
            phi.unchecked_splits()
                .iter()
                .map(|statement| statement.id.clone())
                .collect()
        };
        assert_eq!(found(&root), ["r"], "a none root split into none parts");
        assert_eq!(root.unchecked_leaves("r"), (2, 2));

        let again = tree(&[
            ("r", None, "all"),
            ("a", Some("r"), "all"),
            ("a1", Some("a"), "none"),
            ("a2", Some("a"), "none"),
            ("b", Some("r"), "probe"),
        ]);
        assert_eq!(found(&again), ["a"]);
        assert_eq!(again.unchecked_leaves("r"), (2, 3));

        let gated = tree(&[
            ("r", None, "all"),
            ("a", Some("r"), "none"),
            ("b", Some("r"), "gate"),
        ]);
        assert_eq!(found(&gated), ["r"], "a gate is not a test or a probe");

        let checked = tree(&[
            ("r", None, "all"),
            ("a", Some("r"), "all"),
            ("a1", Some("a"), "none"),
            ("a2", Some("a"), "probe"),
            ("b", Some("r"), "none"),
        ]);
        assert!(checked.unchecked_splits().is_empty());
        assert_eq!(checked.unchecked_leaves("r"), (2, 3));
    }

    #[test]
    fn the_page_says_how_many_none_and_gate_leaves_are_below_a_parent_9431() {
        let phi = tree(&[
            ("r", None, "all"),
            ("a", Some("r"), "all"),
            ("a1", Some("a"), "none"),
            ("a2", Some("a"), "gate"),
            ("b", Some("r"), "probe"),
        ]);
        let graph = page_graph(&rows_of(&phi, "no check yet"));
        let root = explained(&graph, "r");
        assert!(
            root.contains("No test or probe yet: none 1, gate 1 of 3 leaf statements below"),
            "{root}"
        );
        let part = explained(&graph, "a");
        assert!(
            part.contains("No test or probe yet: none 1, gate 1 of 2 leaf statements below"),
            "{part}"
        );
        assert!(!explained(&graph, "b").contains("leaf statements below"));

        let splits: Vec<&str> = phi
            .unchecked_splits()
            .iter()
            .map(|statement| statement.id.as_str())
            .collect();
        assert_eq!(
            splits,
            ["a"],
            "a gate leaves a split without a test or probe"
        );
        assert_eq!(phi.unchecked_leaves("r"), (2, 3));
    }

    #[test]
    fn a_long_row_keeps_its_count_and_its_work_issue_whole_9411() {
        let (a, b) = ("a".repeat(48), "b".repeat(48));
        let phi = tree(&[
            ("r", None, "all"),
            (a.as_str(), Some("r"), "none"),
            (b.as_str(), Some("r"), "none"),
        ]);
        let mut rows = rows_of(&phi, &"w".repeat(300));
        let root = rows.iter_mut().find(|row| row.statement.id == "r").unwrap();
        root.statement.text = "x".repeat(400);
        root.weight = 7;
        root.act = Some(Act {
            number: 9411,
            status: "Open".to_owned(),
        });
        let graph = page_graph(&rows);
        let text = explained(&graph, "r");
        assert!(
            text.len() <= EXPLANATION_MAX,
            "{} bytes: {text}",
            text.len()
        );
        assert!(
            text.contains("No test or probe yet: none 2, gate 0 of 2 leaf statements below"),
            "{text}"
        );
        assert!(
            text.ends_with("Weight: 7 reports. Work: #9411 Open"),
            "{text}"
        );
        assert!(text.contains("..."), "{text}");
    }

    #[test]
    fn check_dispatched_round_trips_through_its_header_description_9272() {
        let test = TestRef {
            package: "rsid".into(),
            file: "crates/rsid/src/lib.rs".into(),
            name: "a::b".into(),
        };
        let cases = [
            Check::Test(vec![test]),
            Check::Probe(ProbeKind::DoorSlow),
            Check::Probe(ProbeKind::HubBehindRolling),
            Check::Probe(ProbeKind::RustGrew),
            Check::Gate,
            Check::All,
            Check::None,
        ];
        for check in cases {
            assert_eq!(
                Check::dispatched_from_description(&check.describe()),
                Some(check.dispatched()),
                "{check:?}"
            );
        }
        assert_eq!(Check::dispatched_from_description("probe: unknown"), None);
        assert_eq!(Check::dispatched_from_description("not written"), None);
    }
}
