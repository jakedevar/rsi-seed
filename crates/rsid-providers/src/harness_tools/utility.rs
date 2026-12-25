use rsid_harness::context_triggers::ContextTriggers;
use rsid_harness::stream::StreamEvent;
use rsid_harness::tools::{HarnessTool, ToolContext, ToolExecutionMode};
use rsid_harness::types::ToolResult;
use serde::Deserialize;
use serde_json::json;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

pub use rsid_harness::tools::update_plan::{PLAN_STREAM_EVENT, UpdatePlanTool};
pub const ROTATION_REQUEST_STREAM_EVENT: &str = "rotation_request";

#[derive(Debug, Default)]
pub struct UtilityToolState {
    used_tokens: AtomicU64,
    token_limit: AtomicU64,
    /// #6179: the turn's step budget and its launch kind; unset until launch.
    step_budget: std::sync::Mutex<Option<(u32, &'static str)>>,
    triggers: std::sync::Mutex<Option<ContextTriggers>>,
    compaction_focus: tokio::sync::Mutex<Option<String>>,
    pub ledger: Arc<rsid_harness::ledger::LedgerState>,
}

impl UtilityToolState {
    pub fn set_context_usage(&self, used_tokens: u64, token_limit: u64) {
        self.used_tokens.store(used_tokens, Ordering::Release);
        self.token_limit.store(token_limit, Ordering::Release);
    }

    pub fn set_context_triggers(&self, triggers: ContextTriggers) {
        *self.triggers.lock().unwrap_or_else(|e| e.into_inner()) = Some(triggers);
    }

