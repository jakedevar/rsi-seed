use crate::mcp_connectors::{
    ObservedMcpServer, ObservedMcpTool, parse_mcp_tool_name, sanitize_observed_status,
    valid_mcp_connector_name,
};
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Mutex, OnceLock};
use uuid::Uuid;

const MAX_OBSERVED_SESSIONS: usize = 2048;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SeatMcpObservation {
    pub observed_at: DateTime<Utc>,
    pub servers: Vec<ObservedMcpServer>,
    pub tools: Vec<ObservedMcpTool>,
}

fn observations() -> &'static Mutex<HashMap<Uuid, SeatMcpObservation>> {
    static OBSERVATIONS: OnceLock<Mutex<HashMap<Uuid, SeatMcpObservation>>> = OnceLock::new();
    OBSERVATIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn record(session_id: Uuid, mut observation: SeatMcpObservation) {
    observation.servers.sort();
    observation.servers.dedup();
    observation.tools.sort();
    observation.tools.dedup();
    let mut map = observations()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if map.len() >= MAX_OBSERVED_SESSIONS && !map.contains_key(&session_id) {
        if let Some(oldest) = map
            .iter()
            .min_by_key(|(_, entry)| entry.observed_at)
            .map(|(id, _)| *id)
        {
            map.remove(&oldest);
        }
    }
    map.insert(session_id, observation);
}

#[must_use]
pub fn get(session_id: Uuid) -> Option<SeatMcpObservation> {
    observations()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&session_id)
        .cloned()
}

pub fn clear(session_id: Uuid) {
    observations()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&session_id);
    launch_shapes()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&session_id);
}

fn launch_shapes() -> &'static Mutex<HashMap<Uuid, bool>> {
    static SHAPES: OnceLock<Mutex<HashMap<Uuid, bool>>> = OnceLock::new();
    SHAPES.get_or_init(|| Mutex::new(HashMap::new()))
}

// #8740: a new provider invocation of a seat drops the previous invocation's observation and keeps only this launch's shape.
pub fn begin_invocation(session_id: Uuid, evidence_only: bool) {
    clear(session_id);
    let mut shapes = launch_shapes()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if shapes.len() >= MAX_OBSERVED_SESSIONS {
        shapes.clear();
    }
    shapes.insert(session_id, evidence_only);
}

#[must_use]
pub fn bridge_marker(data: &serde_json::Value) -> Option<(String, &'static str)> {
    let status = match data.get("subtype")?.as_str()? {
        "mcp_server_unavailable" => "unavailable",
        "mcp_tool_catalog_pending" => "pending_approval",
        _ => return None,
    };
    let id = data.get("data")?.get("server_id")?.as_str()?;
    Some((id.to_owned(), status))
}

// #8740: names are checked, an unavailable or pending server keeps its marker unless it is also connected.
#[must_use]
pub fn observation_from_bridge<T: AsRef<str>>(
    marked: impl IntoIterator<Item = (String, &'static str)>,
    connected: impl IntoIterator<Item = String>,
    tools: impl IntoIterator<Item = (T, T, T)>,
) -> SeatMcpObservation {
    let mut servers: BTreeMap<String, String> = BTreeMap::new();
    for (id, status) in marked {
        servers.insert(id, status.to_owned());
    }
    for id in connected {
        servers.insert(id, "connected".to_owned());
    }
    SeatMcpObservation {
        observed_at: Utc::now(),
        servers: servers
            .into_iter()
            .filter(|(name, _)| valid_mcp_connector_name(name))
            .map(|(name, status)| ObservedMcpServer { name, status })
            .collect(),
        tools: tools
            .into_iter()
            .map(|(name, server, tool)| ObservedMcpTool {
                name: name.as_ref().to_owned(),
                server: Some(server.as_ref().to_owned()),
                tool: Some(tool.as_ref().to_owned()),
            })
            .collect(),
    }
}

#[must_use]
pub fn launch_evidence_only(session_id: Uuid) -> bool {
    launch_shapes()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&session_id)
        .copied()
        .unwrap_or(false)
}

