//! Standing directives (#2649, #3736): durable, scope-keyed instructions that
//! outlive every manager seat rotation.
//!
//! A directive such as "keep the hub busy overnight and send ONE morning
//! summary" used to live only in handoff prose, retyped by each successor seat,
//! so every rotation was a lossy copy. The daemon now holds it as state on the
//! manager scope (a project, an area or a portfolio node), not on a session:
//!
//! - every seat of that scope receives the active directives verbatim in its
//!   authority-catalog guidance, and a context-cap successor receives them in
//!   its launch prompt, with no handoff text involved;
//! - `AgentManagerOverview` / `AgentGlobalOverview` list them with author,
//!   provenance and timestamp (the node's own, and one list per covered
//!   project);
//! - only an operator-attributed path writes them: the operator
//!   (`StandingDirectiveSet`, `StandingDirectiveClear`, `StandingDirectiveList`,
//!   all operator-only and outside `AGENT_VERBS`), or a parent manager relaying
//!   an operator instruction to a scope strictly below its own through
//!   `AgentStandingDirective`, which must carry provenance;
//! - a manager may also write its own standing ruling for a scope strictly
//!   below its own (#3736, `kind: manager`): the author is its seat, the
//!   provenance carries the reserved `manager:<node>` mark and every
//!   reader sees it labelled manager-authored, never as operator words;
//! - a directive may expire ("while away overnight") or be cleared; both leave
//!   the row in place (audit), only an active directive is delivered.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::manager_tier_routing::ManagerNodeRefV1;

/// Exact, case-sensitive OR selection over stored Issue labels. This is an
/// internal metadata primitive; no directive request accepts it yet.
/// Construction and deserialization share validation and canonical ordering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IssueLabelConditionV1 {
    labels_any: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawIssueLabelConditionV1 {
    labels_any: Vec<String>,
}

impl<'de> Deserialize<'de> for IssueLabelConditionV1 {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Object;

        impl<'de> serde::de::Visitor<'de> for Object {
            type Value = IssueLabelConditionV1;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an Issue label condition object")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<Self::Value, A::Error> {
                let raw = RawIssueLabelConditionV1::deserialize(
                    serde::de::value::MapAccessDeserializer::new(map),
                )?;
                IssueLabelConditionV1::new(raw.labels_any).map_err(serde::de::Error::custom)
            }
        }

        // A derived struct decoder also accepts positional sequences. Metadata
        // requires an object; only map input reaches the shared label validator.
        deserializer.deserialize_map(Object)
    }
}

impl IssueLabelConditionV1 {
    /// Require 1..=32 distinct nonblank labels of at most 128 UTF-8 bytes,
    /// without NUL. Preserve label bytes; sort and deduplicate identity only.
    pub fn new(mut labels_any: Vec<String>) -> Result<Self, &'static str> {
        if labels_any
            .iter()
            .any(|label| label.trim().is_empty() || label.len() > 128 || label.contains('\0'))
        {
            return Err("invalid Issue label condition: invalid label");
        }
        labels_any.sort();
        labels_any.dedup();
        if !(1..=32).contains(&labels_any.len()) {
            return Err("invalid Issue label condition: expected 1..=32 distinct labels");
        }
        Ok(Self { labels_any })
    }

    #[must_use]
    pub fn labels_any(&self) -> &[String] {
        &self.labels_any
    }

    /// A nonmatch is explicit false, including an Issue with no labels.
    #[must_use]
    pub fn matches<'a>(&self, labels: impl IntoIterator<Item = &'a str>) -> bool {
        labels.into_iter().any(|label| {
            self.labels_any
                .binary_search_by(|candidate| candidate.as_str().cmp(label))
                .is_ok()
        })
    }
}

/// The operator-only directive RPCs (never in an agent catalog).
pub const STANDING_DIRECTIVE_OPERATOR_METHODS: [&str; 4] = [
    "StandingDirectiveSet",
    "StandingDirectiveUpdate",
    "StandingDirectiveClear",
    "StandingDirectiveList",
];

