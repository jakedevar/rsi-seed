// #9635: Closed Seed agent verb catalog (`SEED_VERBS`) and `AgentGetAuthorityCatalog` renderer.
// #9635: Kept 100% standalone inside `rsi-common` (zero external workspace crate deps) so
// #9635: `protocol-rsi-seed` stays self-contained and `seedd`, `seed-agent-mcp`, and `seed-rpc`
// #9635: derive their S1 surfaces from one table (`catalog = dispatch`).

use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

// #9635: Envelope version of the Seed authority catalog response.
pub const SEED_AUTHORITY_CATALOG_SCHEMA_VERSION: u32 = 1;

// #9635: Structured refusal code when an Agent* / rsi_control_* verb is outside `SEED_VERBS`.
pub const AGENT_VERB_NOT_IN_SEED: &str = "agent_verb_not_in_seed";

// #9635: Structured refusal code for malformed `AgentGetAuthorityCatalog` params (including `playbook`).
pub const AUTHORITY_CATALOG_INVALID_REQUEST: &str = "authority_catalog_invalid_request";

// #9635: Structured refusal code when `verb` names neither a `SEED_VERBS` entry nor an Agent* verb.
pub const AUTHORITY_CATALOG_UNKNOWN_VERB: &str = "authority_catalog_unknown_verb";

// #9635: Prefix Claude Code prepends to Seed MCP server tools (`mcp__seed-agent__`).
const SEED_MCP_TOOL_PREFIX: &str = "mcp__seed-agent__";

// #9635: Legacy MCP prefix accepted for compatibility when stripping `verb` names.
const LEGACY_MCP_TOOL_PREFIX: &str = "mcp__rsi-agent__";

// #9635: Audience classification of a Seed verb entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeedVerbKind {
    // #9635: Model-facing `Agent*` control verb exposed via MCP and `seed-rpc`.
    AgentControl,
    // #9635: Unscoped RPC-only read verb (no MCP tool).
    RpcRead,
}

// #9635: One entry in the closed Seed verb table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SeedVerb {
    pub method: &'static str,
    pub tool_name: Option<&'static str>,
    pub kind: SeedVerbKind,
    pub summary: &'static str,
    pub description: &'static str,
    pub parameters_json: &'static str,
    pub example_json: &'static str,
}

impl SeedVerb {
    // #9635: Parse the verb's JSON schema parameters object.
    #[must_use]
    pub fn parameters(&self) -> Value {
        serde_json::from_str(self.parameters_json).expect("static SEED_VERBS schema JSON is valid")
    }

    // #9635: Parse the verb's minimal valid example params object.
    #[must_use]
    pub fn example(&self) -> Value {
        serde_json::from_str(self.example_json).expect("static SEED_VERBS example JSON is valid")
    }

    // #9635: Deterministic offline schema envelope for `seed-rpc --seed <VERB> --schema`.
    #[must_use]
    pub fn envelope_json(&self) -> String {
        let mut envelope = json!({
            "schema_version": SEED_AUTHORITY_CATALOG_SCHEMA_VERSION,
            "method": self.method,
            "description": self.description,
            "parameters": self.parameters(),
            "example": self.example(),
        });
        if let Some(tool) = self.tool_name {
            envelope["native_tool"] = Value::String(tool.to_string());
        }
        serde_json::to_string(&envelope).expect("static SEED_VERBS envelope serializes")
    }

