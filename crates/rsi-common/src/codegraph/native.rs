//! Shared native query kinds and schemas for all Codegraph adapters.
use super::{CodegraphNativeReadV1, CodegraphReadV1};
use serde_json::{Value, json};

/// Preserve the existing construction-bound tool errors while sharing parsing.
#[derive(Debug, thiserror::Error)]
pub enum CodegraphNativeArgumentErrorV1 {
    #[error("status accepts no arguments")]
    StatusArguments,
    #[error("invalid Codegraph tool arguments")]
    QueryArguments,
    #[error("Codegraph operation does not match native tool")]
    WrongOperation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NativeCodegraphToolKind {
    Search,
    Explain,
    Traverse,
    Diff,
    Status,
}

impl NativeCodegraphToolKind {
    pub const ALL: [Self; 5] = [
        Self::Search,
        Self::Explain,
        Self::Traverse,
        Self::Diff,
        Self::Status,
    ];

    pub const fn agent_description(self) -> &'static str {
        match self {
            Self::Search => {
                "Find symbols/files in your project's primary graph. This is not the worker branch and may be far behind it; verify leads in source."
            }
            Self::Explain => {
                "Explain nodes/relations in your project's primary graph. Evidence is bounded; this is not the worker branch and may be far behind it; verify leads in source."
            }
            Self::Traverse => {
                "Read neighbors, paths, subgraphs or impact in your project's primary graph. Reads are bounded; this is not the worker branch and may be far behind it; no dependents never proves independence."
            }
            Self::Diff => {
                "Compare ready and retained primary graph generations. This is your project's indexed graph, not a worker branch diff; it may be far behind the code."
            }
            Self::Status => {
                "Read primary graph index health and snapshot identity. This is your project's graph, not the worker branch; source commit is unknown and the graph may be far behind the code."
            }
        }
    }