/// Longest directive text (bytes). Eight of them fit in one seat prompt.
pub const STANDING_DIRECTIVE_MAX_TEXT_BYTES: usize = 2048;
/// Longest provenance note (bytes).
pub const STANDING_DIRECTIVE_MAX_PROVENANCE_BYTES: usize = 512;
/// Longest idempotency key (bytes).
pub const STANDING_DIRECTIVE_MAX_KEY_BYTES: usize = 128;
/// Most active directives one scope may hold.
pub const STANDING_DIRECTIVE_MAX_ACTIVE_PER_SCOPE: usize = 8;
/// Longest time to live (seconds): 90 days. A directive with no
/// `expires_in_secs` runs until it is cleared.
pub const STANDING_DIRECTIVE_MAX_TTL_SECS: u64 = 90 * 24 * 3600;
/// Marks a manager-authored ruling in `provenance`: `manager:<node ref>[ <note>]`,
/// where the node is the manager scope that wrote it, stable across seat
/// rotations. The store refuses any other provenance that starts with it, so an
/// operator relay can never pose as a manager ruling or the reverse.
pub const STANDING_DIRECTIVE_MANAGER_PROVENANCE_PREFIX: &str = "manager:";
/// `author` of a directive the operator wrote.
pub const STANDING_DIRECTIVE_OPERATOR: &str = "operator";
/// Prefix of `author` and `cleared_by` for an agent session.
pub const STANDING_DIRECTIVE_SESSION_PREFIX: &str = "session:";

/// The request is malformed (blank or oversized text or provenance, a nil id,
/// a ttl outside `1..=STANDING_DIRECTIVE_MAX_TTL_SECS`).
pub const STANDING_DIRECTIVE_INVALID_REQUEST: &str = "standing_directive_invalid_request";
/// The caller holds no manager seat, or the target scope is not strictly below
/// the caller's own, or the directive was written by the operator and only the
/// operator may clear it.
pub const STANDING_DIRECTIVE_NOT_AUTHORIZED: &str = "standing_directive_not_authorized";
/// No directive matches.
pub const STANDING_DIRECTIVE_NOT_FOUND: &str = "standing_directive_not_found";
/// A reused idempotency key carries a different request.
pub const STANDING_DIRECTIVE_IDEMPOTENCY_CONFLICT: &str = "standing_directive_idempotency_conflict";
/// The scope already holds the most active directives.
/// The selected immutable revision is no longer active; reload before editing.
pub const STANDING_DIRECTIVE_CONFLICT: &str = "standing_directive_conflict";
/// Reserved idempotency namespace for atomic superseding revisions.
pub const STANDING_DIRECTIVE_UPDATE_KEY_PREFIX: &str = "__update:";

pub const STANDING_DIRECTIVE_LIMIT: &str = "standing_directive_limit";

/// Whose words a directive carries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StandingDirectiveSourceV1 {
    /// The operator wrote it.
    #[default]
    Operator,
    /// A manager relayed an operator instruction (provenance names the
    /// operator's words).
    OperatorRelay,
    /// A manager's own standing ruling for a scope below it (#3736). Never the
    /// operator's words.
    Manager,
}

impl StandingDirectiveSourceV1 {
    /// Classify a stored row by its `author` and `provenance`.
    #[must_use]
    pub fn classify(author: &str, provenance: Option<&str>) -> Self {
        if author == STANDING_DIRECTIVE_OPERATOR {
            Self::Operator
        } else if provenance.and_then(parse_manager_provenance).is_some() {
            Self::Manager
        } else {
            Self::OperatorRelay
        }
    }
}

/// The provenance a manager-authored ruling carries: its node and an optional
/// note on why.
#[must_use]
pub fn manager_provenance(node: &ManagerNodeRefV1, note: Option<&str>) -> String {
    let mut out = format!(
        "{STANDING_DIRECTIVE_MANAGER_PROVENANCE_PREFIX}{}",
        node.as_ref_text()
    );
    if let Some(note) = note.map(str::trim).filter(|note| !note.is_empty()) {
        out.push(' ');
        out.push_str(note);
    }
    out
}

