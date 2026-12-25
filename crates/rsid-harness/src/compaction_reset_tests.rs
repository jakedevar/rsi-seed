//! #7487: the reset compaction mode.

use super::*;
use crate::compaction::SummaryOutcome;
use crate::types::{ChatRequest, TokenUsage, ToolCall};
use async_trait::async_trait;
use rsi_common::types::{ConversationEvent, EventType, Role};
use std::sync::Mutex;

const TASK: &str = "TASK: fix the parser in src/parse.rs";
const LATER: &str = "LATER INSTRUCTION: also keep the old API";

/// A summary transport that records its requests and answers with `summary`
/// (`None` denies the call).
#[derive(Default)]
struct Summaries {
    summary: Option<String>,
    calls: Mutex<Vec<ChatRequest>>,
}

#[async_trait]
impl SummaryTransport for Summaries {
    async fn summarize(
        &self,
        request: &ChatRequest,
        _key: &str,
        _transcript: &str,
        _cancel: &CancellationToken,
    ) -> Result<SummaryOutcome, CompactionError> {
        self.calls.lock().unwrap().push(request.clone());
        Ok(self
            .summary
            .clone()
            .map_or(SummaryOutcome::PolicyDenied, SummaryOutcome::Summary))
    }
}

fn reset_policy(threshold_tokens: u64) -> CompactionPolicy {
    CompactionPolicy {
        reset: Some(ResetCompaction::at(threshold_tokens)),
        ..CompactionPolicy::default()
    }
}