#[must_use]
pub fn parse_claude_init(data: &Value) -> Option<SeatMcpObservation> {
    if data.get("subtype").and_then(Value::as_str) != Some("init") {
        return None;
    }
    let servers_field = data.get("mcp_servers").and_then(Value::as_array);
    let tools_field = data.get("tools").and_then(Value::as_array);
    if servers_field.is_none() && tools_field.is_none() {
        return None;
    }

    let mut server_map: BTreeMap<String, String> = BTreeMap::new();
    let error_classes = claude_server_error_classes(data);
    if let Some(items) = servers_field {
        for item in items {
            let Some(name) = item.get("name").and_then(Value::as_str).map(str::trim) else {
                continue;
            };
            if !valid_mcp_connector_name(name) {
                continue;
            }
            let mut status = item
                .get("status")
                .and_then(Value::as_str)
                .map_or_else(|| "unknown".to_owned(), sanitize_observed_status);
            // #9362: a failed server's named error classifies the failure; the error text is never kept.
            if matches!(status.as_str(), "failed" | "error")
                && let Some(class) = error_classes.get(name)
            {
                status = (*class).to_owned();
            }
            server_map.insert(name.to_owned(), status);
        }
    }

    let mut seen_tools: BTreeSet<String> = BTreeSet::new();
    let mut tools = Vec::new();
    if let Some(items) = tools_field {
        for item in items {
            let Some(name) = item.as_str() else {
                continue;
            };
            let Some((server, tool)) = parse_mcp_tool_name(name) else {
                continue;
            };
            if seen_tools.insert(name.to_owned()) {
                tools.push(ObservedMcpTool {
                    name: name.to_owned(),
                    server: Some(server),
                    tool: Some(tool),
                });
            }
        }
    }

    let servers = server_map
        .into_iter()
        .map(|(name, status)| ObservedMcpServer { name, status })
        .collect();

    Some(SeatMcpObservation {
        observed_at: Utc::now(),
        servers,
        tools,
    })
}

// #9362: a named `mcp_server_errors` entry classifies its server's failure; only the class survives.
fn claude_server_error_classes(data: &Value) -> BTreeMap<String, &'static str> {
    let mut classes: BTreeMap<String, &'static str> = BTreeMap::new();
    for item in data
        .get("mcp_server_errors")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let (name, text): (String, String) = match item {
            Value::String(raw) => {
                let trimmed = raw.trim();
                let (name, text) = trimmed
                    .split_once(':')
                    .or_else(|| trimmed.split_once(' '))
                    .unwrap_or((trimmed, ""));
                (name.trim().to_owned(), text.to_owned())
            }
            _ => match server_name(item) {
                Some(name) => (name.to_owned(), failure_text(item)),
                None => continue,
            },
        };
        if valid_mcp_connector_name(&name) && !text.is_empty() {
            classes.insert(name, classify_failure(&text));
        }
    }
    classes
}

fn normalized_kind(value: &Value) -> String {
    value
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .bytes()
        .filter(u8::is_ascii_alphanumeric)
        .map(|byte| char::from(byte.to_ascii_lowercase()))
        .collect()
}

// #9135: a provider failure text is mapped to a status class here and never stored or shown.
#[must_use]
pub fn classify_failure(text: &str) -> &'static str {
    let text = text.to_ascii_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|needle| text.contains(needle));
    if has(&[
        "auth",
        "401",
        "unauthorized",
        "forbidden",
        "login",
        "sign in",
        "api key",
        "api_key",
        "credential",
        "expired token",
        "invalid token",
        "revoked token",
        "token expired",
    ]) {
        "needs-auth"
    } else if has(&["timed out", "timeout", "deadline"]) {
        "timed_out"
    } else if has(&[
        "disabled",
        "not allowed",
        "denied by",
        "policy",
        "invalid config",
    ]) {
        "refused_by_configuration"
    } else if has(&[
        "refused",
        "unreachable",
        "connect",
        "dns",
        "no such host",
        "closed",
        "spawn",
        "enoent",
        "not found",
    ]) {
        "unreachable"
    } else {
        "failed"
    }
}

fn failure_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Object(map) => ["error", "message", "reason"]
            .iter()
            .filter_map(|key| map.get(*key))
            .map(failure_text)
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    }
}

fn server_name(value: &Value) -> Option<&str> {
    ["server", "name", "server_name", "serverName"]
        .iter()
        .find_map(|key| value.get(*key).and_then(Value::as_str))
        .map(str::trim)
        .filter(|name| valid_mcp_connector_name(name))
}