/// The authoring node and note of a manager-authored provenance; `None` for
/// any other provenance.
#[must_use]
pub fn parse_manager_provenance(provenance: &str) -> Option<(ManagerNodeRefV1, Option<&str>)> {
    let rest = provenance.strip_prefix(STANDING_DIRECTIVE_MANAGER_PROVENANCE_PREFIX)?;
    let (node, note) = match rest.split_once(' ') {
        Some((node, note)) => (node, Some(note.trim()).filter(|note| !note.is_empty())),
        None => (rest, None),
    };
    Some((ManagerNodeRefV1::parse_ref_text(node)?, note))
}

/// One standing directive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StandingDirectiveV1 {
    pub id: Uuid,
    /// The manager scope it binds: `project:<id>`, `area:<id>` or
    /// `portfolio:<id>`.
    pub scope: String,
    /// The operator's words, verbatim.
    pub text: String,
    /// `operator`, or `session:<uuid>` of the parent manager that relayed it
    /// or wrote it as its own ruling.
    pub author: String,
    /// Whose words `text` is: derived from `author` and `provenance`.
    #[serde(default)]
    pub source: StandingDirectiveSourceV1,
    /// Where the operator said it (a relayed directive always carries one).
    pub provenance: Option<String>,
    pub created_at: DateTime<Utc>,
    /// `None`: it runs until cleared.
    pub expires_at: Option<DateTime<Utc>>,
    pub cleared_at: Option<DateTime<Utc>>,
    /// `operator` or `session:<uuid>`.
    pub cleared_by: Option<String>,
}

impl StandingDirectiveV1 {
    /// Whether the directive is delivered at `now`.
    #[must_use]
    pub fn is_active_at(&self, now: DateTime<Utc>) -> bool {
        self.cleared_at.is_none() && self.expires_at.is_none_or(|expires| expires > now)
    }
}

fn valid_text(text: &str, max: usize) -> bool {
    !text.trim().is_empty() && text.len() <= max && !text.contains('\0')
}

fn valid_key(key: &str) -> bool {
    valid_text(key, STANDING_DIRECTIVE_MAX_KEY_BYTES)
}

fn valid_ttl(ttl: Option<u64>) -> bool {
    ttl.is_none_or(|secs| (1..=STANDING_DIRECTIVE_MAX_TTL_SECS).contains(&secs))
}

fn node_id(node: &ManagerNodeRefV1) -> Uuid {
    match node {
        ManagerNodeRefV1::Portfolio { node_id } | ManagerNodeRefV1::Area { node_id } => *node_id,
        ManagerNodeRefV1::Project { project_id } => *project_id,
    }
}

/// Whose words an `AgentStandingDirective set` carries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StandingDirectiveKindV1 {
    /// Relay an operator instruction (needs `provenance`). The default.
    #[default]
    OperatorRelay,
    /// The manager's own standing ruling (#3736). The author is the caller's
    /// seat and the daemon marks it manager-authored; `provenance` is an
    /// optional note.
    Manager,
}

/// What `AgentStandingDirective` does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StandingDirectiveActionV1 {
    /// Relay `text` to `scope`.
    Set,
    /// Clear `directive_id`.
    Clear,
}

/// `AgentStandingDirective {action, ...}`: a parent manager relays an operator
/// instruction to a scope strictly below its own (`set`), or clears one a
/// manager relayed (`clear`). A `set` needs `scope`, `text`, `provenance` (where
/// the operator said it) and `idempotency_key`, and may carry
/// `expires_in_secs`; a `clear` needs `directive_id` and nothing else. An
/// operator-written directive only the operator clears. With `kind: manager`
/// (#3736) a `set` is the manager's own standing ruling instead: no operator
/// words, `provenance` is an optional note, and only the authoring manager
/// scope clears it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentStandingDirectiveRequestV1 {
    pub action: StandingDirectiveActionV1,
    /// `project:<uuid>`, `area:<uuid>` or `portfolio:<uuid>`.
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub provenance: Option<String>,
    #[serde(default)]
    pub expires_in_secs: Option<u64>,
    #[serde(default)]
    pub idempotency_key: Option<String>,
    #[serde(default)]
    pub directive_id: Option<Uuid>,
    /// `set` only: `operator_relay` (default) or `manager`.
    #[serde(default)]
    pub kind: Option<StandingDirectiveKindV1>,
}

