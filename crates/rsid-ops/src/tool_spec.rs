//! Dynamic tool descriptions shared by provider wire code and runtime handlers.

/// Specification for a tool that can be injected into provider sessions.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    /// JSON Schema for the tool's input parameters.
    pub parameters: serde_json::Value,
}
