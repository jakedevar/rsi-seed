//! `AgentGetAuthorityCatalog`: the agent's callable operator's manual.
//!
//! One read-only verb every RSI-managed session may call. The daemon resolves
//! the token-bound caller's current durable authority and answers with the
//! caller's roles, the guidance for those roles, and exactly the controls the
//! caller may use now. It is an advertisement, never a grant: every other
//! verb still runs its own guard, so a stale catalog can only under- or
//! over-describe, never authorize.

use crate::agent_control_schema::{AgentControlVerbV1, agent_control_catalog_v1};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

/// Envelope version of [`AgentAuthorityCatalogV1`].
pub const AGENT_AUTHORITY_CATALOG_SCHEMA_VERSION_V1: u32 = 1;

/// Stable refusal for a malformed request.
pub const AUTHORITY_CATALOG_INVALID_REQUEST: &str = "authority_catalog_invalid_request";
/// Stable refusal for a `verb` that names no catalog control.
pub const AUTHORITY_CATALOG_UNKNOWN_VERB: &str = "authority_catalog_unknown_verb";
/// #6965: stable refusal for a `playbook` topic that names no topic, or more
/// than one.
pub const AUTHORITY_CATALOG_UNKNOWN_PLAYBOOK_TOPIC: &str =
    "authority_catalog_unknown_playbook_topic";
/// #6965: the `playbook` request value that lists the topics.
pub const PLAYBOOK_INDEX: &str = "index";
// #7296: daemon-served catalog topic with complete .rsi/project.toml examples and runner table.
pub const VERIFICATION_PROFILE_PLAYBOOK_TOPIC: &str = "verification-profile";
/// #6972: the slug prefix of the portfolio-manager playbook's topics, which
/// keeps them apart from the project-manager topics in one index.
pub const PORTFOLIO_PLAYBOOK_NAMESPACE: &str = "portfolio";
/// #6965: the catalog guidance line (and context-cap handoff pointer) that
/// points a project or area manager at the daemon-served playbook.
pub const PROJECT_MANAGER_PLAYBOOK_REFERENCE: &str = "Playbook (daemon-served from the commit this daemon was built from; never read it from a checkout): `AgentGetAuthorityCatalog {\"playbook\": \"index\"}` lists its topics; `{\"playbook\": \"<topic>\"}` (e.g. `baton pass`, `integrator`) returns one. The index lists only the topics that apply to your project. Read only the topics the current action needs.";
/// #6972: the same pointer for a global or portfolio manager seat.
pub const PORTFOLIO_MANAGER_PLAYBOOK_REFERENCE: &str = "Portfolio playbook (daemon-served from the commit this daemon was built from; never read it from a checkout): `AgentGetAuthorityCatalog {\"playbook\": \"index\"}` lists its topics, which start `portfolio-`; `{\"playbook\": \"portfolio <topic>\"}` (e.g. `portfolio seat check`, `portfolio appointing a pm`) returns one. The unprefixed topics are the project-manager playbook, for acting directly in a project. Read only the topics the current action needs.";
/// Longest accepted `playbook` request value, in bytes.
pub const MAX_PLAYBOOK_TOPIC_BYTES: usize = 128;

/// Prefix Claude Code puts on the `rsi-agent` MCP server's tools.
const CLAUDE_MCP_TOOL_PREFIX: &str = "mcp__rsi-agent__";
// #9635: Prefix Claude Code puts on the `seed-agent` MCP server's tools.
const SEED_CLAUDE_MCP_TOOL_PREFIX: &str = "mcp__seed-agent__";

/// Longest one-line control description in the summary view, in characters.
/// #9279: 78 keeps the full-manager summary inside its byte budget.
pub const SUMMARY_DESCRIPTION_MAX_CHARS: usize = 78;

/// How much of each control's description a whole-manual response carries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentAuthorityCatalogFieldsV1 {
    /// Roles, guidance and every permitted control by name with a one-line
    /// description. Small enough for a provider to inline (#308).
    #[default]
    Summary,
    /// Each control's full canonical description (tooling; ~40 KB larger for a
    /// manager). The same text `seed-rpc agent` and MCP `tools/list` show.
    Full,
}

