//! #9522 outcome 6: per-turn stream usage reconciliation, result shortfall
//! settlement on `turn_metrics`, and session-to-invocation completion totals.
//!
//! Moved out of the old daemon (`rsid::session::monitor` lines 1054-1699 and
//! `rsid::session::lifecycle` lines 949-1016 at rolling `54767c1d6148`) so the
//! seed daemon's turn loop uses the exact same deduplicated usage accounting
//! and carries the pure unit tests from `result_output_tests.rs`.

use std::collections::{HashMap, VecDeque};

use rsi_common::model_control::ModelUsageConfidence;
use rsi_common::types::{
    ContextUsageConfidence, Session, SessionProvider, SessionStatus, TurnMetric,
};
use rsid_store::model_control::InvocationCompletion;

use super::{ResultMetadata, ResultShortfall, TokenUsage, TurnMetricLedger};

/// Per-message deduplicated token counters tracked across repeated blocks of
/// one assistant API message.
#[derive(Debug, Default, Clone, Copy)]
struct CountedMessage {
    prompt: u64,
    cache_creation: u64,
    cache_read: u64,
    output: u64,
    cache_creation_5m: u64,
    cache_creation_1h: u64,
}

/// Incremental usage contributed by one stream event after deduplicating
/// repeated blocks of the same API message id.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct UsageStep {
    pub prompt_total: u64,
    pub cache_creation: u64,
    pub cache_read: u64,
    pub output: u64,
    pub cache_creation_5m: u64,
    pub cache_creation_1h: u64,
}

/// How many message ids one monitor remembers (a message repeats within one
/// assistant turn, so the oldest are safe to forget).
const MESSAGE_DEDUPE_CAP: usize = 4096;

/// #1000, #3534: per-turn state for the session's lifetime usage counters
/// (`Session.total_prompt_tokens`, `total_cache_*`, `total_output_tokens`).
///
/// `total_prompt_tokens` sums every model call's prompt (uncached input +
/// cache creation + cache read), either by adding per-call usage or copying a
/// provider's thread-lifetime counter; `total_input_tokens` stays the largest
/// single-call prompt (the context numerator). Claude Code emits one
/// `assistant` event per content block (thinking, text, tool_use) of ONE API
/// message and repeats that message's `usage` on each, so a message id is
/// counted once for every counter, not only the prompt. A repeat adds only
/// what grew since the last sighting, which also covers a usage that fills in
/// across the blocks.
#[derive(Debug, Default)]
pub struct PromptTotals {
    seen: HashMap<String, CountedMessage>,
    order: VecDeque<String>,
    harness_base: Option<u64>,
    output_counted: u64,
    cache_creation_counted: u64,
    cache_creation_5m_counted: u64,
    cache_creation_1h_counted: u64,
    prompt_counted: u64,
    cache_read_counted: u64,
}

impl PromptTotals {
    /// What one usage-bearing event adds to each lifetime counter.
    pub fn observe_step(
        &mut self,
        provider: SessionProvider,
        current: u64,
        message_id: Option<String>,
        usage: &TokenUsage,
    ) -> UsageStep {
        let call_prompt = if usage.prompt_tokens_total > 0 {
            usage.prompt_tokens_total
        } else {
            usage.total_input
        };
        let now = CountedMessage {
            prompt: call_prompt,
            cache_creation: usage.cache_creation,
            cache_read: usage.cache_read,
            output: usage.output,
            cache_creation_5m: usage.cache_creation_5m,
            cache_creation_1h: usage.cache_creation_1h,
        };
        let added = match message_id {
            Some(id) if provider != SessionProvider::Harness => self.count_message(id, now),
            _ => now,
        };
        self.output_counted = self.output_counted.saturating_add(added.output);
        self.prompt_counted = self.prompt_counted.saturating_add(added.prompt);
        self.cache_read_counted = self.cache_read_counted.saturating_add(added.cache_read);
        self.cache_creation_counted = self
            .cache_creation_counted
            .saturating_add(added.cache_creation);
        self.cache_creation_5m_counted = self
            .cache_creation_5m_counted
            .saturating_add(added.cache_creation_5m);
        self.cache_creation_1h_counted = self
            .cache_creation_1h_counted
            .saturating_add(added.cache_creation_1h);
        let prompt_total = if usage.prompt_tokens_cumulative {
            call_prompt
        } else if provider == SessionProvider::Harness {
            let base = *self.harness_base.get_or_insert(current);
            base.saturating_add(usage.prompt_tokens_total)
        } else {
            current.saturating_add(added.prompt)
        };
        UsageStep {
            prompt_total,
            cache_creation: added.cache_creation,
            cache_read: added.cache_read,
            output: added.output,
            cache_creation_5m: added.cache_creation_5m,
            cache_creation_1h: added.cache_creation_1h,
        }
    }

