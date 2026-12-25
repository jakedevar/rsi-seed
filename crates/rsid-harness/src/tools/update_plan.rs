//! #7515: `update_plan` publishes the plan and the typed ledger a context reset carries.

use super::{HarnessTool, ToolContext};
use crate::ledger::{LedgerState, LedgerUpdate};
use crate::stream::StreamEvent;
use crate::types::ToolResult;
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;
use tokio::sync::mpsc;

pub const UPDATE_PLAN_TOOL: &str = "update_plan";
pub const PLAN_STREAM_EVENT: &str = "plan_update";

pub struct UpdatePlanTool {
    ledger: Arc<LedgerState>,
}

fn error(message: impl Into<String>) -> ToolResult {
    ToolResult {
        success: false,
        output: String::new(),
        error_msg: Some(message.into()),
    }
}

impl UpdatePlanTool {
    #[must_use]
    pub fn new(ledger: Arc<LedgerState>) -> Self {
        Self { ledger }
    }

    async fn update(&self, args: Value, sink: Option<&mpsc::Sender<StreamEvent>>) -> ToolResult {
        let update = match LedgerUpdate::parse(args) {
            Ok(update) => update,
            Err(message) => return error(message),
        };
        let ledger = match self.ledger.update(&update) {
            Ok(ledger) => ledger,
            Err(message) => return error(message),
        };
        let event = StreamEvent {
            event_type: PLAN_STREAM_EVENT.into(),
            data: json!({
                "explanation": update.explanation,
                "plan": ledger.plan,
                "ledger": ledger,
                "notes": ledger.render_lists().trim_end(),
            }),
        };
        if let Some(sink) = sink
            && sink.send(event).await.is_err()
        {
            return error("plan event sink closed");
        }
        ToolResult {
            success: true,
            output: "Plan updated.".into(),
            error_msg: None,
        }
    }
}

#[async_trait::async_trait]
impl HarnessTool for UpdatePlanTool {
    fn name(&self) -> &str {
        UPDATE_PLAN_TOOL
    }

    fn description(&self) -> &str {
        "Publish the current task plan and your working ledger. Each field you pass replaces that \
section; omitted sections stay as they were and an empty list clears one. The ledger is persisted \
as a session event, replayed after rotation and carried word for word across a context reset, so \
keep in it what you would need after losing the conversation: the objective, facts established, \
changes made, checks run with their results, dead ends, next steps, rules the operator set, and \
pointers (file paths with lines, stored-output handles, recall event numbers)."
    }

    fn parameters_json(&self) -> &str {
        r#"{"type":"object","additionalProperties":false,"properties":{"plan":{"type":"array","minItems":1,"items":{"type":"object","additionalProperties":false,"required":["step","status"],"properties":{"step":{"type":"string","minLength":1},"status":{"type":"string","minLength":1}}}},"explanation":{"type":"string"},"objective":{"type":"string","description":"The task's goal in one or two sentences; empty clears it"},"facts":{"type":"array","maxItems":32,"items":{"type":"string"},"description":"Facts established, with their source"},"changes":{"type":"array","maxItems":32,"items":{"type":"string"},"description":"Changes made (files, commits, settings)"},"checks":{"type":"array","maxItems":32,"items":{"type":"string"},"description":"Checks run and their results"},"dead_ends":{"type":"array","maxItems":32,"items":{"type":"string"},"description":"Approaches tried that failed, and why"},"next_steps":{"type":"array","maxItems":32,"items":{"type":"string"}},"rules":{"type":"array","maxItems":32,"items":{"type":"string"},"description":"Instructions and constraints that still apply, word for word where the wording matters"},"pointers":{"type":"array","maxItems":32,"items":{"type":"string"},"description":"Where detail lives: file paths with lines, stored-output handles, recall event numbers"}}}"#
    }

    async fn execute(&self, args: Value, _working_dir: &Path) -> ToolResult {
        self.update(args, None).await
    }

    async fn execute_with_context(&self, args: Value, context: &ToolContext) -> ToolResult {
        self.update(args, context.event_sink.as_ref()).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn update_plan_merges_into_the_shared_ledger_and_emits_it() {
        let state = Arc::new(LedgerState::default());
        let tool = UpdatePlanTool::new(Arc::clone(&state));
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let context = crate::tools::ToolContext {
            session_id: None,
            working_dir: ".".into(),
            cancel: tokio_util::sync::CancellationToken::new(),
            event_sink: Some(tx),
            policy: crate::tools::ToolPolicy::default(),
        };
        let first = tool
            .execute_with_context(
                json!({"plan": [{"step": "a", "status": "pending"}], "explanation": "start"}),
                &context,
            )
            .await;
        assert!(first.success, "{first:?}");
        let second = tool
            .execute_with_context(json!({"dead_ends": ["retry loop: same error"]}), &context)
            .await;
        assert_eq!(second.output, "Plan updated.");
        let _ = rx.recv().await.unwrap();
        let event = rx.recv().await.unwrap();
        assert_eq!(event.event_type, PLAN_STREAM_EVENT);
        assert_eq!(
            event.data["plan"],
            json!([{"step": "a", "status": "pending"}])
        );
        assert_eq!(
            event.data["ledger"]["dead_ends"],
            json!(["retry loop: same error"])
        );
        assert_eq!(event.data["notes"], "Dead ends:\n- retry loop: same error");
        assert_eq!(state.snapshot().plan[0].step, "a");

        let refused = tool.execute_with_context(json!({}), &context).await;
        assert!(!refused.success);
    }
}
