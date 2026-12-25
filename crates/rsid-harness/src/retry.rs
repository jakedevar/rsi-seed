//! Per-invocation bounded retry delay; each attempt is admitted separately.
//!
//! A request that fails before any output (HTTP 429/503/5xx, a refused or reset
//! connection, a stream that dies before its first chunk) is retried inside a
//! time budget: the backoff doubles from 125 ms to [`MAX_BACKOFF`] and the waits
//! stop adding up once [`REQUEST_RETRY_BUDGET`] is spent. A stream that fails
//! after output was already forwarded is retried at most [`MAX_STREAM_RETRIES`]
//! times inside its own summed [`STREAM_RETRY_BUDGET`] (#6250), and its partial
//! output is discarded by the caller. A server
//! `Retry-After` is honoured in full up to [`MAX_RETRY_AFTER`]; a longer one is
//! not waited out, so the failure surfaces instead of retrying early (#3163).
//!
//! A server-side outage (HTTP 5xx, an overloaded or cut stream) that outlasts
//! those per-request budgets does not end the turn: the loop then backs off for
//! a bounded [`OUTAGE_WINDOW`] with jitter and resumes the same step, each wait
//! recorded by the caller (#6333). Auth, 4xx and policy errors never enter it.
//! The window opens only after the step already admitted an in-turn retry
//! (#6345): the first failure of a step always takes a per-request retry, so a
//! retry row (`retry_of` the failed request) exists before any outage wait and
//! the #6152 review hold sees the waiting turn as live.

use crate::errors::{ProviderError, ProviderErrorClass};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// Total backoff time a pre-output request failure may spend on retries.
pub const REQUEST_RETRY_BUDGET: Duration = Duration::from_secs(120);
/// Ceiling of one backoff step.
pub const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// Longest `Retry-After` the loop waits out; a longer hint ends the retries.
pub const MAX_RETRY_AFTER: Duration = Duration::from_secs(300);
/// Retries of a stream that failed after output had been forwarded.
pub const MAX_STREAM_RETRIES: u32 = 5;
/// Total backoff time the retries of a stream that failed after output may
/// spend (#6250); before it they were bounded by count only, so five
/// `Retry-After` waits could hold the turn for ~25 min. As with
/// [`REQUEST_RETRY_BUDGET`], a hint is honoured in full, so the phase waits at
/// most this budget plus one [`MAX_RETRY_AFTER`]; a server-side error then
/// moves on to the bounded outage window.
pub const STREAM_RETRY_BUDGET: Duration = Duration::from_secs(120);
/// Total time a server-side outage may keep a turn waiting, after the
/// per-request budgets above are spent (#6333). Bounds a dead provider.
pub const OUTAGE_WINDOW: Duration = Duration::from_secs(3 * 60);
/// Floor of the first outage wait; the wait doubles to [`OUTAGE_MAX_WAIT`].
const OUTAGE_BASE_WAIT: Duration = Duration::from_secs(20);
/// Ceiling of one outage wait.
pub const OUTAGE_MAX_WAIT: Duration = Duration::from_secs(60);
/// Safety bound on pre-output retries, independent of the time budget.
const MAX_REQUEST_RETRIES: u32 = 32;
const BASE_BACKOFF_MS: u64 = 125;

/// The reason prefix of a retry the daemon's per-run retry budget refused
/// (#6225): the session-level bound behind this per-request one.
pub const RUN_RETRY_BUDGET_REFUSAL: &str = "harness run retry budget exceeded";