    fn context_triggers(&self) -> Option<ContextTriggers> {
        *self.triggers.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_step_budget(&self, max_iterations: u32, kind: &'static str) {
        *self.step_budget.lock().unwrap_or_else(|e| e.into_inner()) = Some((max_iterations, kind));
    }

    fn step_budget(&self) -> Option<(u32, &'static str)> {
        *self.step_budget.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub async fn set_compaction_focus(&self, focus: String) {
        *self.compaction_focus.lock().await = Some(focus);
    }

    pub async fn take_compaction_focus(&self) -> Option<String> {
        self.compaction_focus.lock().await.take()
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CompactArgs {
    focus: String,
    #[serde(default)]
    fresh_window: bool,
}

fn error(message: impl Into<String>) -> ToolResult {
    ToolResult {
        success: false,
        output: String::new(),
        error_msg: Some(message.into()),
    }
}

pub struct ContextStatusTool {
    state: Arc<UtilityToolState>,
}

impl ContextStatusTool {
    pub fn new(state: Arc<UtilityToolState>) -> Self {
        Self { state }
    }
}

#[async_trait::async_trait]
impl HarnessTool for ContextStatusTool {
    fn name(&self) -> &str {
        "context_status"
    }

    fn description(&self) -> &str {
        "Return the live context token count, the model window (limit_tokens) and its fill percentage, and under triggers the compaction mode, the reset or compaction thresholds that will fire (usually far below the window) and the sizes a tool result may be cut to."
    }

    fn parameters_json(&self) -> &str {
        r#"{"type":"object","additionalProperties":false,"properties":{}}"#
    }

    fn execution_mode(&self) -> ToolExecutionMode {
        ToolExecutionMode::ParallelSafe
    }

    async fn execute(&self, _args: serde_json::Value, _working_dir: &Path) -> ToolResult {
        let used_tokens = self.state.used_tokens.load(Ordering::Acquire);
        let limit_tokens = self.state.token_limit.load(Ordering::Acquire);
        let used_percent = if limit_tokens == 0 {
            0.0
        } else {
            (used_tokens as f64 * 100.0 / limit_tokens as f64).min(100.0)
        };
        let mut status = json!({
            "used_tokens": used_tokens,
            "limit_tokens": limit_tokens,
            "used_percent": used_percent,
        });
        if let Some((max_iterations, kind)) = self.state.step_budget() {
            status["step_budget"] = json!({"max_iterations": max_iterations, "kind": kind});
        }
        if let Some(triggers) = self.state.context_triggers() {
            status["triggers"] = json!(triggers);
        }
        ToolResult {
            success: true,
            output: status.to_string(),
            error_msg: None,
        }
    }
}

pub struct CompactTool {
    state: Arc<UtilityToolState>,
    store: Option<Arc<rsid_core::store_lock::Mutex<rsid_store::store::Store>>>,
}

impl CompactTool {
    pub fn new(
        state: Arc<UtilityToolState>,
        store: Option<Arc<rsid_core::store_lock::Mutex<rsid_store::store::Store>>>,
    ) -> Self {
        Self { state, store }
    }
}

#[async_trait::async_trait]
impl HarnessTool for CompactTool {
    fn name(&self) -> &str {
        "compact"
    }

    fn description(&self) -> &str {
        "Request focused conversation compaction. Set fresh_window=true to route through RSI context rotation with a handoff instead of resetting this session."
    }

    fn parameters_json(&self) -> &str {
        r#"{"type":"object","additionalProperties":false,"required":["focus"],"properties":{"focus":{"type":"string","minLength":1},"fresh_window":{"type":"boolean","default":false}}}"#
    }

    async fn execute(&self, _args: serde_json::Value, _working_dir: &Path) -> ToolResult {
        unreachable!("context execution must be used")
    }

    async fn execute_with_context(
        &self,
        args: serde_json::Value,
        context: &ToolContext,
    ) -> ToolResult {
        let parsed: CompactArgs = match serde_json::from_value(args) {
            Ok(parsed) => parsed,
            Err(message) => return error(format!("invalid compact arguments: {message}")),
        };
        if parsed.focus.trim().is_empty() {
            return error("compact focus must be nonempty");
        }

        if parsed.fresh_window
            && let (Some(store), Some(session_id)) = (&self.store, context.session_id)
            && let Err(refusal) = store
                .lock()
                .await
                .ensure_rotation_not_blocked_on_transferred_custody(session_id)
        {
            return match refusal {
                rsid_core::error::DaemonError::StructuredRpc {
                    mut data, message, ..
                } => {
                    data["message"] = json!(message);
                    error(data.to_string())
                }
                other => error(other.to_string()),
            };
        }
        self.state.set_compaction_focus(parsed.focus.clone()).await;
        if parsed.fresh_window
            && let Some(sink) = &context.event_sink
            && sink
                .send(StreamEvent {
                    event_type: ROTATION_REQUEST_STREAM_EVENT.into(),
                    data: json!({"focus": parsed.focus}),
                })
                .await
                .is_err()
        {
            return error("rotation request event sink closed");
        }

        ToolResult {
            success: true,
            output: if parsed.fresh_window {
                "Fresh context window requested through RSI rotation.".into()
            } else {
                "Focused compaction requested for the next model request.".into()
            },
            error_msg: None,
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use rsid_harness::tools::ToolPolicy;
    use tokio_util::sync::CancellationToken;

    fn context(event_sink: Option<tokio::sync::mpsc::Sender<StreamEvent>>) -> ToolContext {
        ToolContext {
            session_id: None,
            working_dir: std::env::temp_dir(),
            cancel: CancellationToken::new(),
            event_sink,
            policy: ToolPolicy::default(),
        }
    }

    #[tokio::test]
    async fn a_compaction_focus_is_taken_once() {
        let state = UtilityToolState::default();
        assert_eq!(state.take_compaction_focus().await, None);
        state.set_compaction_focus("tests".into()).await;
        assert_eq!(
            state.take_compaction_focus().await.as_deref(),
            Some("tests")
        );
        assert_eq!(state.take_compaction_focus().await, None);
    }

    #[tokio::test]
    async fn a_blank_focus_is_refused_before_it_is_stored() {
        let state = Arc::new(UtilityToolState::default());
        let tool = CompactTool::new(Arc::clone(&state), None);
        let result = tool
            .execute_with_context(json!({"focus": " "}), &context(None))
            .await;
        assert_eq!(
            result.error_msg.as_deref(),
            Some("compact focus must be nonempty")
        );
        assert_eq!(state.take_compaction_focus().await, None);
    }

    #[tokio::test]
    async fn a_fresh_window_request_emits_the_rotation_event_and_keeps_the_focus() {
        let state = Arc::new(UtilityToolState::default());
        let tool = CompactTool::new(Arc::clone(&state), None);
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let result = tool
            .execute_with_context(
                json!({"focus": "handoff", "fresh_window": true}),
                &context(Some(tx)),
            )
            .await;
        assert!(result.success, "{:?}", result.error_msg);
        let event = rx.recv().await.unwrap();
        assert_eq!(event.event_type, ROTATION_REQUEST_STREAM_EVENT);
        assert_eq!(event.data, json!({"focus": "handoff"}));
        assert_eq!(
            state.take_compaction_focus().await.as_deref(),
            Some("handoff")
        );
    }
}
