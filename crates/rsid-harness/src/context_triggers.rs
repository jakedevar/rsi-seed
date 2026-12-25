// #7966: what the model is told about compaction must name the trigger that will fire, not only the window.

use crate::compaction::{
    CompactionPolicy, FALLBACK_KEPT_TOOL_RESULT_CHARS, OVERFLOW_TOOL_OUTPUT_MAX_CHARS,
};
use crate::types::HarnessToolSpec;
use serde::Serialize;

const BUDGETED_TOOLS: [&str; 2] = ["read_file", "web_fetch"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionMode {
    Reset,
    Summary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ResetTriggerStatus {
    pub threshold_conversation_tokens: u64,
    pub limit_tokens: u64,
    pub conversation_tokens: u64,
    pub conversation_tokens_until_reset: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct CompactionTriggerStatus {
    pub threshold_live_tokens: u64,
    pub threshold_messages: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ResultCutBudget {
    pub newest_result_bytes: usize,
    pub earlier_result_bytes: usize,
    pub applies: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ContextTriggers {
    pub mode: CompactionMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reset: Option<ResetTriggerStatus>,
    pub compaction: CompactionTriggerStatus,
    pub result_cut: ResultCutBudget,
}

impl ContextTriggers {
    #[must_use]
    pub fn new(
        policy: &CompactionPolicy,
        token_limit: u64,
        budget_tokens: Option<u64>,
        conversation_tokens: u64,
    ) -> Self {
        let reset = policy.reset.as_ref().map(|reset| ResetTriggerStatus {
            threshold_conversation_tokens: reset.threshold_tokens,
            limit_tokens: reset.limit_tokens,
            conversation_tokens,
            conversation_tokens_until_reset: reset
                .threshold_tokens
                .saturating_sub(conversation_tokens),
        });
        Self {
            mode: if reset.is_some() {
                CompactionMode::Reset
            } else {
                CompactionMode::Summary
            },
            reset,
            compaction: CompactionTriggerStatus {
                threshold_live_tokens: policy.threshold_tokens(token_limit, budget_tokens),
                threshold_messages: policy.message_trigger,
            },
            result_cut: ResultCutBudget {
                newest_result_bytes: OVERFLOW_TOOL_OUTPUT_MAX_CHARS,
                earlier_result_bytes: FALLBACK_KEPT_TOOL_RESULT_CHARS,
                applies: "only when a compaction or context overflow must shrink the history; \
                          an applied reset drops all earlier tool output",
            },
        }
    }

    // #7966: no live count here, so the tool list stays the same from step to step.
    #[must_use]
    pub fn result_budget_note(&self) -> String {
        let trigger = match self.reset {
            Some(reset) => format!(
                "a context reset, which drops all earlier tool output, starts at {} \
                 conversation tokens (about 4 bytes each)",
                reset.threshold_conversation_tokens
            ),
            None => format!(
                "compaction starts at {} tokens of live context",
                self.compaction.threshold_live_tokens
            ),
        };
        format!(
            " Per-result budget in this session: {trigger}. When compaction must shrink the \
             history, a result over {} bytes (from earlier steps: over {} bytes) is cut to its \
             head and tail, below the limits above. Read large content in smaller ranges; \
             context_status shows the live figures.",
            self.result_cut.newest_result_bytes, self.result_cut.earlier_result_bytes
        )
    }

    pub fn annotate(&self, specs: &mut [HarnessToolSpec]) {
        let note = self.result_budget_note();
        for spec in specs {
            if !spec.kind.is_hosted() && BUDGETED_TOOLS.contains(&spec.name.as_str()) {
                spec.description.push_str(&note);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::HarnessToolSpecKind;
    use rsi_common::compaction_policy::ResetCompaction;

    fn spec(name: &str, kind: HarnessToolSpecKind) -> HarnessToolSpec {
        HarnessToolSpec {
            name: name.into(),
            description: "Base.".into(),
            parameters_json: "{}".into(),
            freeform: None,
            kind,
        }
    }

    #[test]
    fn a_reset_session_reports_its_threshold_and_not_only_the_window_7966() {
        let policy = CompactionPolicy {
            reset: Some(ResetCompaction::at(36_000)),
            ..CompactionPolicy::default()
        };
        let triggers = ContextTriggers::new(&policy, 1_000_000, None, 30_000);
        assert_eq!(
            serde_json::to_value(triggers).unwrap(),
            serde_json::json!({
                "mode": "reset",
                "reset": {
                    "threshold_conversation_tokens": 36_000,
                    "limit_tokens": 48_000,
                    "conversation_tokens": 30_000,
                    "conversation_tokens_until_reset": 6_000,
                },
                "compaction": {"threshold_live_tokens": 750_000, "threshold_messages": 180},
                "result_cut": {
                    "newest_result_bytes": 8_000,
                    "earlier_result_bytes": 2_000,
                    "applies": triggers.result_cut.applies,
                },
            })
        );
    }

    #[test]
    fn a_summary_session_reports_the_budgeted_live_trigger_7966() {
        let triggers =
            ContextTriggers::new(&CompactionPolicy::default(), 1_000_000, Some(96_000), 5);
        assert_eq!(triggers.mode, CompactionMode::Summary);
        assert_eq!(triggers.reset, None);
        assert_eq!(triggers.compaction.threshold_live_tokens, 96_000);
        assert!(
            triggers
                .result_budget_note()
                .contains("compaction starts at 96000 tokens of live context")
        );
    }

    #[test]
    fn only_local_read_file_and_web_fetch_state_the_budget_7966() {
        let policy = CompactionPolicy {
            reset: Some(ResetCompaction::at(36_000)),
            ..CompactionPolicy::default()
        };
        let triggers = ContextTriggers::new(&policy, 1_000_000, None, 0);
        let mut specs = [
            spec("read_file", HarnessToolSpecKind::Function),
            spec("web_fetch", HarnessToolSpecKind::Deferred),
            spec("grep", HarnessToolSpecKind::Function),
        ];
        triggers.annotate(&mut specs);
        let note = triggers.result_budget_note();
        assert!(
            note.contains("starts at 36000 conversation tokens"),
            "{note}"
        );
        assert!(note.contains("over 8000 bytes (from earlier steps: over 2000 bytes)"));
        assert_eq!(specs[0].description, format!("Base.{note}"));
        assert_eq!(specs[1].description, format!("Base.{note}"));
        assert_eq!(specs[2].description, "Base.");
        let later = ContextTriggers::new(&policy, 1_000_000, None, 20_000);
        assert_eq!(later.result_budget_note(), note);
    }
}
