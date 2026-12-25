//! Value types of the stdio MCP client: what a server is launched with, its
//! limits, what it lists and returns, and the redaction of launch secrets.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use serde::Serialize;
use serde_json::Value;

/// The launch grace: one server's handshake and first tool list. Servers are
/// connected in parallel, so it also bounds a launch with any number of them.
const DEFAULT_INITIALIZE_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(120);
const DEFAULT_CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_MAX_TOOLS: usize = 256;
const DEFAULT_MAX_DESCRIPTION_BYTES: usize = 16 * 1024;
const DEFAULT_MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const MAX_INLINE_BINARY_BYTES: usize = 1024;

#[derive(Clone)]
pub struct McpServerSpec {
    pub command: PathBuf,
    pub args: Vec<String>,
    pub env_allowlist_pairs: BTreeMap<String, String>,
    pub working_dir: Option<PathBuf>,
}

impl fmt::Debug for McpServerSpec {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("McpServerSpec")
            .field("command", &self.command)
            .field("args", &self.args)
            .field(
                "env_names",
                &self.env_allowlist_pairs.keys().collect::<Vec<_>>(),
            )
            .field("env_values", &"<redacted>")
            .field("working_dir", &self.working_dir)
            .finish()
    }
}

impl McpServerSpec {
    pub fn new(command: impl Into<PathBuf>) -> Self {
        Self {
            command: command.into(),
            args: Vec::new(),
            env_allowlist_pairs: BTreeMap::new(),
            working_dir: None,
        }
    }

    pub fn arg(mut self, arg: impl Into<String>) -> Self {
        self.args.push(arg.into());
        self
    }

    pub fn env_pair(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env_allowlist_pairs.insert(key.into(), value.into());
        self
    }

    pub fn working_dir(mut self, path: impl Into<PathBuf>) -> Self {
        self.working_dir = Some(path.into());
        self
    }
}

#[derive(Debug, Clone, Copy)]
pub struct McpLimits {
    pub initialize_timeout: Duration,
    pub call_timeout: Duration,
    pub cleanup_timeout: Duration,
    pub max_tools: usize,
    pub max_description_bytes: usize,
    pub max_response_bytes: usize,
}