fn startup_status(value: &Value) -> Option<&'static str> {
    let status = value.get("status")?;
    let state = status
        .as_str()
        .or_else(|| status.get("state").and_then(Value::as_str))?
        .to_ascii_lowercase();
    match state.as_str() {
        "ready" => Some("connected"),
        "starting" => Some("pending"),
        "cancelled" | "canceled" => Some("unknown"),
        "failed" => Some(classify_failure(&failure_text(status))),
        _ => None,
    }
}

// #9135: Codex reports connector startup and MCP tool calls in its event stream; only a tool that ran proves its tools loaded.
#[must_use]
pub fn parse_codex_event(data: &Value) -> Option<SeatMcpObservation> {
    let body = ["msg", "payload", "params"]
        .iter()
        .filter_map(|key| data.get(*key))
        .find(|inner| inner.is_object())
        .unwrap_or(data);
    let mut servers: BTreeMap<String, String> = BTreeMap::new();
    let mut tools = Vec::new();
    match normalized_kind(body).as_str() {
        "mcpstartupupdate" | "mcpserverstartupstatusupdated" => {
            servers.insert(
                server_name(body)?.to_owned(),
                startup_status(body)?.to_owned(),
            );
        }
        "mcpstartupcomplete" => {
            for name in body.get("ready").and_then(Value::as_array)? {
                if let Some(name) = name.as_str().filter(|n| valid_mcp_connector_name(n)) {
                    servers.insert(name.to_owned(), "connected".to_owned());
                }
            }
            for key in ["failed", "cancelled"] {
                for item in body
                    .get(key)
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    if let Some(name) = server_name(item) {
                        let status = if key == "failed" {
                            classify_failure(&failure_text(item))
                        } else {
                            "unknown"
                        };
                        servers.insert(name.to_owned(), status.to_owned());
                    }
                }
            }
        }
        _ => {
            let item = body.get("item").filter(|item| item.is_object())?;
            if normalized_kind(item) != "mcptoolcall" {
                return None;
            }
            let server = server_name(item)?;
            let tool = item
                .get("tool")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|tool| valid_mcp_connector_name(tool));
            // #9362: only an affirmatively completed call proves its tools loaded; a failed call keeps only its failure class.
            match item
                .get("status")
                .and_then(Value::as_str)
                .map(|status| status.trim().to_ascii_lowercase())
                .as_deref()
            {
                Some("failed") => {
                    servers.insert(
                        server.to_owned(),
                        classify_failure(&failure_text(item)).to_owned(),
                    );
                }
                Some("completed") => {
                    let Some(tool) = tool else {
                        return None;
                    };
                    servers.insert(server.to_owned(), "connected".to_owned());
                    tools.push(ObservedMcpTool {
                        name: format!("mcp__{server}__{tool}"),
                        server: Some(server.to_owned()),
                        tool: Some(tool.to_owned()),
                    });
                }
                _ => return None,
            }
        }
    }
    (!servers.is_empty()).then(|| SeatMcpObservation {
        observed_at: Utc::now(),
        servers: servers
            .into_iter()
            .map(|(name, status)| ObservedMcpServer { name, status })
            .collect(),
        tools,
    })
}

// #9362: a Codex event adds to this invocation's observation; a server that has a loaded tool is not downgraded by a later status.
pub fn record_from_codex_event(session_id: Uuid, data: &Value) {
    if let Some(update) = parse_codex_event(data) {
        merge_observation(session_id, update);
    }
}

// #9362: the provider adapter emits sanitized evidence at the boundary; the recorder merges it like a raw event.
pub const CODEX_MCP_EVIDENCE_EVENT: &str = "codex_mcp_evidence";

fn merge_observation(session_id: Uuid, mut update: SeatMcpObservation) {
    if let Some(mut current) = get(session_id) {
        let loaded: BTreeSet<String> = current
            .tools
            .iter()
            .chain(update.tools.iter())
            .filter_map(|tool| tool.server.clone())
            .collect();
        update
            .servers
            .retain(|server| !loaded.contains(&server.name) || server.status == "connected");
        current
            .servers
            .retain(|server| !update.servers.iter().any(|new| new.name == server.name));
        current.servers.append(&mut update.servers);
        current.tools.append(&mut update.tools);
        update = current;
    }
    record(session_id, update);
}