/// Request: `{}` for the summary manual, `{"fields": "full"}` for the full
/// descriptions, or `{"verb": "<name>"}` for just that control's detail
/// (schema, example, refusals) in the compact envelope, or `{"playbook":
/// "index"}` / `{"playbook": "<topic>"}` for the daemon-served manager
/// playbook (#6965). Caller identity is transport-bound, never here.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentGetAuthorityCatalogRequestV1 {
    /// `summary` (default) or `full`. Ignored when `verb` is set.
    #[serde(default)]
    pub fields: Option<AgentAuthorityCatalogFieldsV1>,
    /// An `Agent*` method (`AgentSpawnChild`), a native tool
    /// (`rsi_control_spawn`) or its Claude MCP spelling
    /// (`mcp__rsi-agent__rsi_control_spawn`).
    #[serde(default)]
    pub verb: Option<String>,
    /// #6965: `index` lists the playbook topics; any other value returns the
    /// one topic it names (exact slug, or a unique prefix or word match:
    /// `deploys`, `baton pass`). Cannot be combined with `verb`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub playbook: Option<String>,
}

impl AgentGetAuthorityCatalogRequestV1 {
    /// Resolve the optional `verb` to one closed catalog entry.
    ///
    /// # Errors
    /// [`AUTHORITY_CATALOG_UNKNOWN_VERB`] when `verb` names no control.
    pub fn requested_verb(&self) -> Result<Option<AgentControlVerbV1>, &'static str> {
        let Some(name) = self.verb.as_deref() else {
            return Ok(None);
        };
        // #9635: Strip either `mcp__seed-agent__` or `mcp__rsi-agent__` before catalog matching.
        let name = name
            .strip_prefix(SEED_CLAUDE_MCP_TOOL_PREFIX)
            .or_else(|| name.strip_prefix(CLAUDE_MCP_TOOL_PREFIX))
            .unwrap_or(name);
        agent_control_catalog_v1()
            .iter()
            .find(|descriptor| {
                descriptor.method == name
                    || descriptor
                        .native_tool
                        .is_some_and(|tool| tool.name() == name)
            })
            .map(|descriptor| Some(descriptor.verb))
            .ok_or(AUTHORITY_CATALOG_UNKNOWN_VERB)
    }

    /// The requested playbook topic, trimmed; `None` without `playbook`.
    ///
    /// # Errors
    /// [`AUTHORITY_CATALOG_INVALID_REQUEST`] for `playbook` with `verb`, or an
    /// empty or over-long value.
    pub fn requested_playbook(&self) -> Result<Option<&str>, &'static str> {
        let Some(topic) = self.playbook.as_deref() else {
            return Ok(None);
        };
        let topic = topic.trim();
        if self.verb.is_some() || topic.is_empty() || topic.len() > MAX_PLAYBOOK_TOPIC_BYTES {
            return Err(AUTHORITY_CATALOG_INVALID_REQUEST);
        }
        Ok(Some(topic))
    }

    /// # Errors
    /// See [`Self::requested_verb`] and [`Self::requested_playbook`].
    pub fn validate(&self) -> Result<(), &'static str> {
        self.requested_playbook()?;
        self.requested_verb().map(drop)
    }
}

/// #6965: one topic of the daemon-served playbook: a level-2 section (or a
/// document's preface) of a markdown file embedded in the daemon binary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentPlaybookTopicV1 {
    /// Stable lookup key derived from the heading (`baton-pass`).
    pub slug: String,
    /// The heading text as written.
    pub title: String,
    /// Repository path of the markdown file the topic comes from.
    pub source: String,
    /// Size of the topic's markdown in bytes.
    pub bytes: usize,
    /// #6971: `portable` or `rsi_repo` (RSI-repository-specific).
    #[serde(default)]
    pub scope: AgentPlaybookScopeV1,
}