/// The fixed-text system message that names the limit refusing a retry's
/// admission (#6225). `reason` is the admission refusal; it stays in the
/// daemon log, and the transcript carries only this fixed vocabulary.
/// `unpriced` is true when the session's model has no known price.
#[must_use]
pub fn admission_refusal_message(reason: &str, unpriced: bool) -> &'static str {
    // Store admission hands its reason over as `DaemonError` text
    // (`Policy denied: <reason>`), a refused budget as `budget policy denied
    // admission: <limit>`; a guard's own refusal comes bare.
    let mut reason = reason;
    for wrapper in ["Policy denied: ", "budget policy denied admission: "] {
        reason = reason.strip_prefix(wrapper).unwrap_or(reason);
    }
    if reason.starts_with(RUN_RETRY_BUDGET_REFUSAL) {
        "[harness] retry refused: Harness run retry budget spent"
    } else if reason.starts_with("model retry budget exceeded") {
        "[harness] retry refused: model admission retry budget spent"
    } else if reason.starts_with("openrouter_spend_") {
        "[harness] retry refused: OpenRouter spend cap"
    } else if reason.starts_with("bench_task_") {
        "[harness] retry refused: bench task cost cap"
    } else if reason.starts_with("model budget exceeded") {
        "[harness] retry refused: model admission budget exceeded"
    } else if unpriced {
        "[harness] retry refused: model unpriced"
    } else {
        "[harness] retry refused: model admission policy denied another attempt"
    }
}

/// Backoff of retry number `retries_done` (0-based): doubling with jitter.
fn backoff(retries_done: u32) -> Duration {
    let floor = Duration::from_millis(BASE_BACKOFF_MS.saturating_mul(1u64 << retries_done.min(9)))
        .min(MAX_BACKOFF);
    let jitter_ms = u64::from(rand::random::<u16>())
        % u64::try_from(floor.as_millis())
            .unwrap_or(u64::MAX)
            .saturating_add(1);
    (floor + Duration::from_millis(jitter_ms)).min(MAX_BACKOFF)
}

/// Backoff of outage wait number `outage_done` (0-based): doubling from
/// [`OUTAGE_BASE_WAIT`] to [`OUTAGE_MAX_WAIT`], plus up to half again of jitter.
fn outage_backoff(outage_done: u32) -> Duration {
    let floor = OUTAGE_BASE_WAIT
        .saturating_mul(1u32 << outage_done.min(5))
        .min(OUTAGE_MAX_WAIT);
    let jitter_ms = u64::from(rand::random::<u16>())
        % u64::try_from(floor.as_millis() / 2)
            .unwrap_or(u64::MAX)
            .saturating_add(1);
    (floor + Duration::from_millis(jitter_ms)).min(OUTAGE_MAX_WAIT)
}

/// What one model step has spent on retries so far.
#[derive(Debug, Clone, Default)]
pub struct RetryBudget {
    request_retries: u32,
    stream_retries: u32,
    outage_retries: u32,
    waited: Duration,
    /// Backoff spent on mid-stream retries, bounded by [`STREAM_RETRY_BUDGET`].
    stream_waited: Duration,
    outage_waited: Duration,
}

impl RetryBudget {
    /// Retries taken so far; each one is a separately admitted invocation.
    pub fn attempts(&self) -> u32 {
        self.request_retries + self.stream_retries + self.outage_retries
    }

    /// Time the step has spent waiting out a provider outage.
    pub fn outage_waited(&self) -> Duration {
        self.outage_waited
    }

    /// How long to wait before retrying a server-side outage that the
    /// per-request budgets of [`Self::next_delay`] no longer retry, or `None`
    /// when `error` is not server-side (rate limits, auth, 4xx and policy
    /// errors keep ending the turn), its `Retry-After` is out of bounds or
    /// [`OUTAGE_WINDOW`] is spent. The wait never overruns the window.
    ///
    /// #6345: `None` too while the step has taken no per-request retry. The
    /// outage wait is taken before its retry is admitted, so it holds no
    /// running model-call row; the #6152 review hold keeps the waiting turn
    /// live only through the in-turn retry the step already admitted
    /// (`retry_of` the failed request). A fresh step always retries per
    /// request first ([`Self::next_delay`]), so this never ends a turn early;
    /// it makes "no outage wait without an admitted retry" hold by
    /// construction.
    pub fn outage_delay(&self, error: &ProviderError) -> Option<Duration> {
        if self.request_retries + self.stream_retries == 0 {
            return None;
        }
        if !matches!(
            error.class,
            ProviderErrorClass::Transient | ProviderErrorClass::Overloaded
        ) {
            return None;
        }
        let hinted = Duration::from_millis(error.retry_after_ms.unwrap_or(0));
        if hinted > MAX_RETRY_AFTER || self.outage_waited >= OUTAGE_WINDOW {
            return None;
        }
        let remaining = OUTAGE_WINDOW - self.outage_waited;
        Some(
            hinted
                .max(outage_backoff(self.outage_retries))
                .min(remaining),
        )
    }