fn record_from_sanitized_evidence(session_id: Uuid, data: &Value) {
    let Ok(update) = serde_json::from_value::<SanitizedEvidence>(data.clone()) else {
        return;
    };
    merge_observation(
        session_id,
        SeatMcpObservation {
            observed_at: Utc::now(),
            servers: update.servers,
            tools: update.tools,
        },
    );
}

#[derive(serde::Deserialize)]
struct SanitizedEvidence {
    #[serde(default)]
    servers: Vec<ObservedMcpServer>,
    #[serde(default)]
    tools: Vec<ObservedMcpTool>,
}

pub fn record_from_stream_event(session_id: Uuid, event_type: &str, data: &Value) {
    match event_type {
        "system" => record_from_claude_init(session_id, data),
        CODEX_MCP_EVIDENCE_EVENT => record_from_sanitized_evidence(session_id, data),
        "assistant" | "user" | "result" => {}
        _ => record_from_codex_event(session_id, data),
    }
}

pub fn record_from_claude_init(session_id: Uuid, data: &Value) {
    if let Some(observation) = parse_claude_init(data) {
        record(session_id, observation);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // #9378: the bare needle `token` was dropped from needs-auth; only the named auth texts classify as it.
    #[test]
    fn classify_failure_pins_the_needs_auth_boundary() {
        for text in [
            "missing token",
            "token required",
            "bad token length",
            "tokenizer crashed",
        ] {
            assert_eq!(classify_failure(text), "failed", "{text}");
        }
        for text in [
            "401 Unauthorized",
            "Please login first",
            "invalid token",
            "Expired token",
            "token expired",
            "revoked token",
            "API key rejected",
            "api_key missing",
            "credential rejected",
            "sign in required",
            "forbidden",
        ] {
            assert_eq!(classify_failure(text), "needs-auth", "{text}");
        }
    }

    #[test]
    fn parse_claude_init_extracts_sanitized_servers_and_mcp_tools_only() {
        let init = json!({
            "subtype": "init",
            "mcp_servers": [
                {"name": "rsi-agent", "status": "connected", "url": "https://secret-token@example.com"},
                {"name": "linear", "status": "Needs-Auth", "env": {"API_KEY": "sk-secret-canary"}},
                {"name": "bad", "status": "https://leak@example.com/path"}
            ],
            "tools": [
                "Bash",
                "Read",
                "mcp__rsi-agent__rsi_control_status",
                "mcp__linear__list_issues",
                "mcp__linear__list_issues"
            ]
        });
        let obs = parse_claude_init(&init).expect("init observation");
        assert_eq!(
            obs.servers,
            vec![
                ObservedMcpServer {
                    name: "bad".into(),
                    status: "unknown".into(),
                },
                ObservedMcpServer {
                    name: "linear".into(),
                    status: "needs-auth".into(),
                },
                ObservedMcpServer {
                    name: "rsi-agent".into(),
                    status: "connected".into(),
                },
            ]
        );
        assert_eq!(
            obs.tools,
            vec![
                ObservedMcpTool {
                    name: "mcp__rsi-agent__rsi_control_status".into(),
                    server: Some("rsi-agent".into()),
                    tool: Some("rsi_control_status".into()),
                },
                ObservedMcpTool {
                    name: "mcp__linear__list_issues".into(),
                    server: Some("linear".into()),
                    tool: Some("list_issues".into()),
                },
            ]
        );
        let serialized = serde_json::to_string(&obs.servers).unwrap();
        assert!(!serialized.contains("sk-secret-canary"));
        assert!(!serialized.contains("secret-token"));
        assert!(!serialized.contains("leak@example.com"));
    }

    #[test]
    fn a_new_invocation_drops_the_previous_observation_and_keeps_its_launch_shape() {
        let id = Uuid::new_v4();
        begin_invocation(id, false);
        record_from_claude_init(
            id,
            &json!({"subtype": "init", "mcp_servers": [{"name": "docs", "status": "connected"}]}),
        );
        assert!(get(id).is_some());
        assert!(!launch_evidence_only(id));
        begin_invocation(id, true);
        assert!(get(id).is_none());
        assert!(launch_evidence_only(id));
        clear(id);
        assert!(!launch_evidence_only(id));
    }

    #[test]
    fn a_bridge_observation_marks_unavailable_servers_and_lets_connected_win() {
        let observed = observation_from_bridge(
            [
                ("down".to_owned(), "unavailable"),
                ("both".to_owned(), "pending_approval"),
                ("bad name".to_owned(), "unavailable"),
            ],
            ["both".to_owned(), "up".to_owned()],
            [(
                "mcp__up__ping".to_owned(),
                "up".to_owned(),
                "ping".to_owned(),
            )],
        );
        let servers: Vec<(&str, &str)> = observed
            .servers
            .iter()
            .map(|server| (server.name.as_str(), server.status.as_str()))
            .collect();
        assert_eq!(
            servers,
            [
                ("both", "connected"),
                ("down", "unavailable"),
                ("up", "connected")
            ]
        );
        assert_eq!(observed.tools.len(), 1);
        assert_eq!(observed.tools[0].server.as_deref(), Some("up"));
    }

    #[test]
    fn claude_failed_servers_are_classified_from_named_errors_without_their_text() {
        let init = json!({
            "subtype": "init",
            "mcp_servers": [
                {"name": "slow", "status": "failed"},
                {"name": "down", "status": "failed"},
                {"name": "auth", "status": "failed"},
                {"name": "blind", "status": "failed"},
                {"name": "up", "status": "connected"}
            ],
            "mcp_server_errors": [
                {"name": "slow", "error": "request timed out after 30000ms (token sk-secret-canary-9362)"},
                "down: connect ECONNREFUSED 127.0.0.1:8080",
                {"name": "auth", "error": "401 Unauthorized: login required"}
            ],
            "tools": []
        });
        let obs = parse_claude_init(&init).expect("init observation");
        let statuses: Vec<(&str, &str)> = obs
            .servers
            .iter()
            .map(|s| (s.name.as_str(), s.status.as_str()))
            .collect();
        assert_eq!(
            statuses,
            [
                ("auth", "needs-auth"),
                ("blind", "failed"),
                ("down", "unreachable"),
                ("slow", "timed_out"),
                ("up", "connected")
            ]
        );
        assert!(obs.tools.is_empty());
        let serialized = serde_json::to_string(&obs).unwrap();
        assert!(!serialized.contains("sk-secret-canary-9362"));
        assert!(!serialized.contains("ECONNREFUSED"));
        assert!(!serialized.contains("timed out after"));
    }

    #[test]
    fn a_codex_tool_call_counts_as_loaded_only_on_affirmative_completion() {
        let id = Uuid::new_v4();
        begin_invocation(id, false);
        record_from_codex_event(
            id,
            &json!({"type": "item.started", "item": {"type": "mcp_tool_call",
                "server": "docs", "tool": "search", "status": "in_progress"}}),
        );
        assert!(get(id).is_none(), "an in-progress call is no evidence");
        record_from_codex_event(
            id,
            &json!({"type": "item.completed", "item": {"type": "mcp_tool_call",
                "server": "docs", "tool": "search", "status": "failed",
                "error": "connect ECONNREFUSED secret-token-9362"}}),
        );
        let obs = get(id).expect("failed call evidence");
        assert_eq!(obs.servers.len(), 1);
        assert_eq!(obs.servers[0].name, "docs");
        assert_eq!(obs.servers[0].status, "unreachable");
        assert!(obs.tools.is_empty(), "a failed call loads no tools");
        clear(id);

        for (server, item) in [
            (
                "cancelled",
                json!({"type": "item.completed", "item": {"type": "mcp_tool_call",
                "server": "wiki", "tool": "fetch", "status": "cancelled"}}),
            ),
            (
                "missing-status",
                json!({"type": "item.completed", "item": {"type": "mcp_tool_call",
                "server": "ketch", "tool": "fetch"}}),
            ),
            (
                "invalid-tool",
                json!({"type": "item.completed", "item": {"type": "mcp_tool_call",
                "server": "bad", "tool": "not a valid name!", "status": "completed"}}),
            ),
            (
                "oversized-tool",
                json!({"type": "item.completed", "item": {"type": "mcp_tool_call",
                "server": "bad", "tool": "t".repeat(512), "status": "completed"}}),
            ),
        ] {
            let id = Uuid::new_v4();
            begin_invocation(id, false);
            record_from_codex_event(id, &item);
            assert!(get(id).is_none(), "{server} must not count as loaded");
            clear(id);
        }
    }

    #[test]
    fn cancelled_codex_startups_stay_unknown() {
        let id = Uuid::new_v4();
        begin_invocation(id, false);
        record_from_codex_event(
            id,
            &json!({"type": "mcp_startup_update", "server": "docs", "status": {"state": "cancelled"}}),
        );
        record_from_codex_event(
            id,
            &json!({"type": "mcp_startup_complete", "ready": [], "failed": [],
                "cancelled": [{"server": "linear"}]}),
        );
        let obs = get(id).expect("cancelled startup evidence");
        let statuses: Vec<(&str, &str)> = obs
            .servers
            .iter()
            .map(|s| (s.name.as_str(), s.status.as_str()))
            .collect();
        assert_eq!(statuses, [("docs", "unknown"), ("linear", "unknown")]);
        clear(id);
    }

    #[test]
    fn sanitized_codex_evidence_events_merge_and_keep_loaded_tools() {
        let id = Uuid::new_v4();
        begin_invocation(id, false);
        record_from_stream_event(
            id,
            CODEX_MCP_EVIDENCE_EVENT,
            &json!({"servers": [{"name": "docs", "status": "connected"}],
                "tools": [{"name": "mcp__docs__search", "server": "docs", "tool": "search"}]}),
        );
        record_from_stream_event(
            id,
            CODEX_MCP_EVIDENCE_EVENT,
            &json!({"servers": [{"name": "docs", "status": "timed_out"}], "tools": []}),
        );
        let obs = get(id).expect("merged evidence");
        assert_eq!(obs.servers[0].status, "connected");
        assert_eq!(obs.tools.len(), 1);
        assert_eq!(obs.tools[0].server.as_deref(), Some("docs"));
        clear(id);
    }

    #[test]
    fn codex_startup_failures_are_typed_and_never_carry_the_provider_text() {
        let id = Uuid::new_v4();
        begin_invocation(id, false);
        record_from_codex_event(
            id,
            &json!({"type": "mcp_startup_update", "server": "linear",
                "status": {"state": "failed", "error": "401 Unauthorized for https://secret.example/t0ken"}}),
        );
        record_from_codex_event(
            id,
            &json!({"msg": {"type": "mcp_startup_complete", "ready": ["docs"],
                "failed": [{"server": "slow", "error": "request timed out"}], "cancelled": []}}),
        );
        record_from_codex_event(
            id,
            &json!({"type": "item.completed", "item": {"type": "mcp_tool_call",
                "server": "docs", "tool": "search", "status": "completed"}}),
        );
        let obs = get(id).expect("observed");
        let statuses: Vec<(&str, &str)> = obs
            .servers
            .iter()
            .map(|s| (s.name.as_str(), s.status.as_str()))
            .collect();
        assert_eq!(
            statuses,
            [
                ("docs", "connected"),
                ("linear", "needs-auth"),
                ("slow", "timed_out")
            ]
        );
        assert_eq!(obs.tools[0].name, "mcp__docs__search");
        assert!(!format!("{obs:?}").contains("t0ken"));
        clear(id);
    }

    #[test]
    fn a_repaired_connector_is_loaded_by_the_next_invocation_of_the_same_seat() {
        let id = Uuid::new_v4();
        begin_invocation(id, false);
        record_from_claude_init(
            id,
            &json!({"subtype": "init", "mcp_servers": [{"name": "docs", "status": "needs-auth"}], "tools": []}),
        );
        assert_eq!(get(id).unwrap().servers[0].status, "needs-auth");
        begin_invocation(id, false);
        assert!(get(id).is_none());
        record_from_claude_init(
            id,
            &json!({"subtype": "init", "mcp_servers": [{"name": "docs", "status": "connected"}],
                "tools": ["mcp__docs__search"]}),
        );
        assert_eq!(get(id).unwrap().tools[0].server.as_deref(), Some("docs"));
        clear(id);
    }

    #[test]
    fn record_and_get_round_trip() {
        let id = Uuid::new_v4();
        record_from_claude_init(
            id,
            &json!({
                "subtype": "init",
                "mcp_servers": [{"name": "docs", "status": "connected"}],
                "tools": ["mcp__docs__search"]
            }),
        );
        let obs = get(id).expect("stored");
        assert_eq!(obs.servers.len(), 1);
        assert_eq!(obs.tools.len(), 1);
        clear(id);
        assert!(get(id).is_none());
    }
}