    // #9635: Validate request parameters against this verb's narrowed S1 schema.
    pub fn validate_params(&self, params: &Value) -> Result<(), (&'static str, String)> {
        match self.method {
            "AgentGetAuthorityCatalog" => parse_catalog_request(params).map(|_| ()),
            "GetHealthStatus" | "GetDaemonCapabilities" => {
                if params.is_null() {
                    return Ok(());
                }
                let Some(map) = params.as_object() else {
                    return Err((
                        AUTHORITY_CATALOG_INVALID_REQUEST,
                        format!("{} params must be null or an empty object", self.method),
                    ));
                };
                if !map.is_empty() {
                    return Err((
                        AUTHORITY_CATALOG_INVALID_REQUEST,
                        format!("{} accepts no fields", self.method),
                    ));
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

// #9635: S1 Seed verb table (`catalog = dispatch` invariant: ONLY the 3 methods `seedd`
// #9635: dispatches for tokened sessions right now).
pub const SEED_VERBS: &[SeedVerb] = &[
    SeedVerb {
        method: "AgentGetAuthorityCatalog",
        tool_name: Some("rsi_control_authority_catalog"),
        kind: SeedVerbKind::AgentControl,
        summary: "Inspect the Seed agent verbs available to this session.",
        description: "Inspect the Seed agent verbs available to this session. Pass {} for the summary catalog, {\"fields\": \"full\"} for full descriptions, or {\"verb\": \"<name>\"} for one verb's schema and example.",
        parameters_json: r#"{"type":"object","additionalProperties":false,"properties":{"fields":{"type":"string","enum":["summary","full"],"description":"Catalog detail level: summary (default) or full."},"verb":{"type":"string","description":"Optional Agent* method, rsi_control_* tool name, or mcp__seed-agent__* spelling for one verb's schema and example."}}}"#,
        example_json: r#"{}"#,
    },
    SeedVerb {
        method: "GetHealthStatus",
        tool_name: None,
        kind: SeedVerbKind::RpcRead,
        summary: "Read daemon health status (worker-safe view).",
        description: "Read daemon health status without operator-only startup recovery preservation details.",
        parameters_json: r#"{"type":"object","additionalProperties":false,"properties":{}}"#,
        example_json: r#"{}"#,
    },
    SeedVerb {
        method: "GetDaemonCapabilities",
        tool_name: None,
        kind: SeedVerbKind::RpcRead,
        summary: "Read daemon capabilities and supported protocol flags.",
        description: "Read daemon capabilities and supported protocol flags.",
        parameters_json: r#"{"type":"object","additionalProperties":false,"properties":{}}"#,
        example_json: r#"{}"#,
    },
];

const fn str_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

// #9635: Compile-time invariants: unique methods, unique tool names, and MCP prefix matches identity.
const _: () = {
    let mut i = 0;
    while i < SEED_VERBS.len() {
        let mut j = i + 1;
        while j < SEED_VERBS.len() {
            assert!(!str_eq(SEED_VERBS[i].method, SEED_VERBS[j].method));
            if let (Some(ti), Some(tj)) = (SEED_VERBS[i].tool_name, SEED_VERBS[j].tool_name) {
                assert!(!str_eq(ti, tj));
            }
            j += 1;
        }
        i += 1;
    }
};

// #9635: Strip `mcp__seed-agent__` or `mcp__rsi-agent__` prefix from a catalog verb spelling.
#[must_use]
pub fn strip_mcp_tool_prefix(name: &str) -> &str {
    name.strip_prefix(SEED_MCP_TOOL_PREFIX)
        .or_else(|| name.strip_prefix(LEGACY_MCP_TOOL_PREFIX))
        .unwrap_or(name)
}

// #9635: Look up a `SEED_VERBS` entry by exact RPC method name.
#[must_use]
pub fn by_method(method: &str) -> Option<&'static SeedVerb> {
    SEED_VERBS.iter().find(|entry| entry.method == method)
}

// #9635: Look up a `SEED_VERBS` entry by exact MCP tool name.
#[must_use]
pub fn by_tool_name(name: &str) -> Option<&'static SeedVerb> {
    SEED_VERBS
        .iter()
        .find(|entry| entry.tool_name == Some(name))
}

// #9635: Look up a `SEED_VERBS` entry by method name, tool name, or MCP-prefixed tool name.
#[must_use]
pub fn by_method_or_tool(name: &str) -> Option<&'static SeedVerb> {
    let stripped = strip_mcp_tool_prefix(name);
    SEED_VERBS
        .iter()
        .find(|entry| entry.method == stripped || entry.tool_name == Some(stripped))
}

// #9635: Iterate `SEED_VERBS` entries that expose an MCP tool (`tool_name.is_some()`).
pub fn mcp_tools() -> impl Iterator<Item = &'static SeedVerb> {
    SEED_VERBS.iter().filter(|entry| entry.tool_name.is_some())
}

// #9635: Requested catalog detail level for `AgentGetAuthorityCatalog`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SeedCatalogFields {
    #[default]
    Summary,
    Full,
}