/// A request already checked: the shape the daemon acts on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentStandingDirectiveCommandV1 {
    Set {
        scope: ManagerNodeRefV1,
        text: String,
        /// Required for an operator relay; the optional note of a manager ruling.
        provenance: Option<String>,
        kind: StandingDirectiveKindV1,
        expires_in_secs: Option<u64>,
        idempotency_key: String,
    },
    Clear {
        directive_id: Uuid,
    },
}

impl AgentStandingDirectiveRequestV1 {
    /// Check the request and return what to do.
    ///
    /// # Errors
    /// [`STANDING_DIRECTIVE_INVALID_REQUEST`]: a field of the other action is
    /// present, a required field is missing, or a size or ttl bound is broken.
    pub fn command(&self) -> Result<AgentStandingDirectiveCommandV1, &'static str> {
        match self.action {
            StandingDirectiveActionV1::Set => {
                let scope = self
                    .scope
                    .as_deref()
                    .and_then(ManagerNodeRefV1::parse_ref_text)
                    .filter(|scope| !node_id(scope).is_nil());
                let kind = self.kind.unwrap_or_default();
                let (Some(scope), Some(text), Some(key), None) = (
                    scope,
                    self.text.as_deref(),
                    self.idempotency_key.as_deref(),
                    self.directive_id,
                ) else {
                    return Err(STANDING_DIRECTIVE_INVALID_REQUEST);
                };
                let provenance = self.provenance.as_deref();
                let provenance_ok = match (kind, provenance) {
                    (StandingDirectiveKindV1::OperatorRelay, None) => false,
                    (_, None) => true,
                    // The prefix is the daemon's mark of a manager ruling: no
                    // request writes it by hand.
                    (_, Some(note)) => {
                        valid_text(note, STANDING_DIRECTIVE_MAX_PROVENANCE_BYTES / 2)
                            && !note
                                .trim_start()
                                .to_ascii_lowercase()
                                .starts_with(STANDING_DIRECTIVE_MANAGER_PROVENANCE_PREFIX)
                    }
                };
                if provenance_ok
                    && valid_text(text, STANDING_DIRECTIVE_MAX_TEXT_BYTES)
                    && valid_ttl(self.expires_in_secs)
                    && valid_key(key)
                {
                    Ok(AgentStandingDirectiveCommandV1::Set {
                        scope,
                        text: text.to_string(),
                        provenance: provenance.map(str::to_string),
                        kind,
                        expires_in_secs: self.expires_in_secs,
                        idempotency_key: key.to_string(),
                    })
                } else {
                    Err(STANDING_DIRECTIVE_INVALID_REQUEST)
                }
            }
            StandingDirectiveActionV1::Clear => match (
                self.directive_id,
                &self.scope,
                &self.text,
                &self.provenance,
                self.expires_in_secs,
                &self.idempotency_key,
            ) {
                (Some(id), None, None, None, None, None) if !id.is_nil() && self.kind.is_none() => {
                    Ok(AgentStandingDirectiveCommandV1::Clear { directive_id: id })
                }
                _ => Err(STANDING_DIRECTIVE_INVALID_REQUEST),
            },
        }
    }

    /// # Errors
    /// [`STANDING_DIRECTIVE_INVALID_REQUEST`].
    pub fn validate(&self) -> Result<(), &'static str> {
        self.command().map(drop)
    }
}

/// `AgentStandingDirective` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentStandingDirectiveResultV1 {
    pub directive: StandingDirectiveV1,
    /// A replay of an earlier `set` under the same idempotency key, or a
    /// `clear` of an already cleared directive.
    pub deduplicated: bool,
}

/// Operator-only `StandingDirectiveSet {scope, text, expires_in_secs?,
/// idempotency_key}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StandingDirectiveSetRequestV1 {
    pub scope: ManagerNodeRefV1,
    pub text: String,
    #[serde(default)]
    pub provenance: Option<String>,
    #[serde(default)]
    pub expires_in_secs: Option<u64>,
    pub idempotency_key: String,
}

