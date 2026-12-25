//! Memory search tool — queries Flywheel's memory index from within the harness.
//!
//! Wraps the existing `MemoryHandle` to expose memory search as a harness tool.
//! Search results include relevance-scored snippets from past sessions and documents.
//!
//! ## Project scope is enforced, not negotiable
//!
//! Each tool instance captures an `Option<Uuid>` project scope at construction
//! time from the launching session. The tool's JSON schema deliberately does
//! NOT expose `project_id` — agents cannot widen their own scope (plan §D2).
//! When the host session has a project, queries are restricted to that
//! project's indexed memory; when the host session has no project, the tool
//! degrades to global search (matches manual TUI behavior).

use rsid_harness::tools::truncation::truncate_text;
use rsid_harness::tools::{HarnessTool, ToolContext};
use rsid_harness::types::ToolResult;
use rsid_ops::memory::worker::MemoryHandle;
use std::path::Path;
use std::sync::Arc;
use uuid::Uuid;

pub struct MemorySearchTool {
    handle: Arc<MemoryHandle>,
    /// Enforced project scope captured at session launch. Not exposed to
    /// the agent through the tool schema — see module doc.
    project_id: Option<Uuid>,
}

impl MemorySearchTool {
    pub fn new(handle: MemoryHandle, project_id: Option<Uuid>) -> Self {
        Self {
            handle: Arc::new(handle),
            project_id,
        }
    }

    async fn execute_limited(
        &self,
        args: serde_json::Value,
        max_output_bytes: usize,
    ) -> ToolResult {
        memory_search(self, args, max_output_bytes.min(100_000)).await
    }
}

#[async_trait::async_trait]
impl HarnessTool for MemorySearchTool {
    fn name(&self) -> &str {
        "memory_search"
    }

    fn description(&self) -> &str {
        "Search Flywheel's memory index for relevant context from past sessions, \
         documents, and notes. Returns scored text snippets."
    }

    fn parameters_json(&self) -> &str {
        r#"{"type":"object","required":["query"],"properties":{"query":{"type":"string","description":"Search query (natural language or keywords)"},"max_results":{"type":"integer","description":"Maximum results (default 5, max 10)"}}}"#
    }

    async fn execute(&self, args: serde_json::Value, _working_dir: &Path) -> ToolResult {
        self.execute_limited(args, 100_000).await
    }

    async fn execute_with_context(
        &self,
        args: serde_json::Value,
        context: &ToolContext,
    ) -> ToolResult {
        tokio::select! {
            biased;
            _ = context.cancel.cancelled() => ToolResult {
                success: false,
                output: String::new(),
                error_msg: Some("Tool execution cancelled".into()),
            },
            result = self.execute_limited(args, context.policy.max_output_bytes) => result,
        }
    }
}

async fn memory_search(
    tool: &MemorySearchTool,
    args: serde_json::Value,
    max_output_bytes: usize,
) -> ToolResult {
    let query = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
    let max = args
        .get("max_results")
        .and_then(|v| v.as_u64())
        .unwrap_or(5)
        .min(10) as usize;

    match tool
        .handle
        .search(query, Some(max), None, tool.project_id)
        .await
    {
        Ok(results) => {
            let output: String = results
                .iter()
                .map(|r| {
                    format!(
                        "Source: {} (lines {}-{}, score: {:.2})\n{}\n",
                        r.path, r.start_line, r.end_line, r.score, r.snippet
                    )
                })
                .collect();

            let output = if output.is_empty() {
                "No results found.".to_string()
            } else {
                output
            };
            ToolResult {
                success: true,
                output: truncate_text(&output, max_output_bytes, false).content,
                error_msg: None,
            }
        }
        Err(e) => ToolResult {
            success: false,
            output: String::new(),
            error_msg: Some(format!("Memory search error: {e}")),
        },
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn tool_with_closed_worker() -> MemorySearchTool {
        let (tx, rx) = tokio::sync::mpsc::channel(1);
        drop(rx);
        MemorySearchTool::new(MemoryHandle::new(tx), None)
    }

    #[test]
    fn the_schema_requires_a_query_and_never_exposes_the_project() {
        let tool = tool_with_closed_worker();
        let schema: serde_json::Value = serde_json::from_str(tool.parameters_json()).unwrap();
        assert_eq!(tool.name(), "memory_search");
        assert_eq!(schema["required"], serde_json::json!(["query"]));
        assert!(schema["properties"].get("project_id").is_none());
    }

    #[tokio::test]
    async fn a_closed_worker_is_reported_as_a_search_error() {
        let result = tool_with_closed_worker()
            .execute(serde_json::json!({"query": "x"}), Path::new("/tmp"))
            .await;
        assert!(!result.success);
        assert!(
            result
                .error_msg
                .as_deref()
                .is_some_and(|text| text.starts_with("Memory search error:")),
            "{:?}",
            result.error_msg
        );
    }
}