// #9635: Narrowed S1 request for `AgentGetAuthorityCatalog` (rejects `playbook` and unknown fields).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeedAuthorityCatalogRequest {
    #[serde(default)]
    pub fields: Option<SeedCatalogFields>,
    #[serde(default)]
    pub verb: Option<String>,
}

fn parse_catalog_request(
    params: &Value,
) -> Result<SeedAuthorityCatalogRequest, (&'static str, String)> {
    if params.is_null() {
        return Ok(SeedAuthorityCatalogRequest::default());
    }
    serde_json::from_value::<SeedAuthorityCatalogRequest>(params.clone()).map_err(|error| {
        (
            AUTHORITY_CATALOG_INVALID_REQUEST,
            format!("invalid AgentGetAuthorityCatalog params: {error}"),
        )
    })
}

// #9635: Build the compact `AgentGetAuthorityCatalog` response derived strictly from `SEED_VERBS`.
pub fn seed_authority_catalog_response(
    session_id: Uuid,
    params: &Value,
) -> Result<Value, (&'static str, String)> {
    let request = parse_catalog_request(params)?;
    if let Some(raw_verb) = request.verb.as_deref() {
        let stripped = strip_mcp_tool_prefix(raw_verb);
        let Some(entry) = by_method_or_tool(stripped) else {
            if stripped.starts_with("Agent") || stripped.starts_with("rsi_control_") {
                return Err((
                    AGENT_VERB_NOT_IN_SEED,
                    format!("verb `{raw_verb}` is not in the Seed verb catalog"),
                ));
            }
            return Err((
                AUTHORITY_CATALOG_UNKNOWN_VERB,
                format!("unknown catalog verb `{raw_verb}`"),
            ));
        };
        let mut control = json!({
            "method": entry.method,
            "description": entry.description,
            "permitted": true,
            "parameters": entry.parameters(),
            "example": entry.example(),
        });
        if let Some(tool) = entry.tool_name {
            control["native_tool"] = Value::String(tool.to_string());
        }
        return Ok(json!({
            "schema_version": SEED_AUTHORITY_CATALOG_SCHEMA_VERSION,
            "session_id": session_id,
            "roles": ["worker"],
            "pending": false,
            "control": control,
        }));
    }

    let fields = request.fields.unwrap_or_default();
    let controls: Vec<Value> = SEED_VERBS
        .iter()
        .map(|entry| {
            let description = match fields {
                SeedCatalogFields::Summary => entry.summary,
                SeedCatalogFields::Full => entry.description,
            };
            let mut item = json!({
                "method": entry.method,
                "description": description,
            });
            if let Some(tool) = entry.tool_name {
                item["native_tool"] = Value::String(tool.to_string());
            }
            item
        })
        .collect();
    let view = match fields {
        SeedCatalogFields::Summary => "summary",
        SeedCatalogFields::Full => "full",
    };
    Ok(json!({
        "schema_version": SEED_AUTHORITY_CATALOG_SCHEMA_VERSION,
        "session_id": session_id,
        "roles": ["worker"],
        "pending": false,
        "view": view,
        "controls": controls,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seed_verbs_s1_table_contains_exactly_three_entries_and_one_mcp_tool() {
        let methods: Vec<&str> = SEED_VERBS.iter().map(|v| v.method).collect();
        assert_eq!(
            methods,
            vec![
                "AgentGetAuthorityCatalog",
                "GetHealthStatus",
                "GetDaemonCapabilities",
            ]
        );
        let tools: Vec<&str> = mcp_tools().filter_map(|v| v.tool_name).collect();
        assert_eq!(tools, vec!["rsi_control_authority_catalog"]);
        for verb in SEED_VERBS {
            assert!(verb.parameters().is_object());
            assert!(verb.example().is_object());
            let env: Value = serde_json::from_str(&verb.envelope_json()).unwrap();
            assert_eq!(env["schema_version"], 1);
            assert_eq!(env["method"], verb.method);
        }
        assert_eq!(
            SEED_MCP_TOOL_PREFIX,
            format!("mcp__{}__", crate::identity::MCP_SERVER_NAME)
        );
    }

    #[test]
    fn catalog_response_serves_summary_full_and_single_verb_with_prefix_stripping() {
        let sid = Uuid::new_v4();
        let summary = seed_authority_catalog_response(sid, &json!({})).unwrap();
        assert_eq!(summary["schema_version"], 1);
        assert_eq!(summary["session_id"], sid.to_string());
        assert_eq!(summary["roles"], json!(["worker"]));
        assert_eq!(summary["pending"], false);
        assert_eq!(summary["view"], "summary");
        let controls = summary["controls"].as_array().unwrap();
        assert_eq!(controls.len(), SEED_VERBS.len());
        assert_eq!(controls[0]["method"], "AgentGetAuthorityCatalog");
        assert_eq!(controls[0]["native_tool"], "rsi_control_authority_catalog");
        assert_eq!(controls[1]["method"], "GetHealthStatus");
        assert!(controls[1].get("native_tool").is_none());
        assert_eq!(controls[2]["method"], "GetDaemonCapabilities");
        assert!(controls[2].get("native_tool").is_none());

        let full = seed_authority_catalog_response(sid, &json!({"fields": "full"})).unwrap();
        assert_eq!(full["view"], "full");
        assert_eq!(
            full["controls"][0]["description"],
            SEED_VERBS[0].description
        );

        let null_params = seed_authority_catalog_response(sid, &Value::Null).unwrap();
        assert_eq!(null_params, summary);

        for spelling in [
            "AgentGetAuthorityCatalog",
            "rsi_control_authority_catalog",
            "mcp__seed-agent__rsi_control_authority_catalog",
            "mcp__rsi-agent__rsi_control_authority_catalog",
        ] {
            let detail = seed_authority_catalog_response(sid, &json!({"verb": spelling})).unwrap();
            assert_eq!(detail["schema_version"], 1);
            assert_eq!(detail["session_id"], sid.to_string());
            assert_eq!(detail["roles"], json!(["worker"]));
            assert_eq!(detail["pending"], false);
            assert!(detail.get("controls").is_none());
            assert_eq!(detail["control"]["method"], "AgentGetAuthorityCatalog");
            assert_eq!(
                detail["control"]["native_tool"],
                "rsi_control_authority_catalog"
            );
            assert_eq!(detail["control"]["permitted"], true);
            assert_eq!(detail["control"]["parameters"], SEED_VERBS[0].parameters());
        }

        let health =
            seed_authority_catalog_response(sid, &json!({"verb": "GetHealthStatus"})).unwrap();
        assert_eq!(health["control"]["method"], "GetHealthStatus");
        assert!(health["control"].get("native_tool").is_none());
    }

    #[test]
    fn catalog_response_rejects_playbook_unknown_fields_and_non_seed_verbs() {
        let sid = Uuid::new_v4();
        for bad in [
            json!({"playbook": "index"}),
            json!({"unknown_field": true}),
            json!({"fields": "everything"}),
            json!(["not-an-object"]),
        ] {
            let (code, _) = seed_authority_catalog_response(sid, &bad).unwrap_err();
            assert_eq!(code, AUTHORITY_CATALOG_INVALID_REQUEST, "{bad}");
        }

        for excluded in [
            "AgentGetIssue",
            "AgentSpawnChild",
            "rsi_control_get_issue",
            "mcp__seed-agent__rsi_control_status",
            "mcp__rsi-agent__rsi_control_submit_job",
        ] {
            let (code, _) =
                seed_authority_catalog_response(sid, &json!({"verb": excluded})).unwrap_err();
            assert_eq!(code, AGENT_VERB_NOT_IN_SEED, "{excluded}");
        }

        for unknown in ["GetSession", "ListSessions", "NotARealVerb", ""] {
            let (code, _) =
                seed_authority_catalog_response(sid, &json!({"verb": unknown})).unwrap_err();
            assert_eq!(code, AUTHORITY_CATALOG_UNKNOWN_VERB, "{unknown}");
        }
    }
}
