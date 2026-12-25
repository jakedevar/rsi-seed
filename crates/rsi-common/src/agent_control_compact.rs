//! #7548: the abridged definitions a Claude Code manager seat sees for its
//! preloaded control tools.
//!
//! The `seed-agent-mcp` gateway marks the manager seat's hot tools
//! `_meta["anthropic/alwaysLoad"]` (#3565), so their definitions sit in every
//! request of the seat. With the catalog's full prose they cost about 70 KB.
//! For a Claude Code client the gateway advertises a short description and
//! [`abridge_schema`] of each instead: the types, required fields, enums and
//! bounds stay, the per-field prose goes. #7518 did the same for the Harness.
//!
//! Only the advertisement shrinks. The gateway still validates every call
//! against the catalog's full schema, the daemon checks every call as before,
//! and `rsi_control_authority_catalog {"verb": "<tool>"}` still serves the full
//! description, schema, example and refusal codes. Codex and the Harness keep
//! their own definitions.

use serde_json::{Map, Value};

/// The catalog tool every abridged definition points at.
const CATALOG_TOOL: &str = "rsi_control_authority_catalog";

/// One short description per tool in
/// [`MANAGER_PRELOADED_NATIVE_TOOLS`](crate::agent_control_schema::MANAGER_PRELOADED_NATIVE_TOOLS).
const MANAGER_PRELOADED_COMPACT_DESCRIPTIONS: &[(&str, &str)] = &[
    (
        CATALOG_TOOL,
        "Your operator's manual. {\"verb\":\"<tool>\"} returns your roles and one control's full description, schema, example and refusal codes (a few KB); {} the whole summary (roles, guidance, every permitted control); {\"playbook\":\"index\"} the playbook topics. Preloaded tool definitions are abridged: the verb form is their full reference.",
    ),
    (
        "rsi_control_manager_inbox",
        "Read your incoming manager mail and notices; returned notices settle automatically. fields summary drains a backlog cheaply, full returns whole bodies; page with after_sequence or after_notice_sequence. Reading never replies, answers or approves.",
    ),
    (
        "rsi_control_manager_overview",
        "One bounded read of your manager node: grant and seat, children with seat status and context fill, the projects you manage, escalations waiting on you and a fleet rollup (fleet summary|none|full; detail compact by default).",
    ),
    (
        "rsi_control_list_wakes",
        "List your scheduled wakes (include_disabled adds fired or cancelled history); session_id reads a live worker's wakes in your roster scope. A successor uses it to confirm which wakes carried over.",
    ),
    (
        "schedule_wake",
        "Wake me later: re-invoke this session on a timer or an event; it runs no build or test. mode is required: resume (same session; every self-wake), when (one resume once the daemon-evaluated predicate holds or timeout_seconds passes), on_terminal (watch a session), program_guard, or fresh (a post-terminal root launch with no authority).",
    ),
    (
        "rsi_control_list_issues",
        "List a bounded page of project Issues; fields summary (no body) or full. Filters: title_contains, related_to, labels, status, ready, eligible_for_dispatch, archive, order; page with cursor. Read one body with rsi_control_get_issue.",
    ),
    (
        "rsi_control_get_issue",
        "Read one Issue by issue_id or display_number (exactly one), with blocked_by, blocks and the newest 3 handoffs; handoffs_before_sequence pages older handoffs.",
    ),
    (
        "rsi_control_update_issue",
        "CAS-update Issue content by issue_id or display_number (exactly one). Send handoff alone to append a note without resending the body; a body that drops the current tail needs replace_body:true. Manager: auto_dispatch:\"retry\" alone re-runs an escalated Issue.",
    ),
    (
        "rsi_control_update_issue_status",
        "CAS-update one Issue's lifecycle status by issue_id or display_number (exactly one), with an optional note.",
    ),
    (
        "rsi_control_create_issue",
        "Create an attributed Issue or kaizen follow-up, idempotent on idempotency_key. It may return advisory possibly_related rows; distinct_from skips judged-distinct matches. A commit the Issue needs on rolling first goes on a `Builds on: <sha>` line; a bare SHA elsewhere is evidence only. Never supply creator identity.",
    ),
    (
        "rsi_control_list_rolling_queue",
        "List merge-queue entries in your scope, newest first: live entries plus refusals and failures of the last hour (fields full or state for history), each with a bounded outcome, plus qa_green and any held_for_deploy.",
    ),
    (
        "rsi_control_enqueue_landing_source",
        "Enqueue one accepted source commit on the rolling merge queue with derive_filters:true (the queue derives the test filters). The outcome wakes you once: end your turn, never poll. fixes_issue and fixes_tests claim a known-red fix; expedite {reason} jumps the queue.",
    ),
    (
        "rsi_control_topology_execute",
        "Start one daemon-run execution of a visible topology on an Epic in your scope, fenced by expected_digest and idempotent on the key. It arms one settle wake by default (a clean success is quiet; wake none or every_settle changes that).",
    ),
    (
        "rsi_control_topology_get_execution",
        "Read one execution in your scope: status, node attempts, a page of audit events and, once settled, outcome.reviews with each verdict and its findings.",
    ),
    (
        "rsi_control_report_up",
        "Queue durable mail to the manager one level above your seat (at the top of the chain it becomes an operator notice). It wakes an idle recipient and carries no authority. Line 1 the result; line 2 `Operator: none` or the need; each at most 160 characters, else manager_report_opening_required.",
    ),
    (
        "rsi_control_read_session_events",
        "Read a bounded page of a session's conversation events (tail or after_sequence) with final_message and terminal_reason, for a child or a session in your manager scope; final_message_full and full_fields lift the clips.",
    ),
    (
        "rsi_control_worker_roster",
        "Read worker states in your scope (running, parked_on_job, parked_on_wake, stranded, final_handoff, failed) with each worker's newest job, armed wakes and final PIPELINE HANDOFF flag; summary hides finished history older than an hour.",
    ),
    (
        "rsi_control_status",
        "Status of the caller, its children or a session in your live manager scope (bounded summary; fields full for the whole Session). Use rsi_control_worker_roster for worker activity.",
    ),
    (
        "rsi_control_send_satellite_message",
        "Queue one message for an idle session on a paired satellite host (current appointed manager; the target must be in scope). queued is acceptance, not delivery; issue_refs expands up to 8 of your Issues into the message.",
    ),
    (
        "rsi_control_get_daemon_info",
        "Read the hub daemon's identity and health: build SHA, start time, schema version, disk, load, build admission (host_load, build_disk, build slice memory), target pool and satellites.",
    ),
    (
        "rsi_control_operator_todo_upsert",
        "Put a thing only the operator can do on the operator's to-do list: a stable todo_key, the Ask as title (60 characters), a card in how (Owner:, Trigger:, Why:, Options: with one (pick), Blocks:, Then:), optional commands, link, priority. The same open todo_key updates the item; a closed key stays closed.",
    ),
];