/// #6971: who a playbook topic is for. `Portable` topics are the
/// harness-operating playbook every project manager is served; `RsiRepo`
/// topics are rules of the RSI repository itself and are served only to
/// callers in the project that is the daemon's own harness checkout.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentPlaybookScopeV1 {
    #[default]
    Portable,
    RsiRepo,
}

/// #6965: the daemon-served playbook answer. The markdown is embedded at
/// build time from the commit the running daemon was built from
/// (`build_sha`), so it never comes from a checkout on the reader's host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentPlaybookV1 {
    /// The commit the running daemon (and so this text) was built from.
    pub build_sha: String,
    /// Every topic in document order; present on the `index` answer only.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub topics: Vec<AgentPlaybookTopicV1>,
    /// The topic returned; absent on the `index` answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic: Option<AgentPlaybookTopicV1>,
    /// The topic's markdown; empty on the `index` answer.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub text: String,
}

/// One control the caller may use now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentAuthorityControlV1 {
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_tool: Option<String>,
    pub description: String,
}

/// One stable refusal a control returns and the caller's next step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentAuthorityRefusalV1 {
    pub code: String,
    pub next_action: String,
}

/// The control named by the request's `verb`: its parameter schema, one
/// minimal valid example request and its stable refusal codes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentAuthorityControlDetailV1 {
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_tool: Option<String>,
    pub description: String,
    /// Whether the current snapshot lists this control for the caller.
    pub permitted: bool,
    pub parameters: Value,
    /// One minimal valid request for this control (never carries identity).
    #[serde(default)]
    pub example: Value,
    /// Stable refusal codes with their next step. Empty when the control has
    /// no closed typed refusal family yet.
    #[serde(default)]
    pub refusals: Vec<AgentAuthorityRefusalV1>,
    /// #6184 (rsi-cli#47): refusals from `refusals` that the daemon knows
    /// this control returns for the caller right now, from live settings (for
    /// example `manager_succession_rotation_disabled` while
    /// `context_rotation_enabled` is off). Advisory, like `permitted`: the
    /// control's own guard still decides. Absent when none applies.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub live_refusals: Vec<AgentAuthorityRefusalV1>,
}

/// The caller's operator's manual at one authority revision.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentAuthorityCatalogV1 {
    pub schema_version: u32,
    pub session_id: Uuid,
    /// Changes whenever role, policy, custody or review assignment changes.
    pub authority_revision: String,
    /// Initial role publication has not committed yet; call again shortly.
    pub pending: bool,
    /// #6173: the publication `pending` waits for, when the daemon knows it
    /// (`manager_seat_publication_pending: ...` for a manager seat whose
    /// rotation or `succeed_manager` has not published yet). Absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_reason: Option<String>,
    /// Live coordinator policy; absent for workers and single-verb requests.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coordinator_budget: Option<crate::coordinator_budget::CoordinatorBudgetV1>,
    /// `summary` when control descriptions are one-liners (the default); the
    /// full text is `fields: "full"`, one control's detail is `verb`. Omitted
    /// when the request named a `verb` or asked for `full`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub view: String,
    /// `worker` always; plus `epic_lead`, `manager`, `assigned_reviewer`.
    pub roles: Vec<String>,
    /// Operating rules for exactly these roles (Markdown). Omitted when the
    /// request named a `verb`: the detail response is the compact envelope.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub guidance: String,
    /// Controls the caller may use now, in catalog order. Omitted when the
    /// request named a `verb`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub controls: Vec<AgentAuthorityControlV1>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub manager_update_variants: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub manager_control_actions: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub manager_prepared_actions: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub delegated_operator_methods: Vec<String>,
    /// #2060: how to call `delegated_operator_methods`. They are not RPC
    /// methods for a session caller (a direct call is refused); present
    /// exactly when the list is.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub delegated_operator_invocation: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control: Option<AgentAuthorityControlDetailV1>,
    /// #6965: the requested playbook index or topic; present exactly when the
    /// request named `playbook` (then guidance and controls are omitted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub playbook: Option<AgentPlaybookV1>,
}