impl StandingDirectiveSetRequestV1 {
    /// # Errors
    /// [`STANDING_DIRECTIVE_INVALID_REQUEST`].
    pub fn validate(&self) -> Result<(), &'static str> {
        if !node_id(&self.scope).is_nil()
            && valid_text(&self.text, STANDING_DIRECTIVE_MAX_TEXT_BYTES)
            && valid_ttl(self.expires_in_secs)
            && valid_key(&self.idempotency_key)
            && !self
                .idempotency_key
                .starts_with(STANDING_DIRECTIVE_UPDATE_KEY_PREFIX)
            && valid_provenance(self.provenance.as_deref())
        {
            Ok(())
        } else {
            Err(STANDING_DIRECTIVE_INVALID_REQUEST)
        }
    }
}

/// Operator-only atomic supersede. Each revision is immutable: directive_id is
/// the CAS token. A successful edit clears exactly that active revision and
/// inserts its replacement in one transaction, even at the per-scope cap.
/// Exact request retries return the same replacement; a different edit against
/// the retired revision is a conflict. No old text or provenance is overwritten.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StandingDirectiveUpdateRequestV1 {
    pub directive_id: Uuid,
    pub text: String,
    pub provenance: Option<String>,
    /// Omitted preserves the absolute expiry, not the remaining TTL at retry.
    pub expires_in_secs: Option<u64>,
    #[serde(default)]
    pub clear_expiry: bool,
    /// Expire immediately while retaining a readable audit revision.
    #[serde(default)]
    pub expire_now: bool,
}

impl StandingDirectiveUpdateRequestV1 {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.directive_id.is_nil()
            || !valid_text(&self.text, STANDING_DIRECTIVE_MAX_TEXT_BYTES)
            || !valid_provenance(self.provenance.as_deref())
            || !valid_ttl(self.expires_in_secs)
            || usize::from(self.expires_in_secs.is_some())
                + usize::from(self.clear_expiry)
                + usize::from(self.expire_now)
                > 1
        {
            Err(STANDING_DIRECTIVE_INVALID_REQUEST)
        } else {
            Ok(())
        }
    }
}

fn valid_provenance(note: Option<&str>) -> bool {
    note.is_none_or(|note| {
        valid_text(note, STANDING_DIRECTIVE_MAX_PROVENANCE_BYTES)
            && !note
                .trim_start()
                .to_ascii_lowercase()
                .starts_with(STANDING_DIRECTIVE_MANAGER_PROVENANCE_PREFIX)
    })
}

/// Operator-only `StandingDirectiveClear {directive_id}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StandingDirectiveClearRequestV1 {
    pub directive_id: Uuid,
}

impl StandingDirectiveClearRequestV1 {
    /// # Errors
    /// [`STANDING_DIRECTIVE_INVALID_REQUEST`].
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.directive_id.is_nil() {
            Err(STANDING_DIRECTIVE_INVALID_REQUEST)
        } else {
            Ok(())
        }
    }
}

/// Operator-only `StandingDirectiveList {scope?, include_inactive?}`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StandingDirectiveListRequestV1 {
    /// One scope; every scope when absent.
    #[serde(default)]
    pub scope: Option<ManagerNodeRefV1>,
    /// Also return cleared and expired directives.
    #[serde(default)]
    pub include_inactive: bool,
    /// Bounded operator page; continue with next_offset until absent.
    #[serde(default)]
    pub offset: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StandingDirectiveListResultV1 {
    pub directives: Vec<StandingDirectiveV1>,
    #[serde(default)]
    pub next_offset: Option<u32>,
    /// Old revision -> replacement revision, including inactive replacements.
    #[serde(default)]
    pub superseded_by: std::collections::BTreeMap<Uuid, Uuid>,
}

/// Result of the operator `StandingDirectiveSet` / `StandingDirectiveClear`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StandingDirectiveWriteResultV1 {
    pub directive: StandingDirectiveV1,
    pub deduplicated: bool,
}