    fn count_message(&mut self, id: String, now: CountedMessage) -> CountedMessage {
        if let Some(prev) = self.seen.get_mut(&id) {
            let added = CountedMessage {
                prompt: now.prompt.saturating_sub(prev.prompt),
                cache_creation: now.cache_creation.saturating_sub(prev.cache_creation),
                cache_read: now.cache_read.saturating_sub(prev.cache_read),
                output: now.output.saturating_sub(prev.output),
                cache_creation_5m: now.cache_creation_5m.saturating_sub(prev.cache_creation_5m),
                cache_creation_1h: now.cache_creation_1h.saturating_sub(prev.cache_creation_1h),
            };
            prev.prompt = prev.prompt.max(now.prompt);
            prev.cache_creation = prev.cache_creation.max(now.cache_creation);
            prev.cache_read = prev.cache_read.max(now.cache_read);
            prev.output = prev.output.max(now.output);
            prev.cache_creation_5m = prev.cache_creation_5m.max(now.cache_creation_5m);
            prev.cache_creation_1h = prev.cache_creation_1h.max(now.cache_creation_1h);
            return added;
        }
        if self.order.len() >= MESSAGE_DEDUPE_CAP
            && let Some(oldest) = self.order.pop_front()
        {
            self.seen.remove(&oldest);
        }
        self.order.push_back(id.clone());
        self.seen.insert(id, now);
        now
    }

    /// #3534: add any output tokens the final `result` reports beyond what
    /// per-message `assistant` events already counted.
    pub fn reconcile_output(&mut self, reported_output: u64) -> u64 {
        let extra = reported_output.saturating_sub(self.output_counted);
        self.output_counted = self.output_counted.saturating_add(extra);
        extra
    }

    fn reconcile_prompt(&mut self, reported_prompt: u64) -> u64 {
        let extra = reported_prompt.saturating_sub(self.prompt_counted);
        self.prompt_counted = self.prompt_counted.saturating_add(extra);
        extra
    }

    fn reconcile_cache_read(&mut self, reported_cache_read: u64) -> u64 {
        let extra = reported_cache_read.saturating_sub(self.cache_read_counted);
        self.cache_read_counted = self.cache_read_counted.saturating_add(extra);
        extra
    }

    /// #7763: add any cache-write tokens (total and 5m/1h TTL splits) reported
    /// on the `result` event beyond what stream messages already counted.
    pub fn reconcile_cache_writes(&mut self, reported: ReportedCacheWrites) -> CacheWriteShortfall {
        let five_minute = reported.five_minute.map(|reported| {
            let extra = reported.saturating_sub(self.cache_creation_5m_counted);
            self.cache_creation_5m_counted = self.cache_creation_5m_counted.saturating_add(extra);
            extra
        });
        let one_hour = reported.one_hour.map(|reported| {
            let extra = reported.saturating_sub(self.cache_creation_1h_counted);
            self.cache_creation_1h_counted = self.cache_creation_1h_counted.saturating_add(extra);
            extra
        });
        let split_counted = self
            .cache_creation_5m_counted
            .saturating_add(self.cache_creation_1h_counted);
        let total = reported
            .total
            .unwrap_or(0)
            .max(split_counted)
            .saturating_sub(self.cache_creation_counted);
        self.cache_creation_counted = self.cache_creation_counted.saturating_add(total);
        CacheWriteShortfall {
            total,
            five_minute,
            one_hour,
        }
    }