/// Endings that do not close a sentence.
const ABBREVIATIONS: [&str; 4] = ["e.g.", "i.e.", "etc.", "vs."];

/// The first sentence of a control description, cut at a word boundary to at
/// most [`SUMMARY_DESCRIPTION_MAX_CHARS`] characters (`...` marks a cut).
#[must_use]
pub fn summary_description(description: &str) -> String {
    let flat = description.split_whitespace().collect::<Vec<_>>().join(" ");
    // A sentence ends at `. ` past a short prefix, so "e.g. " and "i.e. " stay.
    let sentence_end = flat
        .match_indices(". ")
        .map(|(index, _)| index + 1)
        .find(|end| {
            *end >= 30
                && !ABBREVIATIONS
                    .iter()
                    .any(|abbr| flat[..*end].ends_with(abbr))
        });
    let first = sentence_end.map_or(flat.as_str(), |end| &flat[..end]);
    if first.chars().count() <= SUMMARY_DESCRIPTION_MAX_CHARS {
        return first.to_string();
    }
    let budget = SUMMARY_DESCRIPTION_MAX_CHARS - 3;
    let cut: String = first.chars().take(budget).collect();
    let cut = cut.rsplit_once(' ').map_or(cut.as_str(), |(head, _)| head);
    format!("{}...", cut.trim_end_matches([',', ';', ':', ' ']))
}

impl AgentAuthorityCatalogV1 {
    /// Shorten every control description to its one-line summary and mark the
    /// view. Names, guidance, roles and manager lists are untouched.
    pub fn summarize(&mut self) {
        for control in &mut self.controls {
            control.description = summary_description(&control.description);
        }
        self.view = "summary".to_string();
    }
}

/// #6173: the code that starts `pending_reason` while the caller continues a
/// manager seat (project or portfolio) whose rotation or `succeed_manager` has
/// not published yet. The store projection writes this text for a project
/// seat, the catalog handler for a portfolio seat (#7567), and the
/// `seed-agent-mcp` gateway reads it; the daemon tests hold all three to it.
pub const MANAGER_SEAT_PUBLICATION_PENDING: &str = "manager_seat_publication_pending";

/// What one `AgentGetAuthorityCatalog` reply says about putting the manager
/// seat's hot tools in the prompt (`MANAGER_PRELOADED_NATIVE_TOOLS`, #3565).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManagerToolPreloadV1 {
    /// The roles name a manager seat.
    Seat,
    /// #7567: the caller continues a manager seat whose publication has not
    /// committed. It becomes that seat or is stopped, and the provider reads
    /// its tool list once at start, so it is listed as the seat it is becoming.
    SeatPublicationPending,
    /// A definite answer that names no manager seat.
    NotASeat,
}

impl ManagerToolPreloadV1 {
    /// Whether the manager seat's hot tools are preloaded.
    #[must_use]
    pub fn preloads(self) -> bool {
        !matches!(self, Self::NotASeat)
    }
}

/// The request the gateway's role probe sends: the compact `verb` envelope
/// (identity, roles, `pending`), with no control list or guidance.
#[must_use]
pub fn manager_tool_preload_probe_request() -> Value {
    serde_json::json!({ "verb": "rsi_control_authority_catalog" })
}

