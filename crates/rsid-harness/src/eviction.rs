// #7960: the portable tool-result eviction pass that runs ahead of Tier 1.

use crate::compaction::{ContextMeasure, leading_system_len};
use crate::recall::RECALL_TOOL;
use crate::types::{ChatMessage, MessageRole, TokenUsage};
use rsi_common::compaction_policy::{
    CompactionPolicy, EVICT_FLOOR_PERCENT, EVICT_TRIGGER_PERCENT, EvictToolResults,
};
use serde::Serialize;
use std::collections::HashMap;

pub const STUB_PREFIX: &str = "[evicted tool result:";
const READ_OUTPUT_TOOL: &str = "read_output";
const HANDLE_MARKER: &str = "read_output {\"handle\":\"";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EvictionReport {
    pub evicted_results: usize,
    pub chars_cleared: usize,
    pub tokens_before: u64,
    pub tokens_after: u64,
    pub trigger_tokens: u64,
    pub floor_tokens: u64,
}

#[must_use]
pub fn tier_one_live_tokens(
    policy: &CompactionPolicy,
    token_limit: u64,
    budget_tokens: Option<u64>,
    measure: &ContextMeasure,
    history: &[ChatMessage],
) -> u64 {
    let summary = policy.threshold_tokens(token_limit, budget_tokens);
    match &policy.reset {
        Some(reset) => summary.min(
            reset
                .threshold_tokens
                .saturating_add(measure.front_tokens(history)),
        ),
        None => summary,
    }
}

/// Format: `(trigger, floor)` in live-context tokens, both below the Tier 1 trigger.
#[must_use]
pub fn thresholds(tier_one_live: u64) -> (u64, u64) {
    (
        tier_one_live.saturating_mul(EVICT_TRIGGER_PERCENT) / 100,
        tier_one_live.saturating_mul(EVICT_FLOOR_PERCENT) / 100,
    )
}

fn call_names(history: &[ChatMessage]) -> HashMap<&str, &str> {
    history
        .iter()
        .flat_map(|message| &message.tool_calls)
        .map(|call| (call.id.as_str(), call.name.as_str()))
        .collect()
}

fn recover_note(content: &str) -> String {
    let handle = content.find(HANDLE_MARKER).and_then(|at| {
        let rest = &content[at + HANDLE_MARKER.len()..];
        rest.find('"').map(|end| &rest[..end])
    });
    match handle {
        Some(handle) => format!("recover with read_output {{\"handle\":\"{handle}\"}}"),
        None => "re-run the call if its output is needed again".to_string(),
    }
}

fn stub(tool: &str, call_id: &str, content: &str) -> String {
    format!(
        "{STUB_PREFIX} {tool}, {} chars, call {call_id}; {}]",
        content.len(),
        recover_note(content)
    )
}

fn evictable(message: &ChatMessage, tool: Option<&str>, config: &EvictToolResults) -> bool {
    message.role == MessageRole::Tool
        && !message.is_error
        && message.content.len() >= config.min_result_chars
        && !message.content.starts_with(STUB_PREFIX)
        && !message.content.starts_with("Error:")
        && !message.content.starts_with("[recall status=")
        && !message.has_typed_tool_blocks()
        && tool.is_some_and(|name| name != RECALL_TOOL && name != READ_OUTPUT_TOOL)
}

fn estimated(text: &str) -> u64 {
    text.len().div_ceil(4) as u64
}