/// The directives block a seat reads: the daemon's own words, then each
/// directive verbatim with its author, provenance and timestamps. `None` when
/// nothing is active. One renderer serves the authority catalog and the
/// context-cap successor prompt, so a seat sees the same text either way.
#[must_use]
pub fn render_standing_directives(directives: &[StandingDirectiveV1]) -> Option<String> {
    if directives.is_empty() {
        return None;
    }
    let mut out = String::from(
        "## Standing directives\n\n\
         The daemon holds these for your manager scope. Each was set by the operator, relayed from \
         the operator by a parent manager with provenance, or written as a MANAGER-AUTHORED ruling \
         by a manager above you (a manager's own decision, never the operator's words). They bind \
         this seat and every successor until they expire or are cleared by the operator or, for a \
         manager ruling, by the manager scope that wrote it. They are carried by the daemon: do \
         not copy them into handoffs, and do not drop one because a handoff omits it.\n",
    );
    for (index, directive) in directives.iter().enumerate() {
        let manager = directive
            .provenance
            .as_deref()
            .and_then(parse_manager_provenance)
            .filter(|_| directive.source == StandingDirectiveSourceV1::Manager);
        out.push_str(&format!(
            "\n{}. [{}]{} set {} by {}",
            index + 1,
            directive.id,
            if manager.is_some() {
                " MANAGER-AUTHORED ruling (not operator words)"
            } else {
                ""
            },
            directive.created_at.format("%Y-%m-%dT%H:%MZ"),
            directive.author,
        ));
        match (manager, &directive.provenance) {
            (Some((node, note)), _) => {
                out.push_str(&format!(" for manager scope {}", node.as_ref_text()));
                if let Some(note) = note {
                    out.push_str(&format!(" (note: {note})"));
                }
            }
            (None, Some(provenance)) => out.push_str(&format!(" (provenance: {provenance})")),
            (None, None) => {}
        }
        match directive.expires_at {
            Some(expires) => {
                out.push_str(&format!("; expires {}", expires.format("%Y-%m-%dT%H:%MZ")))
            }
            None => out.push_str("; until cleared"),
        }
        out.push_str(&format!(":\n{}\n", directive.text.trim()));
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issue_label_condition_canonical_identity_and_exact_or_matching() {
        let condition: IssueLabelConditionV1 = serde_json::from_value(serde_json::json!({
            "labels_any": ["safety", "Migration", "safety", " spaced "]
        }))
        .unwrap();
        assert_eq!(condition.labels_any(), [" spaced ", "Migration", "safety"]);
        let reordered = IssueLabelConditionV1::new(vec![
            "Migration".into(),
            " spaced ".into(),
            "safety".into(),
        ])
        .unwrap();
        assert_eq!(condition, reordered);
        let encoded = serde_json::to_string(&condition).unwrap();
        assert_eq!(
            encoded,
            r#"{"labels_any":[" spaced ","Migration","safety"]}"#
        );
        assert_eq!(encoded, serde_json::to_string(&reordered).unwrap());
        assert_eq!(
            serde_json::from_str::<IssueLabelConditionV1>(&encoded).unwrap(),
            condition
        );
        assert_eq!(
            serde_json::from_value::<IssueLabelConditionV1>(
                serde_json::to_value(&condition).unwrap()
            )
            .unwrap(),
            condition
        );
        assert!(condition.matches(["unrelated", "safety"]));
        assert!(condition.matches(["Migration"]));
        assert!(condition.matches([" spaced "]));
        assert_eq!(condition.matches(["migration", "Safety", "spaced"]), false);
        assert_eq!(condition.matches(std::iter::empty()), false);
    }

    #[test]
    fn issue_label_condition_rejects_positional_arrays_from_text_and_value() {
        for json in [
            "[]",
            r#"["safety"]"#,
            r#"[["safety"]]"#,
            r#"[["safety"],[]]"#,
        ] {
            assert!(
                serde_json::from_str::<IssueLabelConditionV1>(json).is_err(),
                "from_str accepted positional metadata: {json}"
            );
            let value = serde_json::from_str::<serde_json::Value>(json).unwrap();
            assert!(
                serde_json::from_value::<IssueLabelConditionV1>(value).is_err(),
                "from_value accepted positional metadata: {json}"
            );
        }
        assert!(
            serde_json::from_str::<IssueLabelConditionV1>(
                r#"{"labels_any":["safety"],"labels_any":["Migration"]}"#
            )
            .is_err(),
            "duplicate fields remain invalid"
        );
    }

    #[test]
    fn issue_label_condition_rejects_invalid_metadata_and_counts_utf8_bytes() {
        for labels in [
            vec![],
            vec!["".into()],
            vec![" \n\t".into()],
            vec!["nul\0label".into()],
            vec!["x".repeat(129)],
            vec!["é".repeat(65)],
            (0..33).map(|i| format!("label-{i}")).collect(),
        ] {
            assert!(IssueLabelConditionV1::new(labels.clone()).is_err());
            assert!(
                serde_json::from_value::<IssueLabelConditionV1>(serde_json::json!({
                    "labels_any": labels
                }))
                .is_err()
            );
        }
        for value in [
            serde_json::json!(null),
            serde_json::json!({}),
            serde_json::json!({"labels_any": "safety"}),
            serde_json::json!({"labels_any": [null]}),
            serde_json::json!({"labels_any": ["safety"], "unknown": true}),
        ] {
            let json = serde_json::to_string(&value).unwrap();
            assert!(serde_json::from_str::<IssueLabelConditionV1>(&json).is_err());
            assert!(serde_json::from_value::<IssueLabelConditionV1>(value).is_err());
        }
        for labels in [
            vec!["x".repeat(128)],
            vec!["é".repeat(64)],
            (0..32).map(|i| format!("label-{i}")).collect(),
            vec!["same".into(); 33],
        ] {
            let constructed = IssueLabelConditionV1::new(labels.clone()).unwrap();
            let decoded: IssueLabelConditionV1 = serde_json::from_value(serde_json::json!({
                "labels_any": labels
            }))
            .unwrap();
            assert_eq!(constructed, decoded);
        }
    }

    fn directive(text: &str, provenance: Option<&str>) -> StandingDirectiveV1 {
        StandingDirectiveV1 {
            id: Uuid::from_u128(7),
            scope: "project:00000000-0000-0000-0000-000000000001".into(),
            text: text.into(),
            author: STANDING_DIRECTIVE_OPERATOR.into(),
            source: StandingDirectiveSourceV1::Operator,
            provenance: provenance.map(str::to_string),
            created_at: "2026-10-15T07:35:00Z".parse().unwrap(),
            expires_at: None,
            cleared_at: None,
            cleared_by: None,
        }
    }

    #[test]
    fn activity_follows_clear_and_expiry() {
        let now: DateTime<Utc> = "2026-10-15T12:00:00Z".parse().unwrap();
        let mut item = directive("x", None);
        assert!(item.is_active_at(now));
        item.expires_at = Some("2026-10-15T13:00:00Z".parse().unwrap());
        assert!(item.is_active_at(now));
        item.expires_at = Some(now);
        assert!(!item.is_active_at(now), "expiry is exclusive");
        item.expires_at = None;
        item.cleared_at = Some(now);
        assert!(!item.is_active_at(now));
    }

    #[test]
    fn the_rendered_block_carries_every_term_verbatim() {
        let text = "Overnight: keep the hub busy; send ONE morning summary.";
        let block = render_standing_directives(&[directive(text, Some("operator, 07:35Z"))])
            .expect("block");
        assert!(block.contains(text), "{block}");
        assert!(block.contains("operator, 07:35Z"), "{block}");
        assert!(block.contains("2026-10-15T07:35Z"), "{block}");
        assert!(render_standing_directives(&[]).is_none());
    }

    #[test]
    fn validation_bounds_text_provenance_ttl_and_nil_ids() {
        let scope = ManagerNodeRefV1::Project {
            project_id: Uuid::from_u128(1),
        };
        let set = |text: &str, provenance: &str, ttl: Option<u64>| {
            AgentStandingDirectiveRequestV1 {
                action: StandingDirectiveActionV1::Set,
                scope: Some(scope.as_ref_text()),
                text: Some(text.into()),
                provenance: Some(provenance.into()),
                expires_in_secs: ttl,
                idempotency_key: Some("k".into()),
                directive_id: None,
                kind: None,
            }
            .validate()
        };
        assert!(set("keep going", "operator 07:35Z", Some(3600)).is_ok());
        assert!(set(" ", "p", None).is_err());
        assert!(
            set("t", "", None).is_err(),
            "a relay always names provenance"
        );
        assert!(set("t", "p", Some(0)).is_err());
        assert!(set("t", "p", Some(STANDING_DIRECTIVE_MAX_TTL_SECS + 1)).is_err());
        assert!(
            set(
                &"x".repeat(STANDING_DIRECTIVE_MAX_TEXT_BYTES + 1),
                "p",
                None
            )
            .is_err()
        );
        let clear = |id: Uuid, extra: Option<&str>| {
            AgentStandingDirectiveRequestV1 {
                action: StandingDirectiveActionV1::Clear,
                scope: None,
                text: extra.map(str::to_string),
                provenance: None,
                expires_in_secs: None,
                idempotency_key: None,
                directive_id: Some(id),
                kind: None,
            }
            .command()
        };
        assert!(clear(Uuid::from_u128(2), None).is_ok());
        assert!(clear(Uuid::nil(), None).is_err());
        assert!(clear(Uuid::from_u128(2), Some("t")).is_err());
        let bad = serde_json::from_value::<AgentStandingDirectiveRequestV1>(serde_json::json!({
            "action": "set", "scope": scope.as_ref_text(),
            "text": "t", "provenance": "p", "idempotency_key": "k", "author": "operator"
        }));
        assert!(bad.is_err(), "no author comes from request JSON");
        let nil_scope = AgentStandingDirectiveRequestV1 {
            action: StandingDirectiveActionV1::Set,
            scope: Some(format!("project:{}", Uuid::nil())),
            text: Some("t".into()),
            provenance: Some("p".into()),
            expires_in_secs: None,
            idempotency_key: Some("k".into()),
            directive_id: None,
            kind: None,
        };
        assert!(nil_scope.validate().is_err());
    }

    #[test]
    fn a_manager_ruling_is_labelled_and_the_mark_is_never_hand_written_3736() {
        let node = ManagerNodeRefV1::Portfolio {
            node_id: Uuid::from_u128(9),
        };
        let provenance = manager_provenance(&node, Some("capacity throttle"));
        assert_eq!(
            parse_manager_provenance(&provenance),
            Some((node, Some("capacity throttle")))
        );
        assert_eq!(
            parse_manager_provenance(&manager_provenance(&node, None)),
            Some((node, None))
        );
        assert_eq!(parse_manager_provenance("operator, 07:35Z"), None);
        let session = "session:00000000-0000-0000-0000-000000000009";
        assert_eq!(
            StandingDirectiveSourceV1::classify(session, Some(&provenance)),
            StandingDirectiveSourceV1::Manager
        );
        assert_eq!(
            StandingDirectiveSourceV1::classify(session, Some("operator, 07:35Z")),
            StandingDirectiveSourceV1::OperatorRelay
        );
        let mut item = directive("No new Codex implementers.", Some(&provenance));
        item.author = session.into();
        item.source = StandingDirectiveSourceV1::Manager;
        let block = render_standing_directives(&[item]).expect("block");
        assert!(
            block.contains("MANAGER-AUTHORED ruling (not operator words)"),
            "{block}"
        );
        assert!(block.contains("capacity throttle"), "{block}");
        // A request cannot carry the mark in its own provenance.
        let forged = AgentStandingDirectiveRequestV1 {
            action: StandingDirectiveActionV1::Set,
            scope: Some(node.as_ref_text()),
            text: Some("t".into()),
            provenance: Some(provenance),
            expires_in_secs: None,
            idempotency_key: Some("k".into()),
            directive_id: None,
            kind: None,
        };
        assert!(forged.validate().is_err());
        let ruling = AgentStandingDirectiveRequestV1 {
            provenance: None,
            kind: Some(StandingDirectiveKindV1::Manager),
            ..forged
        };
        assert!(ruling.validate().is_ok(), "a ruling needs no provenance");
    }
}