/// Read the preload answer out of an `AgentGetAuthorityCatalog` result.
/// `None` when the result carries no `roles` (not a catalog reply).
///
/// The preload is prompt layout, never authority: the daemon checks every
/// call, so a preloaded tool the caller may not use is refused when called.
#[must_use]
pub fn manager_tool_preload_for_reply(result: &Value) -> Option<ManagerToolPreloadV1> {
    let roles = result.get("roles")?.as_array()?;
    let roles = roles.iter().filter_map(Value::as_str).collect::<Vec<_>>();
    if crate::agent_control_schema::roles_preload_manager_tools(&roles) {
        return Some(ManagerToolPreloadV1::Seat);
    }
    let seat_pending = result.get("pending").and_then(Value::as_bool) == Some(true)
        && result
            .get("pending_reason")
            .and_then(Value::as_str)
            .is_some_and(|reason| reason.starts_with(MANAGER_SEAT_PUBLICATION_PENDING));
    Some(if seat_pending {
        ManagerToolPreloadV1::SeatPublicationPending
    } else {
        ManagerToolPreloadV1::NotASeat
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_refusals_serialize_only_when_one_applies_6184() {
        let mut detail = AgentAuthorityControlDetailV1 {
            method: "AgentManagerControl".into(),
            native_tool: None,
            description: String::new(),
            permitted: true,
            parameters: Value::Null,
            example: Value::Null,
            refusals: Vec::new(),
            live_refusals: Vec::new(),
        };
        let wire = serde_json::to_value(&detail).unwrap();
        assert_eq!(wire["method"], "AgentManagerControl");
        assert!(wire.get("live_refusals").is_none(), "{wire}");
        let back: AgentAuthorityControlDetailV1 = serde_json::from_value(wire).unwrap();
        assert_eq!(back, detail);
        detail.live_refusals.push(AgentAuthorityRefusalV1 {
            code: "manager_succession_rotation_disabled".into(),
            next_action: "ask the operator".into(),
        });
        let wire = serde_json::to_value(&detail).unwrap();
        assert_eq!(
            wire["live_refusals"][0]["code"],
            "manager_succession_rotation_disabled"
        );
    }

    #[test]
    fn summary_description_is_one_bounded_sentence() {
        assert_eq!(
            summary_description("Spawn a child agent session. Caller must lead its Epic."),
            "Spawn a child agent session. Caller must lead its Epic."
        );
        let long = "Read one bounded durable progress snapshot for the caller's child cohort or current manager's live scope. More text follows here.";
        let short = summary_description(long);
        assert!(
            short.chars().count() <= SUMMARY_DESCRIPTION_MAX_CHARS,
            "{short}"
        );
        assert!(short.ends_with("..."), "{short}");
        assert!(short.starts_with("Read one bounded durable progress snapshot"));
        let two = "Write the thing to the store for every caller, e.g. a worker. Then more words.";
        assert_eq!(
            summary_description(two),
            "Write the thing to the store for every caller, e.g. a worker."
        );
        assert_eq!(summary_description("Short."), "Short.");
    }

    #[test]
    fn request_fields_parse_and_reject_unknown_values() {
        let request: AgentGetAuthorityCatalogRequestV1 =
            serde_json::from_value(serde_json::json!({"fields": "full"})).unwrap();
        assert_eq!(request.fields, Some(AgentAuthorityCatalogFieldsV1::Full));
        assert_eq!(
            AgentGetAuthorityCatalogRequestV1::default()
                .fields
                .unwrap_or_default(),
            AgentAuthorityCatalogFieldsV1::Summary
        );
        assert!(
            serde_json::from_value::<AgentGetAuthorityCatalogRequestV1>(
                serde_json::json!({"fields": "everything"})
            )
            .is_err()
        );
    }

    #[test]
    fn verb_accepts_method_native_and_claude_mcp_spellings() {
        for name in [
            "AgentSpawnChild",
            "rsi_control_spawn",
            "mcp__rsi-agent__rsi_control_spawn",
            "mcp__seed-agent__rsi_control_spawn",
        ] {
            let request = AgentGetAuthorityCatalogRequestV1 {
                verb: Some(name.into()),
                ..Default::default()
            };
            assert_eq!(
                request.requested_verb(),
                Ok(Some(AgentControlVerbV1::SpawnChild)),
                "{name}"
            );
        }
        assert_eq!(
            AgentGetAuthorityCatalogRequestV1::default().requested_verb(),
            Ok(None)
        );
        for name in [
            "GetSession",
            "agentspawnchild",
            "mcp__other__rsi_control_spawn",
        ] {
            let request = AgentGetAuthorityCatalogRequestV1 {
                verb: Some(name.into()),
                ..Default::default()
            };
            assert_eq!(
                request.validate(),
                Err(AUTHORITY_CATALOG_UNKNOWN_VERB),
                "{name}"
            );
        }
    }

    #[test]
    fn playbook_requests_are_bounded_and_exclusive_with_verb_6965() {
        let request: AgentGetAuthorityCatalogRequestV1 =
            serde_json::from_value(serde_json::json!({"playbook": " baton pass "})).unwrap();
        assert_eq!(request.requested_playbook(), Ok(Some("baton pass")));
        assert_eq!(request.validate(), Ok(()));
        assert_eq!(
            AgentGetAuthorityCatalogRequestV1::default().requested_playbook(),
            Ok(None)
        );
        for request in [
            serde_json::json!({"playbook": "   "}),
            serde_json::json!({"playbook": "x".repeat(MAX_PLAYBOOK_TOPIC_BYTES + 1)}),
            serde_json::json!({"playbook": "index", "verb": "AgentGetStatus"}),
        ] {
            let request: AgentGetAuthorityCatalogRequestV1 =
                serde_json::from_value(request).unwrap();
            assert_eq!(request.validate(), Err(AUTHORITY_CATALOG_INVALID_REQUEST));
        }
        // The wire form of the plain request is unchanged.
        assert_eq!(
            serde_json::to_value(AgentGetAuthorityCatalogRequestV1::default()).unwrap(),
            serde_json::json!({"fields": null, "verb": null})
        );
    }

    #[test]
    fn request_rejects_unknown_fields() {
        let error = serde_json::from_value::<AgentGetAuthorityCatalogRequestV1>(
            serde_json::json!({"session_id": Uuid::nil()}),
        );
        assert!(error.is_err());
    }

    /// #7567: a seat successor whose publication is pending is listed as the
    /// seat it is becoming; every other pending or settled worker is not.
    #[test]
    fn preload_answer_follows_roles_and_a_pending_seat_publication_7567() {
        use ManagerToolPreloadV1::{NotASeat, Seat, SeatPublicationPending};
        let answer = |reply: Value| manager_tool_preload_for_reply(&reply);
        assert_eq!(
            answer(serde_json::json!({"roles": ["worker", "manager"], "pending": false})),
            Some(Seat)
        );
        assert_eq!(
            answer(serde_json::json!({"roles": ["worker", "global_manager"]})),
            Some(Seat)
        );
        let reason = format!("{MANAGER_SEAT_PUBLICATION_PENDING}: this session continues x");
        let pending_seat = answer(serde_json::json!({
            "roles": ["worker"], "pending": true, "pending_reason": reason,
        }));
        assert_eq!(pending_seat, Some(SeatPublicationPending));
        assert!(pending_seat.unwrap().preloads() && Seat.preloads());
        // Another pending publication (an Epic lead, a reviewer assignment)
        // and a settled worker stay deferred.
        for reply in [
            serde_json::json!({"roles": ["worker"], "pending": true}),
            serde_json::json!({"roles": ["worker"], "pending": true, "pending_reason": "other"}),
            serde_json::json!({"roles": ["worker"], "pending": false, "pending_reason": reason}),
            serde_json::json!({"roles": ["worker", "epic_lead"], "pending": false}),
        ] {
            assert_eq!(answer(reply.clone()), Some(NotASeat), "{reply}");
        }
        assert!(!NotASeat.preloads());
        // Not a catalog reply: no answer, so the caller keeps asking.
        assert_eq!(answer(serde_json::json!({})), None);
        assert_eq!(answer(serde_json::json!({"roles": "worker"})), None);
        // The probe asks for the compact verb envelope, which is a valid request.
        let request: AgentGetAuthorityCatalogRequestV1 =
            serde_json::from_value(manager_tool_preload_probe_request()).unwrap();
        assert_eq!(request.validate(), Ok(()));
        assert!(request.requested_verb().unwrap().is_some());
    }
}