impl Default for McpLimits {
    fn default() -> Self {
        Self {
            initialize_timeout: DEFAULT_INITIALIZE_TIMEOUT,
            call_timeout: DEFAULT_CALL_TIMEOUT,
            cleanup_timeout: DEFAULT_CLEANUP_TIMEOUT,
            max_tools: DEFAULT_MAX_TOOLS,
            max_description_bytes: DEFAULT_MAX_DESCRIPTION_BYTES,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpToolInfo {
    pub name: String,
    pub description: Option<String>,
    pub input_schema: Option<Value>,
    // #7517: the server's `readOnlyHint`; such a call may run beside others.
    pub read_only: bool,
}

impl McpToolInfo {
    /// The fingerprint of this definition as listed (#7517).
    #[must_use]
    pub fn fingerprint(&self) -> String {
        super::catalog::fingerprint(
            &self.name,
            self.description.as_deref(),
            self.input_schema.as_ref(),
            self.read_only,
        )
    }
}

impl From<&McpToolInfo> for rsi_common::mcp::McpToolDefinition {
    fn from(tool: &McpToolInfo) -> Self {
        Self {
            name: tool.name.clone(),
            description: tool.description.clone(),
            input_schema: tool.input_schema.clone(),
            read_only: tool.read_only,
        }
    }
}

impl From<rsi_common::mcp::McpToolDefinition> for McpToolInfo {
    fn from(tool: rsi_common::mcp::McpToolDefinition) -> Self {
        Self {
            name: tool.name,
            description: tool.description,
            input_schema: tool.input_schema,
            read_only: tool.read_only,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct McpToolCallOutput {
    pub is_error: bool,
    pub text: String,
    pub structured_content: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpError {
    InvalidCommand,
    Spawn,
    OutsideFence(PathBuf),
    InitializeTimeout,
    CallTimeout,
    Cancelled,
    CleanupTimeout,
    ResponseTooLarge,
    ToolCountExceeded,
    DescriptionTooLarge,
    OutputTooLarge,
    Protocol,
    EgressDenied,
    EgressOffline,
    RedirectRefused,
    SignInRequired,
}

impl McpError {
    /// #1383: the closed `reason` an `mcp_server_unavailable` event names for a remote server.
    #[must_use]
    pub const fn unavailable_reason(&self) -> Option<&'static str> {
        match self {
            Self::EgressDenied => Some("egress_denied"),
            Self::EgressOffline => Some("egress_offline"),
            Self::RedirectRefused => Some("egress_redirect_refused"),
            Self::SignInRequired => Some("sign_in_required"),
            _ => None,
        }
    }
}

impl std::fmt::Display for McpError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidCommand => formatter.write_str("MCP command must be an absolute path"),
            Self::Spawn => formatter.write_str("MCP server process could not be spawned"),
            Self::OutsideFence(path) => write!(
                formatter,
                "{}: the MCP server command {} is outside the worker filesystem fence's grants; grant it in {} to run this server under enforce",
                rsi_common::worker_fs_isolation::REASON_UNSUPPORTED,
                path.display(),
                rsi_common::worker_fs_isolation::EXTRA_PATHS_FIELD
            ),
            Self::InitializeTimeout => formatter.write_str("MCP initialization timed out"),
            Self::CallTimeout => formatter.write_str("MCP tool call timed out"),
            Self::Cancelled => formatter.write_str("MCP tool call was cancelled"),
            Self::CleanupTimeout => formatter.write_str("MCP server cleanup timed out"),
            Self::ResponseTooLarge => formatter.write_str("MCP response exceeded its byte limit"),
            Self::ToolCountExceeded => formatter.write_str("MCP tool count exceeded its limit"),
            Self::DescriptionTooLarge => {
                formatter.write_str("MCP tool description exceeded its byte limit")
            }
            Self::OutputTooLarge => formatter.write_str("MCP tool output exceeded its byte limit"),
            Self::Protocol => formatter.write_str("MCP protocol error"),
            Self::EgressDenied => {
                formatter.write_str("egress_denied: the MCP server address is refused by policy")
            }
            Self::EgressOffline => {
                formatter.write_str("egress_offline: network egress is off for this session")
            }
            Self::RedirectRefused => formatter.write_str(
                "egress_redirect_refused: the MCP server answered with a redirect, which is never followed",
            ),
            Self::SignInRequired => formatter
                .write_str("mcp_sign_in_required: this MCP server needs operator sign-in"),
        }
    }
}

impl std::error::Error for McpError {}

/// Format: `<omitted: 4096 base64 bytes>` replaces a long image, audio or blob payload.
// #7967: a text route cannot read base64, so only the block's description stays.
#[must_use]
pub fn bound_binary_content(mut block: Value) -> Value {
    let payload = match block.get("type").and_then(Value::as_str) {
        Some("image" | "audio") => block.get_mut("data"),
        Some("resource") => block.pointer_mut("/resource/blob"),
        _ => None,
    };
    if let Some(Value::String(data)) = payload
        && data.len() > MAX_INLINE_BINARY_BYTES
    {
        *data = format!("<omitted: {} base64 bytes>", data.len());
    }
    block
}

/// `value` with every non-empty launch secret replaced by `<redacted>`.
/// Defense-in-depth only: the child already receives the secret and may
/// re-encode it.
#[must_use]
pub fn redact(secrets: &[String], value: &str) -> String {
    let mut value = value.to_string();
    for secret in secrets {
        if !secret.is_empty() {
            value = value.replace(secret, "<redacted>");
        }
    }
    value
}

/// [`redact`] over every string and object key of `value`. Keys that collide
/// after redaction keep their values under `key#N`.
#[must_use]
pub fn redact_json(secrets: &[String], value: Value) -> Value {
    match value {
        Value::String(text) => Value::String(redact(secrets, &text)),
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|item| redact_json(secrets, item))
                .collect(),
        ),
        Value::Object(fields) => {
            let mut object = serde_json::Map::new();
            // Next free suffix per redacted base: hostile key collisions
            // stay linear instead of rescanning from #1 for every key.
            let mut next_suffix: std::collections::HashMap<String, usize> =
                std::collections::HashMap::new();
            for (key, value) in fields {
                let base = redact(secrets, &key);
                let mut redacted_key = base.clone();
                if object.contains_key(&redacted_key) {
                    let suffix = next_suffix.entry(base.clone()).or_insert(1);
                    loop {
                        redacted_key = format!("{base}#{suffix}");
                        *suffix += 1;
                        if !object.contains_key(&redacted_key) {
                            break;
                        }
                    }
                }
                object.insert(redacted_key, redact_json(secrets, value));
            }
            Value::Object(object)
        }
        value => value,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_long_binary_payloads_are_replaced_by_their_size() {
        let long = "A".repeat(MAX_INLINE_BINARY_BYTES + 1);
        let short = "A".repeat(MAX_INLINE_BINARY_BYTES);
        let marker = format!("<omitted: {} base64 bytes>", long.len());
        for kind in ["image", "audio"] {
            assert_eq!(
                bound_binary_content(json!({"type": kind, "data": long, "mimeType": "x/y"})),
                json!({"type": kind, "data": marker, "mimeType": "x/y"})
            );
            let kept = json!({"type": kind, "data": short, "mimeType": "x/y"});
            assert_eq!(bound_binary_content(kept.clone()), kept);
        }
        assert_eq!(
            bound_binary_content(
                json!({"type": "resource", "resource": {"uri": "file:///a", "blob": long}})
            ),
            json!({"type": "resource", "resource": {"uri": "file:///a", "blob": marker}})
        );
        for textual in [
            json!({"type": "resource", "resource": {"uri": "file:///a", "text": long}}),
            json!({"type": "resource_link", "uri": "file:///a", "name": long}),
        ] {
            assert_eq!(bound_binary_content(textual.clone()), textual);
        }
    }

    #[test]
    fn redaction_covers_strings_keys_and_colliding_keys() {
        let secrets = vec!["s3cret".to_string(), String::new()];
        assert_eq!(redact(&secrets, "a s3cret b"), "a <redacted> b");
        let redacted = redact_json(
            &secrets,
            json!({"s3cret": "outer", "<redacted>": 1, "list": [{"k": "s3cret"}]}),
        );
        assert_eq!(redacted["list"][0]["k"], "<redacted>");
        let keys: Vec<&String> = redacted.as_object().expect("object").keys().collect();
        assert_eq!(keys, ["<redacted>", "<redacted>#1", "list"]);
    }
}
