//! Bounded agent status diagnostics (#437). Operator session reads are unchanged.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::types::Session;

/// Default status detail; `full` preserves the historical Session response exactly.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentStatusFields {
    #[default]
    Summary,
    Full,
}

/// Raw UTF-8 bytes retained per free-text launch/diagnostic field.
pub const STATUS_TEXT_BYTES: usize = 512;

/// Project only after the daemon has authorized and read the target session.
/// Scalar lifecycle, context and source/custody fields keep their existing values.
pub fn project(session: &Session, fields: Option<AgentStatusFields>) -> serde_json::Result<Value> {
    let mut value = serde_json::to_value(session)?;
    if fields == Some(AgentStatusFields::Full) {
        return Ok(value);
    }
    let mut truncated = Map::new();
    for key in [
        "query",
        "title",
        "description",
        "short_summary",
        "active_task",
        "subagent_stats_json",
    ] {
        if let Some(Value::String(text)) = value.get_mut(key) {
            if text.len() > STATUS_TEXT_BYTES {
                truncated.insert(key.into(), json!(text.len()));
                let mut end = STATUS_TEXT_BYTES;
                while !text.is_char_boundary(end) {
                    end -= 1;
                }
                text.truncate(end);
            }
        }
    }
    // These variable-size structures carry diagnostic text, not lifecycle or custody.
    // Keep their wire types (and Session deserialization) when detail exceeds the cap.
    for key in ["pending_question", "tags", "provider_capabilities"] {
        let bytes = serde_json::to_vec(&value[key])?.len();
        if bytes > STATUS_TEXT_BYTES {
            truncated.insert(key.into(), json!(bytes));
            value[key] = if value[key].is_array() {
                json!([])
            } else {
                Value::Null
            };
        }
    }
    value["query_bytes"] = json!(session.query.len());
    value["truncated_fields"] = Value::Object(truncated);
    Ok(value)
}

/// Native tools use the same typed detail selector as the RPC handler.
pub fn from_params(session: &Session, params: &Value) -> serde_json::Result<Value> {
    project(session, serde_json::from_value(params["fields"].clone())?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_control_schema::{AgentControlVerbV1, AgentGetStatusParams};

    fn session(query: &str) -> Session {
        serde_json::from_value(json!({
            "id": "12345678-1234-1234-1234-123456789abc", "status": "Interrupted",
            "query": query, "working_dir": ".", "claude_session_id": null,
            "created_at": "2026-10-27T00:00:00Z", "updated_at": "2026-10-27T00:00:00Z",
            "context_fill_pct": 42.5, "terminal_reason": "completed", "title": "Worker"
        }))
        .unwrap()
    }

    #[test]
    fn summary_bounds_utf8_and_large_launch_payloads_full_is_exact() {
        for query in [
            String::new(),
            "a".repeat(512),
            "a".repeat(511) + "🦀",
            "界🦀\n".repeat(131_072),
        ] {
            let mut session = session(&query);
            session.active_task = Some(query.clone());
            session.description = Some(query.clone());
            session.short_summary = Some(query.clone());
            session.subagent_stats_json = Some(query.clone());
            session.tags = vec![query.clone(); 3];
            session.provider_capabilities = vec![query.clone(); 3];
            session.pending_question = Some(crate::types::PendingQuestion {
                questions: vec![crate::types::QuestionItem {
                    question: query.clone(),
                    header: "Review".into(),
                    options: vec![],
                    multi_select: false,
                }],
            });
            let summary = from_params(&session, &json!({})).unwrap();
            let full = from_params(&session, &json!({"fields":"full"})).unwrap();
            assert_eq!(full, serde_json::to_value(&session).unwrap());
            assert_eq!(full["query"], query);
            let preview = summary["query"].as_str().unwrap();
            assert!(preview.len() <= STATUS_TEXT_BYTES && query.starts_with(preview));
            assert_eq!(summary["query_bytes"], query.len());
            assert!(serde_json::to_vec(&summary).unwrap().len() < 10_000);
            // Summary remains consumable by clients expecting the old Session shape.
            let decoded: Session = serde_json::from_value(summary.clone()).unwrap();
            assert_eq!(decoded.id, session.id);
            for field in [
                "status",
                "context_fill_pct",
                "terminal_reason",
                "title",
                "updated_at",
            ] {
                assert_eq!(summary[field], full[field], "{field}");
            }
            if query.len() > STATUS_TEXT_BYTES {
                assert_eq!(summary["truncated_fields"]["query"], query.len());
                assert_eq!(summary["pending_question"], Value::Null);
                assert_eq!(summary["tags"], json!([]));
                assert_eq!(summary["provider_capabilities"], json!([]));
            }
        }
    }

    #[test]
    fn realistic_compiled_brief_serialized_byte_reduction() {
        use std::io::Write;
        let mut query = "Implement the admitted issue. Preserve authority, source custody, lifecycle and context.\n".to_string();
        for number in 1..=24 {
            query.push_str(&format!("\n### Related Issue #{number}\n"));
            query.push_str(&"Observed: the worker launched with a related issue snapshot and prior handoff. Acceptance: keep the read scope and diagnostic text exact. Evidence: synthetic test fixture only.\n".repeat(10));
        }
        let session = session(&query);
        let full = from_params(&session, &json!({"fields":"full"})).unwrap();
        let summary = from_params(&session, &json!({})).unwrap();
        let full_bytes = serde_json::to_vec(&full).unwrap().len();
        let summary_bytes = serde_json::to_vec(&summary).unwrap().len();
        assert!(summary_bytes * 10 < full_bytes);
        // Write only synthetic byte counts directly so a passing libtest records the measurement.
        writeln!(std::io::stdout().lock(), "status synthetic measurement: query_bytes={} full_bytes={full_bytes} summary_bytes={summary_bytes} saved_bytes={}", query.len(), full_bytes-summary_bytes).unwrap();
    }

    #[test]
    fn typed_selector_and_catalog_agree() {
        let descriptor = AgentControlVerbV1::GetStatus.descriptor();
        assert_eq!(AgentControlVerbV1::GetStatus.example(), json!({}));
        assert_eq!(
            descriptor.parameters()["properties"]["fields"]["default"],
            "summary"
        );
        for fields in [Value::Null, json!("summary"), json!("full")] {
            let params = json!({"fields":fields});
            serde_json::from_value::<AgentGetStatusParams>(params.clone()).unwrap();
            from_params(&session("brief"), &params).unwrap();
        }
        for fields in [json!("detail"), json!(true), json!(3)] {
            let params = json!({"fields":fields});
            assert!(serde_json::from_value::<AgentGetStatusParams>(params.clone()).is_err());
            assert!(from_params(&session("brief"), &params).is_err());
        }
    }
}