/// Schema keywords that carry prose only. Dropping them changes no type,
/// requirement, enum or bound.
const PROSE_KEYWORDS: &[&str] = &["description", "default", "title", "examples", "$comment"];

/// The abridged description a Claude Code manager seat sees for `tool`, with
/// the pointer to its full reference; `None` for a tool it does not preload.
#[must_use]
pub fn compact_description(tool: &str) -> Option<String> {
    let (_, text) = MANAGER_PRELOADED_COMPACT_DESCRIPTIONS
        .iter()
        .find(|(name, _)| *name == tool)?;
    if tool == CATALOG_TOOL {
        return Some((*text).to_string());
    }
    Some(format!(
        "{text} Abridged; full text, schema and refusals: {CATALOG_TOOL} {{\"verb\":\"{tool}\"}}."
    ))
}

/// `schema` without its prose keywords at any schema node. Property names
/// (a field called `title` or `description`) are data, never dropped.
#[must_use]
pub fn abridge_schema(schema: &Value) -> Value {
    let Value::Object(node) = schema else {
        return schema.clone();
    };
    let mut abridged = Map::new();
    for (key, value) in node {
        if PROSE_KEYWORDS.contains(&key.as_str()) {
            continue;
        }
        let value = match key.as_str() {
            // Maps from a name to a schema.
            "properties" | "patternProperties" | "$defs" | "definitions" => match value {
                Value::Object(children) => Value::Object(
                    children
                        .iter()
                        .map(|(name, child)| (name.clone(), abridge_schema(child)))
                        .collect(),
                ),
                other => other.clone(),
            },
            // One schema, or a list of schemas.
            "items"
            | "additionalProperties"
            | "not"
            | "if"
            | "then"
            | "else"
            | "contains"
            | "propertyNames"
            | "allOf"
            | "anyOf"
            | "oneOf"
            | "prefixItems" => match value {
                Value::Array(schemas) => Value::Array(schemas.iter().map(abridge_schema).collect()),
                other => abridge_schema(other),
            },
            _ => value.clone(),
        };
        abridged.insert(key.clone(), value);
    }
    Value::Object(abridged)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_control_schema::{MANAGER_PRELOADED_NATIVE_TOOLS, agent_control_catalog_v1};
    use serde_json::json;

    /// Every preloaded tool has exactly one short description, and nothing else.
    #[test]
    fn every_preloaded_tool_has_one_short_description_7548() {
        let mut described = MANAGER_PRELOADED_COMPACT_DESCRIPTIONS
            .iter()
            .map(|(name, _)| *name)
            .collect::<Vec<_>>();
        let mut preloaded = MANAGER_PRELOADED_NATIVE_TOOLS.to_vec();
        described.sort_unstable();
        preloaded.sort_unstable();
        assert_eq!(described, preloaded);
        for name in MANAGER_PRELOADED_NATIVE_TOOLS {
            let text = compact_description(name).expect("described");
            assert!(text.len() <= 480, "{name}: {} bytes", text.len());
            assert!(
                text.contains("{\"verb\":"),
                "{name} names the verb form: {text}"
            );
            if *name != CATALOG_TOOL {
                assert!(text.ends_with(&format!("{CATALOG_TOOL} {{\"verb\":\"{name}\"}}.")));
            }
        }
        assert_eq!(compact_description("rsi_control_submit_job"), None);
    }

    // #8896: the preloaded report_up text names the opening-line bound the daemon refuses over.
    #[test]
    fn report_up_states_the_opening_line_bound_8896() {
        use crate::manager_report::{
            MANAGER_REPORT_MAX_OPENING_CHARS, MANAGER_REPORT_OPENING_REQUIRED,
        };
        let text = compact_description("rsi_control_report_up").expect("described");
        assert!(
            text.contains(&format!(
                "each at most {MANAGER_REPORT_MAX_OPENING_CHARS} characters, else {MANAGER_REPORT_OPENING_REQUIRED}"
            )),
            "{text}"
        );
    }

    /// Abridging keeps every type, requirement, enum and bound and every
    /// property, including properties named like a prose keyword.
    #[test]
    fn abridging_drops_prose_only_7548() {
        let full = json!({
            "type": "object",
            "description": "prose",
            "required": ["title"],
            "additionalProperties": false,
            "properties": {
                "title": {"type": "string", "maxLength": 512, "description": "prose"},
                "description": {"type": ["string", "null"], "default": null},
                "mode": {"type": "string", "enum": ["a", "b"], "title": "Mode"},
                "items": {"type": "array", "items": {"type": "object", "description": "prose",
                    "properties": {"n": {"type": "integer", "minimum": 1, "examples": [1]}}}},
                "either": {"anyOf": [{"type": "string", "description": "prose"}, {"type": "null"}]}
            }
        });
        assert_eq!(
            abridge_schema(&full),
            json!({
                "type": "object",
                "required": ["title"],
                "additionalProperties": false,
                "properties": {
                    "title": {"type": "string", "maxLength": 512},
                    "description": {"type": ["string", "null"]},
                    "mode": {"type": "string", "enum": ["a", "b"]},
                    "items": {"type": "array", "items": {"type": "object",
                        "properties": {"n": {"type": "integer", "minimum": 1}}}},
                    "either": {"anyOf": [{"type": "string"}, {"type": "null"}]}
                }
            })
        );
    }

    /// The catalog's own preloaded schemas keep their property names, required
    /// lists and enums once abridged.
    #[test]
    fn abridged_catalog_schemas_keep_names_requirements_and_enums_7548() {
        fn assert_same_shape(abridged: &Value, full: &Value, at: &str) {
            for keyword in ["type", "required", "enum", "additionalProperties", "format"] {
                if !matches!(full.get(keyword), Some(Value::Object(_))) {
                    assert_eq!(abridged.get(keyword), full.get(keyword), "{at}.{keyword}");
                }
            }
            if let Some(properties) = full.get("properties").and_then(Value::as_object) {
                for (name, child) in properties {
                    assert_same_shape(
                        &abridged["properties"][name],
                        child,
                        &format!("{at}.{name}"),
                    );
                }
            }
            if let Some(items) = full.get("items").filter(|items| items.is_object()) {
                assert_same_shape(&abridged["items"], items, &format!("{at}[]"));
            }
        }
        for descriptor in agent_control_catalog_v1() {
            let Some(native) = descriptor.native_tool else {
                continue;
            };
            if !MANAGER_PRELOADED_NATIVE_TOOLS.contains(&native.name()) {
                continue;
            }
            let full = descriptor.parameters();
            let abridged = abridge_schema(&full);
            assert_same_shape(&abridged, &full, native.name());
            assert_eq!(abridge_schema(&abridged), abridged, "idempotent");
        }
    }
}