pub fn evict_tool_results(
    history: &mut [ChatMessage],
    policy: &CompactionPolicy,
    token_limit: u64,
    budget_tokens: Option<u64>,
    measure: &ContextMeasure,
) -> Option<EvictionReport> {
    let config = policy.evict?;
    let tier_one = tier_one_live_tokens(policy, token_limit, budget_tokens, measure, history);
    let (trigger_tokens, floor_tokens) = thresholds(tier_one);
    let live = measure.live_tokens(history);
    if live < trigger_tokens {
        return None;
    }
    let goal = live
        .saturating_sub(floor_tokens)
        .max(config.min_clear_tokens);
    let scale = measure.scale_permille(history);
    let head = leading_system_len(history);
    let tool_positions: Vec<usize> = (head..history.len())
        .filter(|&at| history[at].role == MessageRole::Tool)
        .collect();
    let protected_from = tool_positions
        .len()
        .saturating_sub(config.keep_recent_results);
    let names = call_names(history);
    let mut plan: Vec<(usize, String)> = Vec::new();
    let mut cleared = 0_u64;
    for &at in &tool_positions[..protected_from] {
        if cleared >= goal {
            break;
        }
        let message = &history[at];
        let Some(call_id) = message.tool_call_id.as_deref() else {
            continue;
        };
        let tool = names.get(call_id).copied();
        if !evictable(message, tool, &config) {
            continue;
        }
        let text = stub(tool.unwrap_or_default(), call_id, &message.content);
        let saved = estimated(&message.content).saturating_sub(estimated(&text));
        cleared = cleared.saturating_add(saved.saturating_mul(scale) / 1_000);
        plan.push((at, text));
    }
    if plan.is_empty() || cleared < config.min_clear_tokens {
        return None;
    }
    let mut chars_cleared = 0_usize;
    for (at, text) in &plan {
        chars_cleared += history[*at].content.len().saturating_sub(text.len());
        history[*at].content.clone_from(text);
    }
    Some(EvictionReport {
        evicted_results: plan.len(),
        chars_cleared,
        tokens_before: live,
        tokens_after: live.saturating_sub(cleared),
        trigger_tokens,
        floor_tokens,
    })
}