    pub const fn agent_method(self) -> &'static str {
        match self {
            Self::Search => "AgentCodegraphSearch",
            Self::Explain => "AgentCodegraphExplain",
            Self::Traverse => "AgentCodegraphTraverse",
            Self::Diff => "AgentCodegraphDiff",
            Self::Status => "AgentCodegraphStatus",
        }
    }

    /// Decode again at the daemon boundary; no scope or unknown fields pass.
    pub fn parse(
        self,
        args: Value,
    ) -> Result<Option<CodegraphNativeReadV1>, CodegraphNativeArgumentErrorV1> {
        if self == Self::Status {
            return if args.as_object().is_some_and(|o| o.is_empty()) {
                Ok(None)
            } else {
                Err(CodegraphNativeArgumentErrorV1::StatusArguments)
            };
        }
        let request: CodegraphNativeReadV1 = serde_json::from_value(args)
            .map_err(|_| CodegraphNativeArgumentErrorV1::QueryArguments)?;
        if !self.allows(&request.read) {
            return Err(CodegraphNativeArgumentErrorV1::WrongOperation);
        }
        Ok(Some(request))
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Search => "rsi_codegraph_search",
            Self::Explain => "rsi_codegraph_explain",
            Self::Traverse => "rsi_codegraph_traverse",
            Self::Diff => "rsi_codegraph_diff",
            Self::Status => "rsi_codegraph_status",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::Search => {
                "Search the current ready Codegraph snapshot in this session's registered workspace"
            }
            Self::Explain => {
                "Explain a Codegraph node and its bounded evidence in this session's registered workspace"
            }
            Self::Traverse => {
                "Read bounded Codegraph neighbors, path, subgraph or impact in this session's registered workspace"
            }
            Self::Diff => {
                "Diff the current ready Codegraph snapshot against a retained generation in this session's registered workspace"
            }
            Self::Status => {
                "Read durable Codegraph indexing health for this session's registered workspace"
            }
        }
    }

    pub fn allows(self, read: &CodegraphReadV1) -> bool {
        matches!(
            (self, read),
            (Self::Search, CodegraphReadV1::Search { .. })
                | (Self::Explain, CodegraphReadV1::Explain { .. })
                | (Self::Traverse, CodegraphReadV1::Neighbors { .. })
                | (Self::Traverse, CodegraphReadV1::Path { .. })
                | (Self::Traverse, CodegraphReadV1::Subgraph { .. })
                | (Self::Traverse, CodegraphReadV1::Impact { .. })
                | (Self::Diff, CodegraphReadV1::Diff { .. })
        )
    }

    /// Strict provider schema. Serde applies the same variant-specific rules
    /// again at execution, independent of provider-side schema validation.
    pub fn schema(self) -> Value {
        if self == Self::Status {
            return json!({"type":"object","properties":{},"additionalProperties":false});
        }
        let id = json!({"type":"string","format":"uuid"});
        let direction = json!({"type":"string","enum":["outgoing","incoming","both"]});
        let node_kinds = [
            "Workspace",
            "Crate",
            "File",
            "Module",
            "Function",
            "Method",
            "Struct",
            "Trait",
            "Enum",
            "EnumVariant",
            "TypeAlias",
            "Const",
            "Static",
            "Impl",
            "Test",
            "CargoTarget",
            "MarkdownDocument",
            "MarkdownHeading",
            "StageContract",
            "ResearchFinding",
            "PlanItem",
            "DecisionRecord",
            "RationaleMarker",
        ];
        let variants = match self {
            Self::Search => vec![variant(
                "search",
                json!({"mode":{"type":"string","enum":["exact_name","name_contains","exact_path","fts"]},"query":{"type":"string","minLength":1},"node_kinds":{"type":"array","items":{"type":"string","enum":node_kinds},"maxItems":node_kinds.len()},"path_prefix":{"type":"string","minLength":1,"maxLength":1024}}),
                &["mode", "query"],
            )],
            Self::Explain => vec![
                variant("explain", json!({"node_id":id}), &["node_id"]),
                variant("explain", json!({"relation_id":id}), &["relation_id"]),
            ],
            Self::Traverse => vec![
                variant(
                    "neighbors",
                    json!({"node_id":id,"direction":direction}),
                    &["node_id", "direction"],
                ),
                variant(
                    "path",
                    json!({"from_node_id":id,"to_node_id":id,"direction":direction}),
                    &["from_node_id", "to_node_id", "direction"],
                ),
                variant(
                    "subgraph",
                    json!({"seeds":{"type":"array","items":id,"minItems":1},"direction":direction}),
                    &["seeds", "direction"],
                ),
                variant(
                    "impact",
                    json!({"changed_node_id":id}),
                    &["changed_node_id"],
                ),
            ],
            Self::Diff => vec![variant(
                "diff",
                json!({"baseline_generation":{"type":"integer","minimum":1}}),
                &[],
            )],
            Self::Status => unreachable!(),
        };
        json!({
            "type":"object",
            "properties":{
                "read":{"oneOf":variants},
                "filter":{
                    "type":"object","properties":{
                        "provenance":{"type":"string","enum":["strict","exploratory"]},
                        "relation_kinds":{"type":"array","items":{"type":"string","enum":[
                            "contains","declares","calls","uses_type","defines","implements",
                            "has_method","imports","depends_on","dev_depends_on","build_depends_on",
                            "tests","documents","references_doc","references_finding",
                            "satisfies_finding","supersedes"
                        ]}}
                    },"required":["provenance"],"additionalProperties":false
                },
                "limits":{
                    "type":"object","properties":{
                        "max_results":{"type":"integer","minimum":1},
                        "max_depth":{"type":"integer","minimum":1},
                        "max_nodes":{"type":"integer","minimum":1},
                        "max_relations":{"type":"integer","minimum":1},
                        "max_frontier":{"type":"integer","minimum":1},
                        "max_paths":{"type":"integer","minimum":1},
                        "max_evidence_per_fact":{"type":"integer","minimum":1},
                        "timeout_ms":{"type":"integer","minimum":1},
                        "max_output_bytes":{"type":"integer","minimum":1},
                        "max_output_tokens":{"type":"integer","minimum":1}
                    },"required":["max_results","max_depth","max_nodes","max_relations","max_frontier","max_paths","max_evidence_per_fact","timeout_ms","max_output_bytes","max_output_tokens"],"additionalProperties":false
                }
            },
            "required":["read"],"additionalProperties":false
        })
    }
}

fn variant(operation: &str, fields: Value, required: &[&str]) -> Value {
    let mut properties = fields.as_object().cloned().unwrap_or_default();
    properties.insert("operation".into(), json!({"const":operation}));
    let mut required = required.to_vec();
    required.push("operation");
    json!({"type":"object","properties":properties,"required":required,"additionalProperties":false})
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_control_schema::AgentControlVerbV1;

    #[test]
    fn shared_graph_catalog_refuses_scope_and_wrong_operations() {
        for kind in NativeCodegraphToolKind::ALL {
            let verb = AgentControlVerbV1::Codegraph(kind);
            assert_eq!(verb.descriptor().parameters(), kind.schema());
            assert!(verb.descriptor().native_tool.unwrap().mcp_gateway_only());
            assert!(verb.validate_params(&verb.example()).is_ok());
            for field in [
                "project_id",
                "workspace_id",
                "filesystem_root",
                "session_id",
                "indexing_enabled",
            ] {
                let mut args = verb.example();
                args[field] = json!("caller-supplied scope");
                assert!(kind.parse(args).is_err());
            }
        }
        let search = json!({"read":{"operation":"search","mode":"exact_name","query":"Store"}});
        assert!(NativeCodegraphToolKind::Explain.parse(search).is_err());
        assert!(NativeCodegraphToolKind::Traverse.parse(json!({"read":{"operation":"search","mode":"exact_name","query":"Store","project_id":"foreign"}})).is_err());
    }
}