    /// Record an outage wait of `delay` the caller is about to take.
    pub fn record_outage(&mut self, delay: Duration) {
        self.outage_retries += 1;
        self.outage_waited += delay;
    }

    /// How long to wait before retrying `error`, or `None` when the budget is
    /// spent, the error is not retryable or its `Retry-After` is out of bounds.
    /// `mid_stream` is true when output was already forwarded.
    pub fn next_delay(&self, error: &ProviderError, mid_stream: bool) -> Option<Duration> {
        if !error.retryable() {
            return None;
        }
        let hinted = Duration::from_millis(error.retry_after_ms.unwrap_or(0));
        if hinted > MAX_RETRY_AFTER {
            return None;
        }
        if mid_stream {
            // #6250: a summed time budget, like the pre-output one. A server
            // `Retry-After` is still honoured in full, so the last wait may
            // pass the budget by at most one hint (`MAX_RETRY_AFTER`).
            if self.stream_retries >= MAX_STREAM_RETRIES
                || self.stream_waited >= STREAM_RETRY_BUDGET
            {
                return None;
            }
            let remaining = STREAM_RETRY_BUDGET - self.stream_waited;
            return Some(hinted.max(backoff(self.stream_retries).min(remaining)));
        }
        if self.request_retries >= MAX_REQUEST_RETRIES || self.waited >= REQUEST_RETRY_BUDGET {
            return None;
        }
        let remaining = REQUEST_RETRY_BUDGET - self.waited;
        Some(hinted.max(backoff(self.request_retries).min(remaining)))
    }

    /// The fixed-text system message naming the bound that stops a retryable
    /// `error` from being retried (#6225); `None` when `error` is not
    /// retryable or [`Self::next_delay`] would retry it.
    pub fn spent_message(&self, error: &ProviderError, mid_stream: bool) -> Option<&'static str> {
        if !error.retryable() || self.next_delay(error, mid_stream).is_some() {
            return None;
        }
        if Duration::from_millis(error.retry_after_ms.unwrap_or(0)) > MAX_RETRY_AFTER {
            return Some("[harness] retry refused: Retry-After beyond the 300 s bound");
        }
        if self.outage_retries > 0 {
            return Some("[harness] retry refused: provider outage window spent");
        }
        Some(if mid_stream {
            "[harness] retry refused: stream retry budget spent"
        } else {
            "[harness] retry refused: request retry budget spent"
        })
    }

    /// Record a retry whose `delay` the caller is about to wait.
    pub fn record(&mut self, delay: Duration, mid_stream: bool) {
        if mid_stream {
            self.stream_retries += 1;
            self.stream_waited += delay;
        } else {
            self.request_retries += 1;
            self.waited += delay;
        }
    }
}

/// What identifies the request a step keeps failing on (#6333): sizes and
/// content digests only, never content, so the same failing request can be
/// matched across sessions without copying provider-bound text into a log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestFingerprint {
    pub messages: usize,
    pub bytes: usize,
    pub digest: String,
    pub first_user_bytes: usize,
    pub first_user_digest: String,
}