#[must_use]
pub fn cache_read_permille(usage: &TokenUsage, full_prompt_tokens: u64) -> u64 {
    if full_prompt_tokens == 0 {
        return 0;
    }
    let read = usage.cache_read_tokens.min(full_prompt_tokens);
    u64::try_from(u128::from(read) * 1_000 / u128::from(full_prompt_tokens)).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ToolCall;

    fn call(id: &str, name: &str) -> ChatMessage {
        let mut message = ChatMessage::assistant("");
        message.tool_calls.push(ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: "{}".into(),
            hosted: false,
            hosted_result: None,
        });
        message
    }

    fn exchange(history: &mut Vec<ChatMessage>, id: &str, tool: &str, body: String) {
        history.push(call(id, tool));
        history.push(ChatMessage::tool_result(id, body));
    }

    fn policy(keep: usize) -> CompactionPolicy {
        let mut policy = CompactionPolicy::default().with_evict(true);
        policy.evict = Some(EvictToolResults {
            keep_recent_results: keep,
            min_result_chars: 400,
            min_clear_tokens: 200,
        });
        policy
    }

    fn big_history(results: usize) -> Vec<ChatMessage> {
        let mut history = vec![ChatMessage::system("system"), ChatMessage::user("task")];
        for n in 0..results {
            exchange(
                &mut history,
                &format!("c{n}"),
                "read_file",
                "x".repeat(4_000),
            );
        }
        history
    }

    fn run(history: &mut [ChatMessage], policy: &CompactionPolicy) -> Option<EvictionReport> {
        run_at(history, policy, 40_000)
    }

    fn run_at(
        history: &mut [ChatMessage],
        policy: &CompactionPolicy,
        window: u64,
    ) -> Option<EvictionReport> {
        evict_tool_results(history, policy, window, None, &ContextMeasure::default())
    }

    fn contents(history: &[ChatMessage]) -> Vec<String> {
        history.iter().map(|m| m.content.clone()).collect()
    }

    #[test]
    fn below_the_trigger_nothing_is_rewritten() {
        let mut history = big_history(3);
        let before = contents(&history);
        assert!(run(&mut history, &policy(1)).is_none());
        assert_eq!(contents(&history), before);
    }

    #[test]
    fn one_pass_clears_the_oldest_results_to_the_floor_and_keeps_calls_and_recent_results() {
        let mut history = big_history(20);
        let calls: Vec<_> = history.iter().map(|m| m.tool_calls.len()).collect();
        let policy = policy(3);
        let report = run(&mut history, &policy).expect("pass fires");
        assert!(
            report.tokens_after <= report.floor_tokens + 1_100,
            "{report:?}"
        );
        assert_eq!(
            calls,
            history
                .iter()
                .map(|m| m.tool_calls.len())
                .collect::<Vec<_>>()
        );
        let stubbed: Vec<usize> = history
            .iter()
            .enumerate()
            .filter(|(_, m)| m.content.starts_with(STUB_PREFIX))
            .map(|(at, _)| at)
            .collect();
        assert_eq!(stubbed.len(), report.evicted_results);
        assert_eq!(stubbed[0], 3, "oldest result first");
        let tail: Vec<_> = history
            .iter()
            .filter(|m| m.role == MessageRole::Tool)
            .rev()
            .take(3)
            .collect();
        assert!(tail.iter().all(|m| m.content.len() == 4_000));
        assert!(history[3].content.contains("read_file"));
        assert!(history[3].content.contains("call c0"));
    }

    #[test]
    fn a_second_pass_on_the_evicted_history_changes_nothing() {
        let mut history = big_history(20);
        let policy = policy(3);
        assert!(run(&mut history, &policy).is_some());
        let after_first = contents(&history);
        assert!(run(&mut history, &policy).is_none());
        assert_eq!(contents(&history), after_first);
    }

    #[test]
    fn errors_refusals_recall_read_output_and_typed_blocks_are_never_evicted() {
        let mut history = vec![ChatMessage::system("system"), ChatMessage::user("task")];
        history.push(call("e", "bash"));
        history.push(ChatMessage::tool_error_result("e", "boom ".repeat(1_000)));
        exchange(
            &mut history,
            "r",
            RECALL_TOOL,
            "[recall status=found origin=x]\n".to_string() + &"y".repeat(5_000),
        );
        exchange(&mut history, "o", "read_output", "z".repeat(5_000));
        exchange(
            &mut history,
            "n",
            "bash",
            format!("Error: refused {}", "q".repeat(5_000)),
        );
        history.push(call("b", "view_image"));
        history.push(ChatMessage::tool_result_blocks(
            "b",
            vec![crate::types::ToolContentBlock::Text {
                text: "t".repeat(5_000),
            }],
            false,
        ));
        for n in 0..4 {
            exchange(
                &mut history,
                &format!("k{n}"),
                "read_file",
                "x".repeat(4_000),
            );
        }
        let before = contents(&history);
        let report = run_at(&mut history, &policy(1), 10_000).expect("pass fires");
        assert!(report.evicted_results > 0);
        for at in 0..before.len() - 8 {
            assert_eq!(history[at].content, before[at], "message {at} must stay");
        }
    }

    #[test]
    fn a_spilled_result_keeps_its_read_output_handle_in_the_stub() {
        let mut history = vec![ChatMessage::system("system"), ChatMessage::user("task")];
        let body = format!(
            "{}\nfull: read_output {{\"handle\":\"ab12cd34/7\",\"grep\":\"P\"}} (grep, range optional)",
            "x".repeat(4_000)
        );
        exchange(&mut history, "s", "bash", body);
        for n in 0..12 {
            exchange(
                &mut history,
                &format!("k{n}"),
                "read_file",
                "x".repeat(4_000),
            );
        }
        run_at(&mut history, &policy(2), 10_000).expect("pass fires");
        assert!(
            history[3]
                .content
                .contains("read_output {\"handle\":\"ab12cd34/7\"}")
        );
    }

    #[test]
    fn a_pass_that_cannot_clear_the_minimum_changes_nothing() {
        let mut history = big_history(20);
        let mut policy = policy(3);
        policy.evict.as_mut().unwrap().min_clear_tokens = 1_000_000;
        let before = contents(&history);
        assert!(run(&mut history, &policy).is_none());
        assert_eq!(contents(&history), before);
    }

    #[test]
    fn eviction_fires_well_below_tier_one_and_clears_far_under_it() {
        let policy = policy(3);
        let tier_one = policy.threshold_tokens(40_000, None);
        let (trigger, floor) = thresholds(tier_one);
        assert!(trigger * 100 <= tier_one * 60);
        assert!(floor < trigger && trigger < tier_one);
        assert_eq!(tier_one, 30_000);
    }

    #[test]
    fn the_cache_read_share_is_in_thousandths_of_the_full_prompt() {
        let usage = TokenUsage {
            cache_read_tokens: 750,
            ..TokenUsage::default()
        };
        assert_eq!(cache_read_permille(&usage, 1_000), 750);
        assert_eq!(cache_read_permille(&usage, 0), 0);
        assert_eq!(cache_read_permille(&usage, 500), 1_000);
    }
}