/// System prompt, the task, `exchanges` read exchanges of `pad` bytes each,
/// a later operator instruction and loop nudges between them.
fn history(exchanges: usize, pad: usize) -> Vec<ChatMessage> {
    let mut history = vec![ChatMessage::system("SYSTEM"), ChatMessage::user(TASK)];
    for n in 0..exchanges {
        let mut call = ChatMessage::assistant("");
        call.tool_calls.push(ToolCall {
            id: format!("c{n}"),
            name: "read_file".into(),
            arguments: format!(r#"{{"path":"src/f{n}.rs"}}"#),
            hosted: false,
            hosted_result: None,
        });
        history.push(call);
        history.push(ChatMessage::tool_result(format!("c{n}"), "x".repeat(pad)));
        if n == 1 {
            history.push(ChatMessage::user(LATER));
            history.push(ChatMessage::user(
                crate::agent_loop::LENGTH_ACT_RETRY_PROMPT,
            ));
            history.push(ChatMessage::user("[harness] You called `x` three times."));
        }
    }
    history
}

fn recap_response(content: &str, calls: usize, stop: &str) -> ChatResponse {
    ChatResponse {
        content: content.into(),
        tool_calls: (0..calls)
            .map(|n| ToolCall {
                id: format!("recap{n}"),
                name: "shell".into(),
                arguments: r#"{"command":"ls"}"#.into(),
                hosted: false,
                hosted_result: None,
            })
            .collect(),
        usage: TokenUsage {
            prompt_tokens: 900,
            cache_read_tokens: 9_000,
            completion_tokens: 300,
            ..TokenUsage::default()
        },
        reasoning_content: None,
        reasoning_details: None,
        stop_reason: Some(stop.into()),
    }
}

async fn complete(
    history: &mut Vec<ChatMessage>,
    response: &ChatResponse,
    policy: &CompactionPolicy,
    transport: &Summaries,
) -> Option<CompactionRecord> {
    let measure = ContextMeasure::default();
    let trigger = due(policy.reset.as_ref().unwrap(), history, &measure).expect("due");
    history.push(ChatMessage::user(recap_prompt(
        policy.reset.as_ref().unwrap(),
        trigger,
        4_000,
        history,
    )));
    complete_recap(
        history,
        response,
        trigger,
        7,
        policy,
        transport,
        "test-model",
        200_000,
        &measure,
        &CancellationToken::new(),
    )
    .await
    .unwrap()
}

fn trigger() -> ResetTrigger {
    ResetTrigger {
        conversation_tokens: 9_000,
        live_tokens: 9_500,
    }
}

fn contents(history: &[ChatMessage]) -> Vec<(MessageRole, String)> {
    history
        .iter()
        .map(|message| (message.role, message.content.clone()))
        .collect()
}

/// The trigger is the absolute threshold on conversation tokens: it fires at
/// the threshold, not below it, and the fixed front (system prompt, tool
/// specs) does not count toward it.
#[test]
fn the_trigger_fires_at_the_absolute_conversation_threshold() {
    let reset = ResetCompaction::at(8_000);
    // 4 exchanges of 8,000 bytes: about 8,000 conversation tokens.
    let below = history(3, 8_000);
    let at = history(4, 8_000);
    let measure = ContextMeasure::default();
    assert!(measure.conversation_tokens(&below) < 8_000);
    assert_eq!(due(&reset, &below, &measure), None);
    let trigger = due(&reset, &at, &measure).expect("at the threshold");
    assert!(trigger.conversation_tokens >= 8_000);
    assert!(trigger.live_tokens > trigger.conversation_tokens);

    // A large fixed front moves the live context, not the trigger.
    let mut big_front = below.clone();
    big_front[0] = ChatMessage::system("S".repeat(400_000));
    let heavy_tools = ContextMeasure {
        tool_spec_tokens: 50_000,
        ..ContextMeasure::default()
    };
    assert_eq!(
        heavy_tools.conversation_tokens(&big_front),
        measure.conversation_tokens(&below)
    );
    assert_eq!(due(&reset, &big_front, &heavy_tools), None);

    // Only instructions to drop: nothing a reset could shrink.
    let only_task = vec![
        ChatMessage::system("S"),
        ChatMessage::user("t".repeat(64_000)),
    ];
    assert_eq!(due(&reset, &only_task, &measure), None);
}

/// The rebuilt history is exactly system prompt + task + instructions (word
/// for word, loop nudges left out) + recap, and the record names it.
#[tokio::test]
async fn the_reset_history_is_system_task_instructions_and_recap() {
    let policy = reset_policy(8_000);
    let mut history = history(4, 8_000);
    let transport = Summaries::default();
    let recap = "## Objective\nFix the parser.\n## Established facts\n- src/parse.rs:10-40";
    let notice = trigger_notice(
        ContextMeasure::default().conversation_tokens(&history),
        8_000,
    );
    let record = complete(
        &mut history,
        &recap_response(recap, 0, "end_turn"),
        &policy,
        &transport,
    )
    .await
    .expect("a reset");
    let summary = format!("{RECAP_HEADER}\n{notice}\n\n{recap}");
    assert_eq!(
        contents(&history),
        vec![
            (MessageRole::System, "SYSTEM".to_string()),
            (MessageRole::User, TASK.to_string()),
            (MessageRole::User, LATER.to_string()),
            (
                MessageRole::System,
                format!("[Conversation summary: {summary}]")
            ),
        ]
    );
    assert!(
        transport.calls.lock().unwrap().is_empty(),
        "no summary call"
    );
    assert_eq!(record.summary.as_deref(), Some(summary.as_str()));
    assert_eq!(record.kept_messages, 0);
    assert_eq!(record.fallback, None);
    let reset = record.reset.expect("reset record");
    assert!(reset.applied);
    assert_eq!(reset.threshold_tokens, 8_000);
    assert_eq!(reset.limit_tokens, 12_000);
    assert_eq!(reset.turn_index, 7);
    assert_eq!(reset.recap_bytes, recap.len());
    assert_eq!(reset.kept_instructions, 2);
    assert_eq!(reset.dropped_instructions, 0);
    assert_eq!(reset.refused_tool_calls, 0);
    assert_eq!(reset.recap_cache_read_tokens, 9_000);
    assert!(reset.conversation_tokens_before >= 8_000);
    assert!(reset.conversation_tokens_after < 200, "{reset:?}");
    assert!(reset.tokens_after < reset.conversation_tokens_before);
    assert_eq!(reset.failure, None);
}

/// A tool call in the recap step is refused: never run, counted, and the
/// recap text still used. A response with only tool calls is no recap.
#[tokio::test]
async fn a_tool_call_in_the_recap_step_is_refused() {
    let policy = reset_policy(8_000);
    let mut history = history(4, 8_000);
    let record = complete(
        &mut history,
        &recap_response("## Objective\nFix it.", 2, "tool_use"),
        &policy,
        &Summaries::default(),
    )
    .await
    .unwrap();
    let reset = record.reset.unwrap();
    assert!(reset.applied);
    assert_eq!(reset.refused_tool_calls, 2);
    assert!(
        history.iter().all(|message| message.tool_calls.is_empty()),
        "no refused call reaches the history"
    );

    let mut history = self::history(4, 8_000);
    let transport = Summaries {
        summary: Some("tier one summary".into()),
        ..Summaries::default()
    };
    let record = complete(
        &mut history,
        &recap_response("", 1, "tool_use"),
        &policy,
        &transport,
    )
    .await
    .unwrap();
    let reset = record.reset.unwrap();
    assert!(!reset.applied);
    assert_eq!(reset.failure.as_deref(), Some("recap_tool_call"));
    assert_eq!(reset.refused_tool_calls, 1);
    assert_eq!(transport.calls.lock().unwrap().len(), 1);
}

/// A recap that is empty, cut off at its output limit or too long to fit
/// under the threshold falls back to Tier 1, which lands under it; the record
/// says why. The recap prompt never stays in the history.
#[tokio::test]
async fn a_failed_recap_falls_back_to_tier_one_under_the_threshold() {
    let policy = reset_policy(8_000);
    for (response, failure) in [
        (recap_response("", 0, "end_turn"), "recap_empty"),
        (
            recap_response("half a re", 0, "max_tokens"),
            "recap_truncated",
        ),
        (
            recap_response(&"long recap ".repeat(4_000), 0, "end_turn"),
            "recap_overrun",
        ),
    ] {
        let mut history = history(6, 8_000);
        let transport = Summaries {
            summary: Some("tier one summary".into()),
            ..Summaries::default()
        };
        let record = complete(&mut history, &response, &policy, &transport)
            .await
            .expect("Tier 1 compacted");
        assert_eq!(transport.calls.lock().unwrap().len(), 1, "{failure}");
        assert_eq!(record.summary.as_deref(), Some("tier one summary"));
        assert!(record.kept_messages > 0, "Tier 1 keeps a tail");
        let reset = record.reset.expect("the failed reset is recorded");
        assert!(!reset.applied);
        assert_eq!(reset.failure.as_deref(), Some(failure));
        assert!(
            reset.conversation_tokens_after < 8_000,
            "{failure}: {reset:?}"
        );
        assert!(history.iter().all(|message| !is_recap_prompt(message)));
        assert!(history.iter().any(|message| message.content == TASK));
    }
}

/// Older instructions beyond the kept share are dropped and counted; the task
/// and the newest instructions stay.
#[test]
fn instructions_beyond_the_kept_share_drop_oldest_first() {
    let mut history = vec![ChatMessage::system("S"), ChatMessage::user(TASK)];
    for n in 0..5 {
        history.push(ChatMessage::user(format!("{n}{}", "i".repeat(3_999))));
        history.push(ChatMessage::assistant("ok"));
    }
    // Budget of 2,000 tokens: two 1,000-token instructions fit.
    let plan = kept_instructions(&history, 1, history.len(), 2_000);
    let kept: Vec<char> = plan
        .kept
        .iter()
        .map(|&idx| history[idx].content.chars().next().unwrap())
        .collect();
    assert_eq!(kept, ['T', '3', '4']);
    assert_eq!(plan.dropped, [2, 4, 6]);
    assert_eq!(plan.notices, 0);
}

/// The reset state stops trying after the failure limit and marks the next
/// front only after an applied reset.
#[test]
fn the_reset_state_counts_failures_and_marks_the_front() {
    let policy = reset_policy(8_000);
    let history = history(4, 8_000);
    let measure = ContextMeasure::default();
    let mut state = ResetState::default();
    assert!(state.due(&policy, &history, &measure).is_some());
    assert!(
        ResetState::default()
            .due(&CompactionPolicy::default(), &history, &measure)
            .is_none(),
        "summary mode never resets"
    );
    state.settle(None);
    assert!(!state.front_reset);
    assert!(state.due(&policy, &history, &measure).is_some());
    state.settle(None);
    assert_eq!(state.failures, MAX_RESET_FAILURES_PER_TURN);
    assert!(state.due(&policy, &history, &measure).is_none());

    let mut state = ResetState::default();
    state.settle(Some(CompactionRecord {
        summary: Some("recap".into()),
        kept_messages: 0,
        messages_before: 10,
        tokens_before: 9_000,
        fallback: None,
        cut_tool_results: 0,
        archived_events: None,
        cut_newest_tool_results: 0,
        reset: Some(ResetRecord {
            applied: true,
            ..ResetRecord::default()
        }),
    }));
    assert!(state.front_reset);
    assert_eq!(state.failures, 0);
    // The record waits for the next step; no second recap meanwhile.
    assert!(state.due(&policy, &history, &measure).is_none());
}

/// A continued session rebuilds the same reset history from its stored rows:
/// the `Compressed` row's `reset` metadata keeps every instruction.
#[tokio::test]
async fn a_continued_session_rebuilds_the_reset_history() {
    let policy = reset_policy(8_000);
    let mut live = history(4, 8_000);
    let record = complete(
        &mut live,
        &recap_response("## Objective\nFix it.", 0, "end_turn"),
        &policy,
        &Summaries::default(),
    )
    .await
    .unwrap();
    let event = |sequence: i32, event_type, role, content: &str, metadata| ConversationEvent {
        id: i64::from(sequence),
        session_id: uuid::Uuid::nil(),
        sequence,
        event_type,
        role,
        created_at: chrono::Utc::now(),
        content: content.to_owned(),
        tool_name: None,
        tool_input: None,
        offload_id: None,
        tool_use_id: None,
        metadata,
    };
    let reset = serde_json::to_value(record.reset.as_ref().unwrap()).unwrap();
    let events = vec![
        event(1, EventType::Message, Some(Role::User), TASK, None),
        event(
            2,
            EventType::Message,
            Some(Role::Assistant),
            "reading",
            None,
        ),
        event(3, EventType::Message, Some(Role::User), LATER, None),
        event(4, EventType::Message, Some(Role::Assistant), "more", None),
        event(
            5,
            EventType::Compressed,
            None,
            record.summary.as_deref().unwrap(),
            Some(Box::new(
                serde_json::json!({"kept_messages": 0, "reset": reset}),
            )),
        ),
    ];
    let mut resumed = crate::history::rebuild_history(&events);
    resumed.insert(0, ChatMessage::system("SYSTEM"));
    assert_eq!(contents(&resumed), contents(&live));
}

/// System prompt, the task, six operator instructions of about 1,000 tokens
/// each with read exchanges between them: at an 8K threshold the 4K
/// instruction budget keeps the newest four and drops the oldest two.
fn history_over_the_instruction_share() -> Vec<ChatMessage> {
    let mut history = vec![ChatMessage::system("SYSTEM"), ChatMessage::user(TASK)];
    for n in 0..6 {
        history.push(ChatMessage::user(format!(
            "OPERATOR INSTRUCTION {n}: {}",
            "keep ".repeat(795)
        )));
        let mut call = ChatMessage::assistant("");
        call.tool_calls.push(ToolCall {
            id: format!("c{n}"),
            name: "read_file".into(),
            arguments: format!(r#"{{"path":"src/f{n}.rs"}}"#),
            hosted: false,
            hosted_result: None,
        });
        history.push(call);
        history.push(ChatMessage::tool_result(format!("c{n}"), "x".repeat(2_000)));
    }
    history
}

/// #7547 acceptance: with instructions over the kept share, the kept set is
/// known before the recap step. Every instruction is either kept word for word
/// in the reset history or named in the recap prompt with a request to restate
/// it; the prompt never says "do not restate" then, also not for a custom
/// instruction. Without drops it keeps the original wording and names nothing.
#[tokio::test]
async fn an_instruction_the_reset_drops_is_named_for_the_recap_to_restate() {
    let policy = reset_policy(8_000);
    let reset = policy.reset.as_ref().unwrap();
    let mut history = history_over_the_instruction_share();
    let plan = reset_plan(&history, reset.threshold_tokens);
    assert_eq!(plan.dropped.len(), 2, "{plan:?}");
    let prompt = recap_prompt(reset, trigger(), 4_000, &history);
    assert!(!prompt.contains("do not restate"), "{prompt}");
    assert!(prompt.contains("## Instructions to keep"), "{prompt}");
    let instructions: Vec<String> = history
        .iter()
        .filter(|message| message.content.starts_with("OPERATOR INSTRUCTION"))
        .map(|message| message.content.clone())
        .collect();
    assert_eq!(instructions.len(), 6);

    let record = complete(
        &mut history,
        &recap_response("## Objective\nFix the parser.", 0, "end_turn"),
        &policy,
        &Summaries::default(),
    )
    .await
    .expect("a reset");
    let applied = record.reset.expect("reset record");
    assert!(applied.applied, "{applied:?}");
    assert_eq!(applied.dropped_instructions, 2);
    assert_eq!(
        applied.kept_instructions, 5,
        "the task and four instructions"
    );
    for instruction in &instructions {
        let kept = history
            .iter()
            .any(|message| &message.content == instruction);
        let named = prompt.contains(&instruction[..EXCERPT_CHARS]);
        assert!(
            kept != named,
            "kept={kept} named={named}: {instruction:.40}"
        );
    }
    // The two oldest are the named ones.
    assert!(prompt.contains("OPERATOR INSTRUCTION 0:"));
    assert!(prompt.contains("OPERATOR INSTRUCTION 1:"));
    assert!(!prompt.contains("OPERATOR INSTRUCTION 2:"));

    // A custom instruction gets the same list and is overridden.
    let custom = ResetCompaction {
        recap_instruction: Some(
            "Recap in {max_tokens} tokens; do not restate instructions.".into(),
        ),
        ..reset.clone()
    };
    let prompt = recap_prompt(
        &custom,
        trigger(),
        4_000,
        &history_over_the_instruction_share(),
    );
    assert!(prompt.contains("This overrides any request above not to restate instructions."));
    assert!(prompt.contains("OPERATOR INSTRUCTION 0:"));

    // Nothing dropped: the built-in wording, nothing named.
    let small = self::history(4, 8_000);
    assert_eq!(
        recap_prompt(reset, trigger(), 4_000, &small),
        format!(
            "{RECAP_PROMPT_PREFIX} {} {}",
            trigger_notice(9_000, 8_000),
            default_recap_instruction(4_000)
        )
    );
    // #7638: a custom instruction is closed by the no-tool sentence.
    assert_eq!(
        recap_prompt(&custom, trigger(), 4_000, &small),
        format!(
            "{RECAP_PROMPT_PREFIX} {} Recap in 4000 tokens; do not restate \
             instructions.{RECAP_NO_TOOLS_NOTE}",
            trigger_notice(9_000, custom.threshold_tokens)
        )
    );
}

/// #7547: daemon notices (scheduled wakes, terminal watches, nudges) are not
/// instructions: they take none of the kept budget, stay out of the reset
/// history and the recap prompt asks to carry what they still ask for. Mail
/// from a manager is an instruction and is kept.
#[tokio::test]
async fn daemon_notices_are_not_kept_and_do_not_crowd_out_instructions() {
    use rsi_common::daemon_message::{wrap, wrap_agent_message};
    let policy = reset_policy(8_000);
    let mut history = self::history(4, 8_000);
    let mail = wrap_agent_message(
        uuid::Uuid::nil(),
        uuid::Uuid::nil(),
        "MANAGER: ship it today",
    );
    // 20 notices of about 1,000 tokens each: five times the 4K budget.
    for n in 0..20 {
        let source = ["scheduled-wake", "terminal-watch", "stall-nudge"][n % 3];
        history.insert(2, ChatMessage::user(wrap(source, &"w".repeat(4_000))));
    }
    history.insert(2, ChatMessage::user(mail.clone()));
    let plan = reset_plan(&history, 8_000);
    assert_eq!(plan.notices, 20);
    assert!(plan.dropped.is_empty(), "{plan:?}");
    let prompt = recap_prompt(policy.reset.as_ref().unwrap(), trigger(), 4_000, &history);
    assert!(prompt.contains("Daemon notices"), "{prompt}");

    let record = complete(
        &mut history,
        &recap_response("## Objective\nFix it.", 0, "end_turn"),
        &policy,
        &Summaries::default(),
    )
    .await
    .unwrap();
    let reset = record.reset.unwrap();
    assert!(reset.applied, "{reset:?}");
    assert_eq!(reset.kept_instructions, 3, "task, mail, later instruction");
    assert_eq!(reset.dropped_instructions, 0);
    let users: Vec<&str> = history
        .iter()
        .filter(|message| message.role == MessageRole::User)
        .map(|message| message.content.as_str())
        .collect();
    assert_eq!(users, [TASK, mail.as_str(), LATER]);
}

/// #7547 (a): an applied reset leaves headroom. A recap whose rebuild would sit
/// between the headroom and the threshold falls back to Tier 1, which lands at
/// the headroom, so the next step is not straight back at the threshold.
#[tokio::test]
async fn a_reset_without_headroom_falls_back_to_tier_one_at_the_headroom() {
    let policy = reset_policy(8_000);
    let headroom = 8_000 * RESET_HEADROOM_PERCENT / 100;
    // About 6,500 tokens of recap: under the threshold, over the headroom.
    let recap = "fact ".repeat(5_200);
    let mut history = self::history(6, 8_000);
    let transport = Summaries {
        summary: Some("tier one summary".into()),
        ..Summaries::default()
    };
    let record = complete(
        &mut history,
        &recap_response(&recap, 0, "end_turn"),
        &policy,
        &transport,
    )
    .await
    .expect("Tier 1 compacted");
    let reset = record.reset.expect("the failed reset is recorded");
    assert!(!reset.applied);
    assert_eq!(reset.failure.as_deref(), Some("recap_overrun"));
    assert_eq!(transport.calls.lock().unwrap().len(), 1);
    assert!(reset.conversation_tokens_after <= headroom, "{reset:?}");
}

/// #7638: a hosted call in the recap ran at the provider, so it is counted apart from refused calls.
#[tokio::test]
async fn a_hosted_call_in_the_recap_is_counted_apart_from_refused_calls_7638() {
    let policy = reset_policy(8_000);
    let mut history = history(4, 8_000);
    let mut response = recap_response("## Objective\nFix it.", 2, "tool_use");
    response.tool_calls[0].hosted = true;
    let record = complete(&mut history, &response, &policy, &Summaries::default())
        .await
        .expect("a reset");
    let reset = record.reset.expect("reset record");
    assert!(reset.applied);
    assert_eq!(reset.hosted_tool_calls, 1);
    assert_eq!(reset.refused_tool_calls, 1);
}

async fn failed_recap_over_a_large_front(newest: usize) -> (Vec<ChatMessage>, CompactionRecord) {
    let policy = reset_policy(8_000);
    let mut history = history(6, 4_000);
    history[0] = ChatMessage::system("s".repeat(160_000));
    history.last_mut().unwrap().content = "y".repeat(newest);
    let transport = Summaries {
        summary: Some("tier one summary".into()),
        ..Summaries::default()
    };
    let record = complete(
        &mut history,
        &recap_response("## Objective", 0, "max_tokens"),
        &policy,
        &transport,
    )
    .await
    .expect("Tier 1 compacted");
    (history, record)
}

#[tokio::test]
async fn a_reset_fallback_keeps_a_result_that_fits_the_headroom_7966() {
    let (history, record) = failed_recap_over_a_large_front(12_000).await;
    let reset = record.reset.expect("the failed reset is recorded");
    assert_eq!(reset.failure.as_deref(), Some("recap_truncated"));
    assert!(reset.conversation_tokens_after <= 6_000, "{reset:?}");
    assert_eq!(history.last().unwrap().content, "y".repeat(12_000));
    assert_eq!(record.cut_tool_results, 0);
}

#[tokio::test]
async fn a_reset_fallback_cut_names_the_reset_threshold_and_the_limit_7966() {
    let (history, record) = failed_recap_over_a_large_front(40_000).await;
    assert_eq!(record.cut_newest_tool_results, 1);
    let newest = &history.last().unwrap().content;
    assert!(
        newest.contains(
            "of this tool result cut by context compaction to stay under the trigger \
             (reset threshold 8000 conversation tokens); per-result limit 8000 bytes"
        ),
        "{newest:.200}"
    );
}