/// 64-bit FNV-1a, hex: stable across processes, so two launches of the same
/// prompt show the same digest. Not a security hash.
fn fnv1a64_hex(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// Fingerprint the messages of the request that keeps failing.
pub fn request_fingerprint(messages: &[crate::types::ChatMessage]) -> RequestFingerprint {
    let whole = serde_json::to_vec(messages).unwrap_or_default();
    let first = messages
        .iter()
        .find(|message| message.role == crate::types::MessageRole::User)
        .map(|message| message.content.as_bytes())
        .unwrap_or_default();
    RequestFingerprint {
        messages: messages.len(),
        bytes: whole.len(),
        digest: fnv1a64_hex(&whole),
        first_user_bytes: first.len(),
        first_user_digest: fnv1a64_hex(first),
    }
}

/// Sleep for `delay`; `false` when `cancel` fired first.
pub async fn wait(delay: Duration, cancel: &CancellationToken) -> bool {
    tokio::select! { biased; () = cancel.cancelled() => false, () = tokio::time::sleep(delay) => true }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::errors::{DetailCode, ProviderErrorClass};

    fn error(class: ProviderErrorClass, retry_after_ms: Option<u64>) -> ProviderError {
        ProviderError {
            class,
            http_status: Some(429),
            retry_after_ms,
            detail_code: DetailCode::RateLimited,
            error_type: None,
            safe_phrase: None,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn waiting_honours_cancellation() {
        let cancel = CancellationToken::new();
        let task = tokio::spawn({
            let cancel = cancel.clone();
            async move { wait(Duration::from_secs(2), &cancel).await }
        });
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_millis(1999)).await;
        assert!(!task.is_finished());
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(task.await.unwrap());
        let task = tokio::spawn({
            let cancel = cancel.clone();
            async move { wait(Duration::from_secs(2), &cancel).await }
        });
        tokio::task::yield_now().await;
        cancel.cancel();
        assert!(!task.await.unwrap());
    }

    #[test]
    fn a_non_retryable_error_never_retries() {
        let budget = RetryBudget::default();
        let auth = error(ProviderErrorClass::Auth, None);
        assert!(budget.next_delay(&auth, false).is_none());
        assert!(budget.next_delay(&auth, true).is_none());
    }

    #[test]
    fn request_retries_are_sized_by_time_and_back_off_to_the_ceiling() {
        let mut budget = RetryBudget::default();
        let overloaded = error(ProviderErrorClass::Overloaded, None);
        let mut retries = 0;
        while let Some(delay) = budget.next_delay(&overloaded, false) {
            assert!(delay <= MAX_BACKOFF, "{delay:?}");
            budget.record(delay, false);
            retries += 1;
        }
        // Far more than the old four retries, and bounded by the time budget.
        assert!(retries > 4, "{retries}");
        assert!(budget.waited >= REQUEST_RETRY_BUDGET, "{:?}", budget.waited);
        assert!(budget.waited <= REQUEST_RETRY_BUDGET + MAX_BACKOFF);
    }

    #[test]
    fn a_long_retry_after_is_waited_in_full_up_to_its_bound() {
        let budget = RetryBudget::default();
        let hinted = error(ProviderErrorClass::RateLimited, Some(90_000));
        assert_eq!(
            budget.next_delay(&hinted, false),
            Some(Duration::from_secs(90))
        );
        let at_bound = error(
            ProviderErrorClass::RateLimited,
            Some(u64::try_from(MAX_RETRY_AFTER.as_millis()).unwrap()),
        );
        assert_eq!(budget.next_delay(&at_bound, false), Some(MAX_RETRY_AFTER));
        let beyond = error(
            ProviderErrorClass::RateLimited,
            Some(u64::try_from(MAX_RETRY_AFTER.as_millis()).unwrap() + 1),
        );
        assert!(budget.next_delay(&beyond, false).is_none());
    }

    #[test]
    fn a_spent_budget_names_the_bound_that_stopped_the_retry() {
        let overloaded = error(ProviderErrorClass::Overloaded, None);
        let mut budget = RetryBudget::default();
        assert_eq!(budget.spent_message(&overloaded, false), None);
        while let Some(delay) = budget.next_delay(&overloaded, false) {
            budget.record(delay, false);
        }
        assert_eq!(
            budget.spent_message(&overloaded, false),
            Some("[harness] retry refused: request retry budget spent")
        );
        let dropped = ProviderError::transient(DetailCode::StreamDisconnected);
        let mut budget = RetryBudget::default();
        for _ in 0..MAX_STREAM_RETRIES {
            let delay = budget.next_delay(&dropped, true).expect("stream retry");
            budget.record(delay, true);
        }
        assert_eq!(
            budget.spent_message(&dropped, true),
            Some("[harness] retry refused: stream retry budget spent")
        );
        let beyond = error(
            ProviderErrorClass::RateLimited,
            Some(u64::try_from(MAX_RETRY_AFTER.as_millis()).unwrap() + 1),
        );
        assert_eq!(
            RetryBudget::default().spent_message(&beyond, false),
            Some("[harness] retry refused: Retry-After beyond the 300 s bound")
        );
        let auth = error(ProviderErrorClass::Auth, None);
        assert_eq!(RetryBudget::default().spent_message(&auth, false), None);
    }

    #[test]
    fn an_admission_refusal_is_named_by_its_limit() {
        let cases = [
            (
                format!("{RUN_RETRY_BUDGET_REFUSAL}: retries 513 > 512"),
                "[harness] retry refused: Harness run retry budget spent",
            ),
            (
                "model retry budget exceeded: scope retry/x retries 1 > 0".to_string(),
                "[harness] retry refused: model admission retry budget spent",
            ),
            (
                "openrouter_spend_cap_reached: the line".to_string(),
                "[harness] retry refused: OpenRouter spend cap",
            ),
            (
                "bench_task_budget_exhausted: cap".to_string(),
                "[harness] retry refused: bench task cost cap",
            ),
            (
                "model budget exceeded: scope tree/x call count 9 > 8".to_string(),
                "[harness] retry refused: model admission budget exceeded",
            ),
            (
                "something else".to_string(),
                "[harness] retry refused: model admission policy denied another attempt",
            ),
        ];
        for (reason, message) in cases {
            assert_eq!(
                admission_refusal_message(&reason, false),
                message,
                "{reason}"
            );
        }
        // Admission's reason arrives as `DaemonError` text.
        assert_eq!(
            admission_refusal_message(
                "budget policy denied admission: model retry budget exceeded: scope retry/x retries 2 > 1",
                true
            ),
            "[harness] retry refused: model admission retry budget spent"
        );
        assert_eq!(
            admission_refusal_message(
                "Policy denied: model retry budget exceeded: scope retry/x retries 2 > 1",
                true
            ),
            "[harness] retry refused: model admission retry budget spent"
        );
        // A named limit wins over the unpriced wording; an unnamed one does not.
        assert_eq!(
            admission_refusal_message("model retry budget exceeded: x", true),
            "[harness] retry refused: model admission retry budget spent"
        );
        assert_eq!(
            admission_refusal_message("something else", true),
            "[harness] retry refused: model unpriced"
        );
    }

    #[test]
    fn the_outage_window_is_bounded_and_only_for_server_side_errors() {
        let server = error(ProviderErrorClass::Transient, None);
        let mut budget = RetryBudget::default();
        while let Some(delay) = budget.next_delay(&server, false) {
            budget.record(delay, false);
        }
        let mut waits = 0;
        while let Some(delay) = budget.outage_delay(&server) {
            assert!(delay <= OUTAGE_MAX_WAIT, "{delay:?}");
            budget.record_outage(delay);
            waits += 1;
            assert!(waits < 64, "the window must end the waits");
        }
        assert_eq!(budget.outage_waited(), OUTAGE_WINDOW);
        assert_eq!(budget.outage_retries, waits);
        assert!(
            budget
                .spent_message(&server, false)
                .is_some_and(|m| m.contains("outage window"))
        );
        // A step that already retried (so the class, not the #6345 guard,
        // decides): only server-side errors enter the window.
        let mut retried = RetryBudget::default();
        retried.record(Duration::from_millis(125), false);
        assert!(retried.outage_delay(&server).is_some());
        for class in [
            ProviderErrorClass::RateLimited,
            ProviderErrorClass::Auth,
            ProviderErrorClass::BadRequest,
            ProviderErrorClass::CreditExhausted,
            ProviderErrorClass::ContextTooLong,
        ] {
            assert!(
                retried.outage_delay(&error(class, None)).is_none(),
                "{class:?}"
            );
        }
        let beyond = error(
            ProviderErrorClass::Transient,
            Some(u64::try_from(MAX_RETRY_AFTER.as_millis()).unwrap() + 1),
        );
        assert!(retried.outage_delay(&beyond).is_none());
    }

    /// #6345: the outage wait holds no model-call row, so the review hold sees
    /// a waiting turn as live only through an in-turn retry the step already
    /// admitted. A step that has not retried never opens the window, and every
    /// error the window would carry takes a per-request retry first, so the
    /// window is never reached without that admitted retry.
    #[test]
    fn the_outage_window_opens_only_after_an_admitted_in_turn_retry_6345() {
        let fresh = RetryBudget::default();
        for (class, hint) in [
            (ProviderErrorClass::Transient, None),
            (ProviderErrorClass::Overloaded, None),
            (ProviderErrorClass::Transient, Some(60_000)),
            (
                ProviderErrorClass::Overloaded,
                Some(u64::try_from(MAX_RETRY_AFTER.as_millis()).unwrap()),
            ),
        ] {
            let error = error(class, hint);
            assert!(fresh.outage_delay(&error).is_none(), "{class:?} {hint:?}");
            for mid_stream in [false, true] {
                let delay = fresh.next_delay(&error, mid_stream).unwrap_or_else(|| {
                    panic!("a fresh step retries {class:?} {hint:?} ({mid_stream}) first")
                });
                let mut once = RetryBudget::default();
                once.record(delay, mid_stream);
                assert!(once.outage_delay(&error).is_some(), "{class:?} {hint:?}");
            }
        }
    }

    /// #6250: a stream that keeps failing after output can no longer hold its
    /// turn (and the review hold) for five full `Retry-After` waits (~25 min):
    /// its retries share one summed time budget, passed by at most one hint.
    #[test]
    fn stream_retries_share_a_summed_time_budget_6250() {
        let hinted = |ms: u64| error(ProviderErrorClass::Overloaded, Some(ms));
        let mut budget = RetryBudget::default();
        let mut retries = 0;
        while let Some(delay) = budget.next_delay(&hinted(50_000), true) {
            budget.record(delay, true);
            retries += 1;
        }
        assert_eq!(retries, 3, "50 s waits stop once 120 s are spent");
        assert_eq!(budget.stream_waited, Duration::from_secs(150));
        assert_eq!(
            budget.spent_message(&hinted(50_000), true),
            Some("[harness] retry refused: stream retry budget spent")
        );
        // The worst case: the longest hint on every failure is waited once.
        let max_hint = u64::try_from(MAX_RETRY_AFTER.as_millis()).unwrap();
        for hint in [0, 1_000, 30_000, 119_000, 120_000, max_hint] {
            let mut budget = RetryBudget::default();
            while let Some(delay) = budget.next_delay(&hinted(hint), true) {
                budget.record(delay, true);
            }
            assert!(
                budget.stream_waited <= STREAM_RETRY_BUDGET + MAX_RETRY_AFTER,
                "{hint}: {:?}",
                budget.stream_waited
            );
            assert!(budget.stream_retries <= MAX_STREAM_RETRIES);
            if hint == max_hint {
                assert_eq!(budget.stream_retries, 1, "one 300 s hint spends the budget");
            }
        }
        // The pre-output budget is separate and untouched by stream waits.
        assert_eq!(budget.waited, Duration::ZERO);
        assert!(budget.next_delay(&hinted(1_000), false).is_some());
    }

    #[test]
    fn a_request_fingerprint_is_stable_sized_and_carries_no_content() {
        use crate::types::ChatMessage;
        let messages = vec![
            ChatMessage::system("system prompt"),
            ChatMessage::user("the review brief"),
        ];
        let first = request_fingerprint(&messages);
        assert_eq!(first, request_fingerprint(&messages.clone()));
        assert_eq!(first.messages, 2);
        assert_eq!(first.first_user_bytes, "the review brief".len());
        assert_eq!(first.digest.len(), 16);
        assert!(!first.digest.contains("review"));
        let changed = vec![
            ChatMessage::system("system prompt"),
            ChatMessage::user("another brief"),
        ];
        let other = request_fingerprint(&changed);
        assert_ne!(first.digest, other.digest);
        assert_ne!(first.first_user_digest, other.first_user_digest);
    }

    #[test]
    fn stream_retries_are_bounded_by_count_without_hints() {
        let mut budget = RetryBudget::default();
        let dropped = ProviderError::transient(DetailCode::StreamDisconnected);
        for _ in 0..MAX_STREAM_RETRIES {
            let delay = budget.next_delay(&dropped, true).expect("stream retry");
            budget.record(delay, true);
        }
        assert!(budget.next_delay(&dropped, true).is_none());
        assert_eq!(budget.attempts(), MAX_STREAM_RETRIES);
        // The request budget is separate: a pre-output failure still retries.
        assert!(budget.next_delay(&dropped, false).is_some());
    }
}