    #[must_use]
    pub const fn process_totals(&self, thinking: u64) -> ResultShortfall {
        ResultShortfall {
            output: self.output_counted,
            thinking,
            cache_creation: self.cache_creation_counted,
            cache_creation_5m: self.cache_creation_5m_counted,
            cache_creation_1h: self.cache_creation_1h_counted,
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReportedCacheWrites {
    pub total: Option<u64>,
    pub five_minute: Option<u64>,
    pub one_hour: Option<u64>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CacheWriteShortfall {
    pub total: u64,
    pub five_minute: Option<u64>,
    pub one_hour: Option<u64>,
}

pub fn add_cache_writes(total: &mut Option<u64>, added: Option<u64>) {
    if let Some(added) = added.filter(|added| *added > 0 || total.is_none()) {
        *total = Some(total.unwrap_or(0).saturating_add(added));
    }
}

pub fn add_result_cache_writes(session: &mut Session, writes: CacheWriteShortfall) {
    add_cache_writes(
        &mut session.total_cache_creation_tokens,
        Some(writes.total).filter(|total| *total > 0),
    );
    add_cache_writes(&mut session.cache_creation_5m_tokens, writes.five_minute);
    add_cache_writes(&mut session.cache_creation_1h_tokens, writes.one_hour);
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ResultUsageShortfall {
    pub output: u64,
    pub prompt: u64,
    pub cache_read: u64,
    pub cache_writes: CacheWriteShortfall,
}

/// #7763: a Claude result reports its process's totals, so a result-only or
/// partial stream takes what its messages missed once.
pub fn reconcile_claude_result(
    prompt_totals: &mut PromptTotals,
    meta: &ResultMetadata,
) -> Option<ResultUsageShortfall> {
    if meta.final_output_tokens.is_none() && meta.final_input_tokens.is_none() {
        return None;
    }
    Some(ResultUsageShortfall {
        output: meta
            .final_output_tokens
            .map_or(0, |output| prompt_totals.reconcile_output(output)),
        prompt: meta
            .final_input_tokens
            .map_or(0, |prompt| prompt_totals.reconcile_prompt(prompt)),
        cache_read: meta
            .cache_read_tokens
            .map_or(0, |read| prompt_totals.reconcile_cache_read(read)),
        cache_writes: prompt_totals.reconcile_cache_writes(ReportedCacheWrites {
            total: meta.cache_creation_tokens,
            five_minute: meta.cache_creation_5m_tokens,
            one_hour: meta.cache_creation_1h_tokens,
        }),
    })
}

/// Apply a `ResultUsageShortfall` to a session's cumulative lifetime counters
/// and preserve a measured zero output/prompt when the result reported one.
pub fn apply_result_usage(
    session: &mut Session,
    live_prompt_tokens: &mut u64,
    live_output_tokens: &mut u64,
    added: ResultUsageShortfall,
) {
    if added.output > 0 {
        *live_output_tokens = live_output_tokens.saturating_add(added.output);
        session.total_output_tokens = Some(*live_output_tokens);
    }
    if added.prompt > 0 {
        *live_prompt_tokens = live_prompt_tokens.saturating_add(added.prompt);
        session.total_prompt_tokens = Some(*live_prompt_tokens);
    }
    if session.total_output_tokens.is_none() && session.output_tokens.is_some() {
        session.total_output_tokens = Some(*live_output_tokens);
    }
    if session_prompt_total(session).is_none() && session.input_tokens.is_some() {
        session.total_prompt_tokens = Some(*live_prompt_tokens);
    }
    if added.cache_read > 0 {
        session.total_cache_read_tokens = Some(
            session
                .total_cache_read_tokens
                .unwrap_or(0)
                .saturating_add(added.cache_read),
        );
    }
    add_result_cache_writes(session, added.cache_writes);
    if matches!(
        session.context_usage_confidence,
        ContextUsageConfidence::Missing
    ) {
        session.context_usage_confidence = ContextUsageConfidence::Full;
    }
}

#[derive(Debug)]
pub enum ResultTurnMetric {
    Amend {
        turn_number: i32,
        shortfall: ResultShortfall,
    },
    Insert(TurnMetric),
}

/// #7992: a later block of one message that grew its usage tops up that call's
/// own row, so the rows keep summing to what the session counted.
pub fn amend_repeated_call(
    ledger: &mut TurnMetricLedger,
    turn_metrics: &mut [TurnMetric],
    message_id: Option<&str>,
    step: UsageStep,
) -> Option<ResultTurnMetric> {
    let growth = ResultShortfall {
        output: step.output,
        thinking: 0,
        cache_creation: step.cache_creation,
        cache_creation_5m: step.cache_creation_5m,
        cache_creation_1h: step.cache_creation_1h,
    };
    if growth.is_empty() {
        return None;
    }
    let turn_number = ledger.call_row(message_id?)?;
    let row = turn_metrics
        .iter_mut()
        .rev()
        .find(|metric| metric.turn_number == turn_number);
    let growth = growth.fit_split_into(
        row.as_deref()
            .map_or_else(Default::default, ResultShortfall::of_metric),
    );
    if let Some(metric) = row {
        growth.apply(metric);
    }
    ledger.add_recorded(growth);
    Some(ResultTurnMetric::Amend {
        turn_number,
        shortfall: growth,
    })
}

/// #7763: this process's totals after the result are the target, so its turn
/// rows sum to what its invocation settles.
pub fn settle_result_turn_metrics(
    ledger: &mut TurnMetricLedger,
    turn_metrics: &mut Vec<TurnMetric>,
    process_totals: ResultShortfall,
    result_row: impl FnOnce(ResultShortfall) -> Option<TurnMetric>,
) -> Option<ResultTurnMetric> {
    let shortfall = ledger.settle_result(process_totals);
    if shortfall.is_empty() {
        return None;
    }
    if let Some(turn_number) = ledger.last_turn() {
        let row = turn_metrics
            .iter_mut()
            .rev()
            .find(|metric| metric.turn_number == turn_number);
        let shortfall = shortfall.fit_split_into(
            row.as_deref()
                .map_or_else(Default::default, ResultShortfall::of_metric),
        );
        if let Some(metric) = row {
            shortfall.apply(metric);
        }
        return (!shortfall.is_empty()).then_some(ResultTurnMetric::Amend {
            turn_number,
            shortfall,
        });
    }
    let metric = result_row(shortfall.fit_split_into(Default::default()))?;
    ledger.mark_result_row(metric.turn_number);
    turn_metrics.push(metric.clone());
    Some(ResultTurnMetric::Insert(metric))
}

/// Cumulative prompt total for usage stats and invocation settlement, falling
/// back to the legacy `total_input_tokens` peak on older rows.
#[must_use]
pub fn session_prompt_total(session: &Session) -> Option<u64> {
    session.total_prompt_tokens.or(session.total_input_tokens)
}

/// Prompt baseline a resumed invocation is measured from (#1000).
#[must_use]
pub fn session_prompt_baseline(session: &Session) -> u64 {
    session.total_prompt_tokens.unwrap_or(0)
}

fn invocation_confidence_from_session(confidence: ContextUsageConfidence) -> ModelUsageConfidence {
    match confidence {
        ContextUsageConfidence::Counted | ContextUsageConfidence::Full => {
            ModelUsageConfidence::Measured
        }
        ContextUsageConfidence::Partial => ModelUsageConfidence::Partial,
        ContextUsageConfidence::Stale => ModelUsageConfidence::Stale,
        ContextUsageConfidence::Missing => ModelUsageConfidence::Unavailable,
        _ => ModelUsageConfidence::Unavailable,
    }
}

/// Settlement figures for a session's launch or resume invocation (#586/#587,
/// #6137, #7763). Claude invocations omit `estimated_cost_usd` so the store
/// prices them from the four token classes and TTL cache splits at list price.
#[must_use]
pub fn session_invocation_completion(
    session: &Session,
    status: SessionStatus,
    wall_time_ms: Option<u64>,
    error_class_override: Option<String>,
) -> InvocationCompletion {
    let reported_input = session_prompt_total(session);
    let reported_output = session.total_output_tokens;
    let estimate = |value: Option<u64>| value.filter(|tokens| *tokens > 0);
    let estimated_input = estimate(session.daemon_input_tokens);
    let estimated_output = estimate(session.daemon_output_tokens);
    let reported_any = reported_input.is_some() || reported_output.is_some();
    let estimated_any = estimated_input.is_some() || estimated_output.is_some();
    let confidence = if reported_any {
        invocation_confidence_from_session(session.context_usage_confidence)
    } else if estimated_any {
        ModelUsageConfidence::Estimated
    } else {
        ModelUsageConfidence::Unavailable
    };
    let error_class = error_class_override.or_else(|| match status {
        SessionStatus::Completed | SessionStatus::Archived => None,
        SessionStatus::Interrupted => Some("interrupted".to_string()),
        SessionStatus::WaitingApproval => Some("waiting_approval".to_string()),
        SessionStatus::Failed => Some("failed".to_string()),
        SessionStatus::Starting => Some("starting".to_string()),
        SessionStatus::Running => Some("running".to_string()),
        SessionStatus::Deleted => Some("deleted".to_string()),
        _ => Some("unknown".to_string()),
    });
    InvocationCompletion {
        input_tokens: reported_input.or(estimated_input),
        output_tokens: reported_output.or(estimated_output),
        cache_creation_tokens: session.total_cache_creation_tokens,
        cache_creation_5m_tokens: session.cache_creation_5m_tokens,
        cache_creation_1h_tokens: session.cache_creation_1h_tokens,
        cache_read_tokens: session.total_cache_read_tokens,
        wall_time_ms: wall_time_ms.or(session.work_time_ms),
        estimated_cost_usd: (session.provider != SessionProvider::Claude)
            .then_some(session.cost_usd)
            .flatten(),
        error_class,
        confidence: Some(confidence),
        effort: session.effort.clone(),
        ..InvocationCompletion::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claude::StreamEvent;
    use crate::monitor::{
        build_turn_metric, extract_result_metadata, extract_token_usage, result_shortfall_usage,
    };
    use uuid::Uuid;

    const BEDROCK_OPUS: &str = "us.anthropic.claude-opus-5-5-v1:0";

    fn assistant_block(id: &str, cache_read: u64, output: u64) -> StreamEvent {
        StreamEvent {
            event_type: "assistant".into(),
            data: serde_json::json!({"message": {
                "id": id,
                "model": BEDROCK_OPUS,
                "content": [{"type": "text", "text": "synthetic"}],
                "usage": {
                    "input_tokens": 3,
                    "cache_creation_input_tokens": 100,
                    "cache_read_input_tokens": cache_read,
                    "output_tokens": output
                }
            }}),
        }
    }

    fn invocation_result(output: u64, thinking: u64) -> StreamEvent {
        StreamEvent {
            event_type: "result".into(),
            data: serde_json::json!({
                "subtype": "success",
                "is_error": false,
                "num_turns": 2,
                "duration_ms": 1_000,
                "usage": {
                    "input_tokens": 6,
                    "cache_creation_input_tokens": 200,
                    "cache_read_input_tokens": 3_000,
                    "output_tokens": output,
                    "output_tokens_details": {"thinking_tokens": thinking}
                },
                "modelUsage": {BEDROCK_OPUS: {"outputTokens": output, "contextWindow": 200_000}}
            }),
        }
    }

    fn invocation_result_by_ttl(output: u64, five_minute: u64, one_hour: u64) -> StreamEvent {
        StreamEvent {
            event_type: "result".into(),
            data: serde_json::json!({
                "subtype": "success",
                "is_error": false,
                "num_turns": 2,
                "duration_ms": 1_000,
                "usage": {
                    "input_tokens": 6,
                    "cache_creation_input_tokens": five_minute + one_hour,
                    "cache_read_input_tokens": 3_000,
                    "output_tokens": output,
                    "cache_creation": {
                        "ephemeral_5m_input_tokens": five_minute,
                        "ephemeral_1h_input_tokens": one_hour
                    }
                },
                "modelUsage": {BEDROCK_OPUS: {"outputTokens": output, "contextWindow": 200_000}}
            }),
        }
    }

    struct Process {
        totals: PromptTotals,
        ledger: TurnMetricLedger,
        turn: i32,
    }

    impl Process {
        fn new() -> Self {
            Self {
                totals: PromptTotals::default(),
                ledger: TurnMetricLedger::default(),
                turn: 0,
            }
        }

        fn stream(&mut self, session_id: Uuid, metrics: &mut Vec<TurnMetric>, event: &StreamEvent) {
            let usage = extract_token_usage(event).unwrap();
            if self.ledger.is_new_provider_call(&usage) {
                self.turn += 1;
                let metric = build_turn_metric(session_id, self.turn, &usage, &[], None);
                self.ledger.record(&metric);
                metrics.push(metric);
            }
            self.totals
                .observe_step(SessionProvider::Claude, 0, usage.message_id.clone(), &usage);
        }

        fn result(
            &mut self,
            session_id: Uuid,
            metrics: &mut Vec<TurnMetric>,
            event: &StreamEvent,
        ) -> Option<ResultTurnMetric> {
            self.result_into(session_id, metrics, event).0
        }

        fn result_into(
            &mut self,
            session_id: Uuid,
            metrics: &mut Vec<TurnMetric>,
            event: &StreamEvent,
        ) -> (Option<ResultTurnMetric>, CacheWriteShortfall) {
            let meta = extract_result_metadata(event, Some(BEDROCK_OPUS));
            self.totals
                .reconcile_output(meta.final_output_tokens.unwrap());
            let cache_writes = self.totals.reconcile_cache_writes(ReportedCacheWrites {
                total: meta.cache_creation_tokens,
                five_minute: meta.cache_creation_5m_tokens,
                one_hour: meta.cache_creation_1h_tokens,
            });
            let turn = &mut self.turn;
            let metric = settle_result_turn_metrics(
                &mut self.ledger,
                metrics,
                self.totals
                    .process_totals(meta.thinking_tokens.unwrap_or(0)),
                |shortfall| {
                    let usage = result_shortfall_usage(event, shortfall)?;
                    *turn += 1;
                    Some(build_turn_metric(session_id, *turn, &usage, &[], None))
                },
            );
            (metric, cache_writes)
        }
    }

    fn assert_split_within_total(metrics: &[TurnMetric]) {
        for metric in metrics {
            assert!(
                metric.cache_creation_5m_tokens + metric.cache_creation_1h_tokens
                    <= metric.cache_creation_tokens,
                "turn {} classifies more writes than it holds: {metric:?}",
                metric.turn_number
            );
        }
    }

    /// Ported from `rsid::session::monitor::result_output_tests` (#7763):
    /// a resume, a repeated result and a result-only run each count every output token once.
    #[test]
    fn result_output_counts_once_across_resume_repeat_and_result_only_runs_7763() {
        let session_id = Uuid::new_v4();
        let mut metrics = Vec::new();

        let mut launch = Process::new();
        launch.stream(session_id, &mut metrics, &assistant_block("msg_a", 0, 4));
        let amend = launch.result(session_id, &mut metrics, &invocation_result(500, 0));
        assert!(matches!(
            amend,
            Some(ResultTurnMetric::Amend { turn_number: 1, shortfall })
                if shortfall.output == 496
        ));
        assert!(
            launch
                .result(session_id, &mut metrics, &invocation_result(500, 0))
                .is_none(),
            "a repeated result is the same running total"
        );

        let mut resume = Process::new();
        resume.stream(session_id, &mut metrics, &assistant_block("msg_a", 0, 1));
        resume.result(session_id, &mut metrics, &invocation_result(300, 40));
        let outputs: Vec<u64> = metrics.iter().map(|m| m.output_tokens).collect();
        assert_eq!(
            outputs,
            [500, 300],
            "the resume's row 1 is amended, not the launch's"
        );
        assert_eq!(metrics[1].thinking_tokens, 40);

        let mut result_only = Process::new();
        let inserted = result_only.result(session_id, &mut metrics, &invocation_result(700, 0));
        let row = match inserted {
            Some(ResultTurnMetric::Insert(row)) => row,
            other => {
                panic!(
                    "a run whose stream reported no usage takes its row from the result: {other:?}"
                )
            }
        };
        assert_eq!(
            (row.turn_number, row.output_tokens, row.cache_read_tokens),
            (1, 700, 3_000)
        );
        assert_eq!(
            metrics.iter().map(|m| m.output_tokens).sum::<u64>(),
            500 + 300 + 700
        );
    }

    /// Ported from `rsid::session::monitor::result_output_tests` (#7763):
    /// a run whose stream carried no split takes the result's split and total;
    /// a repeated result adds nothing.
    #[test]
    fn result_cache_writes_by_ttl_count_once_per_process_7763() {
        let mut session = rsid_store::test_support::make_test_session();
        session.total_cache_creation_tokens = Some(18_178);
        session.cache_creation_1h_tokens = Some(18_178);
        let mut result_only = PromptTotals::default();
        for _ in 0..2 {
            let shortfall = result_only.reconcile_cache_writes(ReportedCacheWrites {
                total: Some(7_411),
                five_minute: Some(0),
                one_hour: Some(7_411),
            });
            add_result_cache_writes(&mut session, shortfall);
        }
        assert_eq!(
            (
                session.total_cache_creation_tokens,
                session.cache_creation_5m_tokens,
                session.cache_creation_1h_tokens
            ),
            (Some(18_178 + 7_411), Some(0), Some(18_178 + 7_411))
        );

        let shortfall = PromptTotals::default().reconcile_cache_writes(ReportedCacheWrites {
            total: Some(500),
            five_minute: None,
            one_hour: None,
        });
        add_result_cache_writes(&mut session, shortfall);
        assert_eq!(
            (
                session.total_cache_creation_tokens,
                session.cache_creation_5m_tokens,
                session.cache_creation_1h_tokens
            ),
            (Some(18_178 + 7_411 + 500), Some(0), Some(18_178 + 7_411)),
            "an undivided result adds to the total and leaves the split as it was"
        );
    }

    /// Ported from `rsid::session::monitor::result_output_tests` (#7763):
    /// two result-only launches, one split and one undivided, give turn rows
    /// that sum to the session's writes.
    #[test]
    fn result_only_launches_keep_turn_rows_and_session_cache_writes_aligned_7763() {
        let mut session = rsid_store::test_support::make_test_session();
        let mut metrics = Vec::new();
        for result in [
            invocation_result_by_ttl(300, 0, 7_411),
            invocation_result(700, 0),
        ] {
            let (_, writes) = Process::new().result_into(session.id, &mut metrics, &result);
            add_result_cache_writes(&mut session, writes);
        }
        let rows: Vec<(u64, u64, u64)> = metrics
            .iter()
            .map(|m| {
                (
                    m.cache_creation_tokens,
                    m.cache_creation_5m_tokens,
                    m.cache_creation_1h_tokens,
                )
            })
            .collect();
        assert_eq!(rows, [(7_411, 0, 7_411), (200, 0, 0)]);
        assert_split_within_total(&metrics);
        assert_eq!(
            (
                session.total_cache_creation_tokens,
                session.cache_creation_5m_tokens,
                session.cache_creation_1h_tokens
            ),
            (Some(7_611), Some(0), Some(7_411))
        );
    }
}
