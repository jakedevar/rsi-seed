use crate::types::SessionProvider;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::PathBuf;
use uuid::Uuid;

pub const MAX_REQUIRED_MCP_CONNECTORS: usize = 32;
pub const MAX_MCP_CONNECTOR_NAME_BYTES: usize = 128;
pub const MAX_OBSERVED_STATUS_BYTES: usize = 32;

pub const REFUSAL_REQUIRED_MCP_CONNECTOR_MISSING: &str = "required_mcp_connector_missing";

pub const METHOD_PREVIEW_LAUNCH_MCP_CONNECTORS: &str = "PreviewLaunchMcpConnectors";
pub const METHOD_GET_SEAT_MCP: &str = "GetSeatMcp";
pub const METHOD_AGENT_PREVIEW_MCP_CONNECTORS: &str = "AgentPreviewMcpConnectors";
pub const METHOD_AGENT_GET_SEAT_MCP: &str = "AgentGetSeatMcp";

pub const CONFIGURED_ONLY_NOTE: &str = "configured_only: lists MCP connectors configured for this launch; reachability and authentication are not checked";
pub const OBSERVED_SEAT_NOTE: &str = "observed: lists MCP servers and tools reported by this seat at runtime (reported status, not a fresh reachability probe)";
pub const UNOBSERVED_SEAT_NOTE: &str = "configured_only: no runtime MCP server or tool report has been observed from this seat; configured_connectors reflects configuration only and does not prove reachability";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpConnectorSource {
    DaemonAgentMcp,
    DaemonOperatorMcp,
    ClaudeUserConfig,
    ClaudeProjectLocalConfig,
    ProjectMcpJson,
    CodexUserConfig,
    ProjectCodexConfig,
    AntigravityUserConfig,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpConnectorStateKind {
    Configured,
    Observed,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreviewLaunchKind {
    #[default]
    Worker,
    Direct,
}

impl PreviewLaunchKind {
    #[must_use]
    pub const fn default_sandboxed(self) -> bool {
        matches!(self, Self::Worker)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreviewMcpConnector {
    pub name: String,
    pub source: McpConnectorSource,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpSettingSource {
    User,
    Local,
    Project,
}

impl McpSettingSource {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Local => "local",
            Self::Project => "project",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpConnectorExclusionReason {
    SettingSourceNotLoaded,
}

// #9412: a server found in a config source the launch does not load (managed agents pass `--setting-sources project`); reported, never counted as available.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExcludedMcpConnector {
    pub name: String,
    pub source: McpConnectorSource,
    pub setting_source: McpSettingSource,
    pub reason: McpConnectorExclusionReason,
}

pub const EXCLUDED_CONNECTOR_SUPPORTED_PATH: &str = "declare it in the project's .mcp.json and approve it for the project (project MCP approval); managed agent launches load no user-scope or local-scope servers, the project .mcp.json is dropped only when provider_skill_delivery is explicit or a managed launch runs with claude_config_isolation on, and an unmanaged Settings launch keeps the project .mcp.json";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreviewLaunchMcpConnectorsParams {
    #[serde(default)]
    pub project_id: Option<Uuid>,
    #[serde(default)]
    pub working_dir: Option<PathBuf>,
    pub provider: SessionProvider,
    #[serde(default)]
    pub launch_kind: PreviewLaunchKind,
    #[serde(default)]
    pub sandboxed: Option<bool>,
    #[serde(default)]
    pub evidence_only: bool,
    #[serde(default)]
    pub required_mcp_connectors: Vec<String>,
}

impl PreviewLaunchMcpConnectorsParams {
    /// # Errors
    /// Returns a static error class when `project_id` is nil or `required_mcp_connectors` is invalid.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.project_id.is_some_and(|id| id.is_nil()) {
            return Err("mcp_connector_preview_invalid_project_id");
        }
        validate_required_mcp_connectors(&self.required_mcp_connectors)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentPreviewMcpConnectorsParams {
    #[serde(default)]
    pub project_id: Option<Uuid>,
    pub provider: SessionProvider,
    #[serde(default)]
    pub launch_kind: PreviewLaunchKind,
    #[serde(default)]
    pub sandboxed: Option<bool>,
    #[serde(default)]
    pub evidence_only: bool,
    #[serde(default)]
    pub required_mcp_connectors: Vec<String>,
}

impl AgentPreviewMcpConnectorsParams {
    /// # Errors
    /// Returns a static error class when `project_id` is nil or `required_mcp_connectors` is invalid.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.project_id.is_some_and(|id| id.is_nil()) {
            return Err("mcp_connector_preview_invalid_project_id");
        }
        validate_required_mcp_connectors(&self.required_mcp_connectors)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreviewLaunchMcpConnectorsResult {
    pub provider: SessionProvider,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<Uuid>,
    pub launch_kind: PreviewLaunchKind,
    pub state_kind: McpConnectorStateKind,
    pub state_note: String,
    pub connectors: Vec<PreviewMcpConnector>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excluded: Vec<ExcludedMcpConnector>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_required: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObservedMcpServer {
    pub name: String,
    pub status: String,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObservedMcpTool {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SeatConnectorState {
    ToolsLoaded,
    NotSignedIn,
    Unreachable,
    TimedOut,
    RefusedByConfiguration,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeatConnectorStatus {
    pub name: String,
    pub state: SeatConnectorState,
}

#[must_use]
pub fn seat_connector_statuses(
    configured: &[PreviewMcpConnector],
    servers: &[ObservedMcpServer],
    tools: &[ObservedMcpTool],
) -> Vec<SeatConnectorStatus> {
    let mut names: Vec<_> = configured
        .iter()
        .map(|connector| connector.name.as_str())
        .collect();
    names.sort_unstable();
    names.dedup();
    names
        .into_iter()
        .map(|name| {
            let state = if tools
                .iter()
                .any(|tool| tool.server.as_deref() == Some(name))
            {
                SeatConnectorState::ToolsLoaded
            } else {
                match servers
                    .iter()
                    .find(|server| server.name == name)
                    .map(|server| server.status.as_str())
                {
                    Some("needs-auth" | "needs_auth" | "not_signed_in") => {
                        SeatConnectorState::NotSignedIn
                    }
                    Some("unreachable") => SeatConnectorState::Unreachable,
                    Some("timeout" | "timed_out") => SeatConnectorState::TimedOut,
                    Some("refused_by_configuration" | "disabled") => {
                        SeatConnectorState::RefusedByConfiguration
                    }
                    _ => SeatConnectorState::Unknown,
                }
            };
            SeatConnectorStatus {
                name: name.to_owned(),
                state,
            }
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GetSeatMcpParams {
    pub session_id: Uuid,
}

impl GetSeatMcpParams {
    /// # Errors
    /// Returns a static error class when `session_id` is nil.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.session_id.is_nil() {
            return Err("seat_mcp_invalid_session_id");
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentGetSeatMcpParams {
    #[serde(default)]
    pub session_id: Option<Uuid>,
}

impl AgentGetSeatMcpParams {
    /// # Errors
    /// Returns a static error class when `session_id` is nil.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.session_id.is_some_and(|id| id.is_nil()) {
            return Err("seat_mcp_invalid_session_id");
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeatMcpResult {
    pub session_id: Uuid,
    pub provider: SessionProvider,
    pub state_kind: McpConnectorStateKind,
    pub state_note: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_at: Option<DateTime<Utc>>,
    pub servers: Vec<ObservedMcpServer>,
    pub tools: Vec<ObservedMcpTool>,
    pub configured_connectors: Vec<PreviewMcpConnector>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excluded_connectors: Vec<ExcludedMcpConnector>,
    #[serde(default)]
    pub connector_statuses: Vec<SeatConnectorStatus>,
    #[serde(default)]
    pub next_turn_reload: bool,
}

// #9135: these providers start a fresh CLI each turn, so the seat's next turn re-reads the repaired connector; others cannot.
#[must_use]
pub const fn reloads_connectors_next_turn(provider: SessionProvider) -> bool {
    matches!(
        provider,
        SessionProvider::Claude | SessionProvider::Codex | SessionProvider::Pioneer
    )
}

// #9362: an OpenRouter or Bedrock seat on the Codex CLI route starts that same fresh CLI each turn.
#[must_use]
pub const fn reloads_connectors_next_turn_on_route(
    provider: SessionProvider,
    codex_cli_route: bool,
) -> bool {
    reloads_connectors_next_turn(provider)
        || (codex_cli_route
            && matches!(
                provider,
                SessionProvider::OpenRouter | SessionProvider::Bedrock
            ))
}

#[must_use]
pub fn valid_mcp_connector_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_MCP_CONNECTOR_NAME_BYTES
        && name.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
}

#[must_use]
pub fn object_or_empty(params: serde_json::Value) -> serde_json::Value {
    if params.is_null() {
        serde_json::json!({})
    } else {
        params
    }
}
/// # Errors
/// Returns the deserialization or validation message for a malformed request.
pub fn parse_checked<T: serde::de::DeserializeOwned>(
    value: serde_json::Value,
    check: impl FnOnce(&T) -> Result<(), &'static str>,
) -> Result<T, String> {
    let params = serde_json::from_value(value).map_err(|e| format!("Invalid params: {e}"))?;
    check(&params).map_err(str::to_owned)?;
    Ok(params)
}

/// # Errors
/// Returns a static error class when the connector list exceeds bounds or holds an invalid name.
pub fn validate_required_mcp_connectors(names: &[String]) -> Result<(), &'static str> {
    if names.len() > MAX_REQUIRED_MCP_CONNECTORS {
        return Err("required_mcp_connectors_exceeds_limit");
    }
    for name in names {
        if !valid_mcp_connector_name(name) {
            return Err("required_mcp_connector_name_invalid");
        }
    }
    Ok(())
}

#[must_use]
pub fn missing_required_connectors(
    required: &[String],
    available: &[PreviewMcpConnector],
) -> Vec<String> {
    let available_names: HashSet<&str> = available.iter().map(|c| c.name.as_str()).collect();
    let mut seen = HashSet::new();
    let mut missing = Vec::new();
    for name in required {
        if !available_names.contains(name.as_str()) && seen.insert(name.as_str()) {
            missing.push(name.clone());
        }
    }
    missing
}

#[must_use]
pub fn format_missing_required_refusal(
    provider: SessionProvider,
    missing: &[String],
    excluded: &[ExcludedMcpConnector],
) -> String {
    let provider_label = match provider {
        SessionProvider::Claude => "claude",
        SessionProvider::Codex => "codex",
        SessionProvider::Pioneer => "pioneer",
        SessionProvider::OpenRouter => "openrouter",
        SessionProvider::Bedrock => "bedrock",
        SessionProvider::Local => "local",
        SessionProvider::Antigravity => "antigravity",
        SessionProvider::CodexAppServer => "codex_app_server",
        SessionProvider::Harness => "harness",
    };
    let mut message = format!(
        "{REFUSAL_REQUIRED_MCP_CONNECTOR_MISSING}: missing required MCP connector(s) for {provider_label}: {}",
        missing.join(", ")
    );
    let mut any_excluded = false;
    for name in missing {
        if let Some(hit) = excluded.iter().find(|hit| &hit.name == name) {
            any_excluded = true;
            message.push_str(&format!(
                "; {name} is excluded: found in the {} setting source, which this launch does not load (setting_source_not_loaded)",
                hit.setting_source.as_str()
            ));
        }
    }
    if any_excluded {
        message.push_str("; supported path: ");
        message.push_str(EXCLUDED_CONNECTOR_SUPPORTED_PATH);
    }
    message
}

#[must_use]
pub fn parse_mcp_tool_name(exposed: &str) -> Option<(String, String)> {
    let rest = exposed.strip_prefix("mcp__")?;
    let (server, tool) = rest.split_once("__")?;
    if !valid_mcp_connector_name(server) || !valid_mcp_connector_name(tool) {
        return None;
    }
    Some((server.to_owned(), tool.to_owned()))
}

#[must_use]
pub fn sanitize_observed_status(raw: &str) -> String {
    let normalized = raw.trim().to_ascii_lowercase();
    if !normalized.is_empty()
        && normalized.len() <= MAX_OBSERVED_STATUS_BYTES
        && normalized.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_')
        })
    {
        normalized
    } else {
        "unknown".to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seat_status_requires_runtime_evidence_and_deduplicates_configuration() {
        let configured = ["auth", "loaded", "unknown", "loaded"].map(|name| PreviewMcpConnector {
            name: name.into(),
            source: McpConnectorSource::ClaudeUserConfig,
        });
        let servers = [
            ObservedMcpServer {
                name: "auth".into(),
                status: "needs-auth".into(),
            },
            ObservedMcpServer {
                name: "unknown".into(),
                status: "connected".into(),
            },
        ];
        let tools = [ObservedMcpTool {
            name: "mcp__loaded__ping".into(),
            server: Some("loaded".into()),
            tool: Some("ping".into()),
        }];
        assert_eq!(
            seat_connector_statuses(&configured, &servers, &tools),
            vec![
                SeatConnectorStatus {
                    name: "auth".into(),
                    state: SeatConnectorState::NotSignedIn
                },
                SeatConnectorStatus {
                    name: "loaded".into(),
                    state: SeatConnectorState::ToolsLoaded
                },
                SeatConnectorStatus {
                    name: "unknown".into(),
                    state: SeatConnectorState::Unknown
                },
            ]
        );
        assert!(
            seat_connector_statuses(&configured, &[], &[])
                .iter()
                .all(|status| status.state == SeatConnectorState::Unknown)
        );
    }

    #[test]
    fn a_configured_connector_whose_tools_did_not_load_is_failed_with_its_class_for_both_providers()
    {
        use crate::seat_mcp::{get, record_from_stream_event};
        use serde_json::json;
        let configured = [PreviewMcpConnector {
            name: "linear".into(),
            source: McpConnectorSource::ProjectMcpJson,
        }];
        let claude = Uuid::new_v4();
        record_from_stream_event(
            claude,
            "system",
            &json!({"subtype": "init", "mcp_servers": [{"name": "linear", "status": "needs-auth"}], "tools": []}),
        );
        let codex = Uuid::new_v4();
        record_from_stream_event(
            codex,
            "mcp_startup_update",
            &json!({"type": "mcp_startup_update", "server": "linear",
                "status": {"state": "failed", "error": "request timed out"}}),
        );
        for (id, want) in [
            (claude, SeatConnectorState::NotSignedIn),
            (codex, SeatConnectorState::TimedOut),
        ] {
            let seen = get(id).expect("observed");
            let got = seat_connector_statuses(&configured, &seen.servers, &seen.tools);
            assert_eq!(got.len(), 1);
            assert_eq!(got[0].state, want);
            crate::seat_mcp::clear(id);
        }
        assert!(reloads_connectors_next_turn(SessionProvider::Claude));
        assert!(reloads_connectors_next_turn(SessionProvider::Codex));
        assert!(!reloads_connectors_next_turn(SessionProvider::Harness));
    }

    #[test]
    fn next_turn_reload_follows_the_effective_launch_route() {
        for provider in [SessionProvider::OpenRouter, SessionProvider::Bedrock] {
            assert!(reloads_connectors_next_turn_on_route(provider, true));
            assert!(!reloads_connectors_next_turn_on_route(provider, false));
        }
        assert!(reloads_connectors_next_turn_on_route(
            SessionProvider::Claude,
            false
        ));
        assert!(reloads_connectors_next_turn_on_route(
            SessionProvider::Codex,
            false
        ));
        assert!(!reloads_connectors_next_turn_on_route(
            SessionProvider::Harness,
            true
        ));
        assert!(!reloads_connectors_next_turn_on_route(
            SessionProvider::Local,
            true
        ));
    }

    #[test]
    fn required_connector_validation_checks_bounds_and_characters() {
        assert_eq!(
            validate_required_mcp_connectors(&["rsi-agent".into(), "linear_v2".into()]),
            Ok(())
        );
        assert!(validate_required_mcp_connectors(&["".into()]).is_err());
        assert!(validate_required_mcp_connectors(&["has space".into()]).is_err());
        assert!(validate_required_mcp_connectors(&["bad\nline".into()]).is_err());
        assert!(
            validate_required_mcp_connectors(&["a".repeat(MAX_MCP_CONNECTOR_NAME_BYTES + 1)])
                .is_err()
        );
        let too_many: Vec<String> = (0..=MAX_REQUIRED_MCP_CONNECTORS)
            .map(|idx| format!("s-{idx}"))
            .collect();
        assert!(validate_required_mcp_connectors(&too_many).is_err());
    }

    #[test]
    fn missing_required_preserves_order_and_deduplicates() {
        let available = vec![PreviewMcpConnector {
            name: "rsi-agent".into(),
            source: McpConnectorSource::DaemonAgentMcp,
        }];
        let required = vec![
            "linear".into(),
            "rsi-agent".into(),
            "docs".into(),
            "linear".into(),
        ];
        assert_eq!(
            missing_required_connectors(&required, &available),
            vec!["linear".to_owned(), "docs".to_owned()]
        );
    }

    #[test]
    fn parse_mcp_tool_name_splits_prefixed_names_only() {
        assert_eq!(
            parse_mcp_tool_name("mcp__linear__list_issues"),
            Some(("linear".into(), "list_issues".into()))
        );
        assert_eq!(parse_mcp_tool_name("Bash"), None);
        assert_eq!(parse_mcp_tool_name("mcp__only_server"), None);
    }

    #[test]
    fn sanitize_observed_status_drops_unsafe_values() {
        assert_eq!(sanitize_observed_status("Connected"), "connected");
        assert_eq!(sanitize_observed_status("needs-auth"), "needs-auth");
        assert_eq!(
            sanitize_observed_status("https://secret-token@example.com/mcp"),
            "unknown"
        );
    }
}
