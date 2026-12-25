//! Provider usage-limit exhaustion (#572): the provider's own retry-after, a
//! bounded backoff floor, and the typed hold refusal that keeps automated
//! dispatch (scheduled wakes, mail delivery, continuations) from re-attempting
//! an exhausted account in a loop.
//!
//! Everything here is pure. The hold itself is derived from rows the daemon
//! already writes (see `store::provider_exhaustion`), so it survives a restart
//! and needs no schema change.

use chrono::{DateTime, Duration, NaiveDate, NaiveTime, Utc};
use rsi_common::model_utils::ModelFamily;

use crate::error::DaemonError;

pub mod persistence;

/// Stable code carried by the typed refusal of an automated dispatch while the
/// provider account is exhausted.
pub const PROVIDER_USAGE_LIMIT_HOLD_CODE: &str = "provider_usage_limit_hold";

const HOLD_UNTIL_MARKER: &str = "until=";
/// Phrase the Codex CLI puts in front of its machine-readable retry time.
const RETRY_AFTER_MARKER: &str = "try again at ";
/// Only the head of the provider text is scanned for the marker.
const MAX_SCANNED_CHARS: usize = 2_000;
/// A retry-after further out than this is treated as unparseable garbage.
const MAX_RETRY_AFTER: Duration = Duration::days(40);
/// First backoff after a usage-limit failure when no retry-after was given.
const BACKOFF_BASE: Duration = Duration::minutes(5);
/// Hard ceiling on the backoff floor.
const BACKOFF_CAP: Duration = Duration::hours(6);
/// Doubling steps before the cap applies.
const BACKOFF_MAX_DOUBLINGS: u32 = 7;

/// Parse the provider-reported retry-after from a usage-limit message such as
/// `... or try again at Sep 7th, 2026 1:05 PM.` The provider prints no zone, so
/// the time is read as UTC. Unknown formats yield `None`; this never panics.
pub fn parse_codex_retry_after(message: &str) -> Option<DateTime<Utc>> {
    let head: String = message.chars().take(MAX_SCANNED_CHARS).collect();
    let lower = head.to_ascii_lowercase();
    let start = lower.rfind(RETRY_AFTER_MARKER)? + RETRY_AFTER_MARKER.len();
    // `to_ascii_lowercase` preserves byte offsets, so `start` indexes `head`.
    let rest = head.get(start..)?;
    let mut tokens = rest.split_whitespace();
    let month = month_number(tokens.next()?)?;
    let day = day_number(tokens.next()?)?;
    let year: i32 = tokens
        .next()?
        .trim_matches(|c: char| !c.is_ascii_digit())
        .parse()
        .ok()
        .filter(|year| (2000..=2200).contains(year))?;
    let (hour, minute) = clock(tokens.next()?)?;
    let meridiem = tokens
        .next()?
        .trim_matches(|c: char| !c.is_ascii_alphabetic())
        .to_ascii_lowercase();
    let hour24 = match (hour, meridiem.as_str()) {
        (1..=11, "am") => hour,
        (12, "am") => 0,
        (12, "pm") => 12,
        (1..=11, "pm") => hour + 12,
        _ => return None,
    };
    let date = NaiveDate::from_ymd_opt(year, month, day)?;
    let time = NaiveTime::from_hms_opt(hour24, minute, 0)?;
    Some(date.and_time(time).and_utc())
}

fn month_number(token: &str) -> Option<u32> {
    let letters: String = token
        .trim_matches(|c: char| !c.is_ascii_alphabetic())
        .to_ascii_lowercase();
    const MONTHS: [&str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    if letters.len() < 3 {
        return None;
    }
    MONTHS
        .iter()
        .position(|abbrev| letters.starts_with(abbrev))
        .map(|index| index as u32 + 1)
}

fn day_number(token: &str) -> Option<u32> {
    let digits: String = token
        .trim_matches(|c: char| !c.is_ascii_alphanumeric())
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    let suffix = token
        .trim_matches(|c: char| !c.is_ascii_alphanumeric())
        .get(digits.len()..)?
        .to_ascii_lowercase();
    if !matches!(suffix.as_str(), "" | "st" | "nd" | "rd" | "th") {
        return None;
    }
    digits.parse().ok().filter(|day| (1..=31).contains(day))
}

fn clock(token: &str) -> Option<(u32, u32)> {
    let (hour, minute) = token
        .trim_matches(|c: char| !c.is_ascii_digit() && c != ':')
        .split_once(':')?;
    Some((
        hour.parse().ok().filter(|hour| (1..=12).contains(hour))?,
        minute.parse().ok().filter(|minute| *minute < 60)?,
    ))
}

/// The backoff floor after `attempts` consecutive usage-limit failures
/// (`attempts` of 0 or 1 is the first failure): 5 min doubling to a 6 h cap.
pub fn exhaustion_backoff(attempts: u32) -> Duration {
    let doublings = attempts.saturating_sub(1).min(BACKOFF_MAX_DOUBLINGS);
    (BACKOFF_BASE * (1 << doublings)).min(BACKOFF_CAP)
}

/// The reset epoch of the older Claude refusal `Claude AI usage limit
/// reached|1794834000` (#6860). The current form (`resets Nov 16, 5am
/// (America/Los_Angeles)`) names a zone this crate cannot resolve; its reset
/// arrives as the rejected `rate_limit_event`'s `resetsAt` instead.
pub fn parse_claude_reset_epoch(message: &str) -> Option<DateTime<Utc>> {
    let head: String = message.chars().take(MAX_SCANNED_CHARS).collect();
    let lower = head.to_ascii_lowercase();
    let marker = "usage limit reached|";
    let start = lower.find(marker)? + marker.len();
    let digits: String = head
        .get(start..)?
        .chars()
        .take_while(char::is_ascii_digit)
        .take(12)
        .collect();
    DateTime::from_timestamp(digits.parse().ok()?, 0)
}

/// Whether one Claude stream event says the account refused the turn for its
/// usage limit (#6860): the CLI's synthetic assistant message carries
/// `error:"rate_limit"`, and a `rate_limit_event` reports `status:"rejected"`.
/// Either types the turn's error result as `provider_usage_limit`.
pub fn claude_usage_limit_signal(event_type: &str, data: &serde_json::Value) -> bool {
    match event_type {
        "assistant" => data.get("error").and_then(serde_json::Value::as_str) == Some("rate_limit"),
        "rate_limit_event" => {
            data.pointer("/rate_limit_info/status")
                .and_then(serde_json::Value::as_str)
                == Some("rejected")
        }
        _ => false,
    }
}

pub const CLAUDE_INCLUDED_OVERAGE_WINDOW: &str = "seven_day_overage_included";

pub fn claude_usage_model_family(model: &str) -> Option<ModelFamily> {
    let model = model.trim().to_ascii_lowercase();
    let model = model.strip_prefix("claude-").unwrap_or(&model);
    let end = model.find(['-', ' ', '[']).unwrap_or(model.len());
    let family = claude_family_name(&model[..end])?;
    let suffix = model[end..].trim_start_matches(['-', ' ']);
    (suffix.is_empty()
        || suffix.starts_with('[')
        || suffix.starts_with(|c: char| c.is_ascii_digit()))
    .then_some(family)
}

fn claude_family_name(name: &str) -> Option<ModelFamily> {
    match name {
        "fable" => Some(ModelFamily::Fable),
        "opus" => Some(ModelFamily::Opus),
        "sonnet" => Some(ModelFamily::Sonnet),
        "haiku" => Some(ModelFamily::Haiku),
        _ => None,
    }
}

pub fn claude_usage_refusal_family(text: &str) -> Option<ModelFamily> {
    let text = text.trim().to_ascii_lowercase().replace('’', "'");
    let (model, _) = text
        .strip_prefix("you've hit your ")?
        .split_once(" limit")?;
    claude_usage_model_family(model)
}

pub fn claude_stream_refusal_family(
    event_type: &str,
    data: &serde_json::Value,
) -> Option<ModelFamily> {
    match event_type {
        "assistant" if claude_usage_limit_signal(event_type, data) => data
            .pointer("/message/content")?
            .as_array()?
            .iter()
            .filter_map(|part| part.get("text")?.as_str())
            .find_map(claude_usage_refusal_family),
        "result" if data.get("is_error").and_then(serde_json::Value::as_bool) == Some(true) => {
            claude_usage_refusal_family(data.get("result")?.as_str()?)
        }
        _ => None,
    }
}

pub fn claude_usage_window_family(key: &str) -> Option<ModelFamily> {
    let key = key.to_ascii_lowercase();
    let mut families = key
        .split(['_', '-', '.', ' '])
        .filter_map(claude_family_name);
    let family = families.next()?;
    families.all(|other| other == family).then_some(family)
}

pub fn scoped_claude_overage_key(family: ModelFamily) -> String {
    format!("{CLAUDE_INCLUDED_OVERAGE_WINDOW}_{}", family.as_str())
}

fn scope_claude_overage_window(key: &str, info: &serde_json::Value) -> Option<String> {
    (key == CLAUDE_INCLUDED_OVERAGE_WINDOW).then_some(())?;
    let model = info
        .get("modelFamily")
        .and_then(serde_json::Value::as_str)
        .or_else(|| info.get("model").and_then(serde_json::Value::as_str))?;
    let family = claude_usage_model_family(model)?;
    Some(scoped_claude_overage_key(family))
}

/// Parse a Claude `rate_limit_event` into an account-level snapshot (V99,
/// P1-B; moved from the session monitor for #6860). `None` for any other event
/// and for one that carries no window.
///
/// The `unifiedWindows` object is ITERATED, never matched against a hardcoded
/// pair of keys: a provider adding a window has it captured. `resetsAt` is unix
/// epoch seconds and is carried verbatim. A rejected event without
/// `unifiedWindows` (`status:"rejected"`, `rateLimitType`, `resetsAt`) records
/// its own window as exhausted (utilization 1.0), so the #3066 plan-window hold
/// engages until the reset; with no `resetsAt` the window keeps `None` and
/// holds only for `RESET_LESS_WINDOW_HOLD` from `observed_at` (#6881).
pub fn rate_limit_snapshot(
    provider: rsi_common::types::SessionProvider,
    event_type: &str,
    data: &serde_json::Value,
) -> Option<rsi_common::rpc::ProviderRateLimitSnapshot> {
    use rsi_common::rpc::ProviderRateLimitWindow;
    if event_type != "rate_limit_event" {
        return None;
    }
    let info = data.get("rate_limit_info")?;
    let text = |key: &str| info.get(key).and_then(|v| v.as_str()).map(String::from);
    let rate_limit_type = text("rateLimitType");
    let mut windows: Vec<ProviderRateLimitWindow> = info
        .get("unifiedWindows")
        .and_then(|v| v.as_object())
        .map(|windows| {
            windows
                .iter()
                .filter_map(|(window_key, value)| {
                    Some(ProviderRateLimitWindow {
                        window_key: scope_claude_overage_window(window_key, value)
                            .or_else(|| scope_claude_overage_window(window_key, info))
                            .or_else(|| {
                                let kind = rate_limit_type.as_deref()?;
                                (window_key == CLAUDE_INCLUDED_OVERAGE_WINDOW
                                    && kind.starts_with(CLAUDE_INCLUDED_OVERAGE_WINDOW))
                                .then(|| claude_usage_window_family(kind))
                                .flatten()
                                .map(scoped_claude_overage_key)
                            })
                            .unwrap_or_else(|| window_key.clone()),
                        utilization: value.get("utilization")?.as_f64()?,
                        resets_at_epoch: value.get("resetsAt").and_then(|v| v.as_i64()),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    if windows.is_empty()
        && text("status").as_deref() == Some("rejected")
        && let Some(window_key) = rate_limit_type.as_ref()
    {
        windows.push(ProviderRateLimitWindow {
            window_key: scope_claude_overage_window(window_key, info)
                .unwrap_or_else(|| window_key.clone()),
            utilization: 1.0,
            resets_at_epoch: info.get("resetsAt").and_then(|v| v.as_i64()),
        });
    }
    if windows.is_empty() {
        return None;
    }
    Some(rsi_common::rpc::ProviderRateLimitSnapshot {
        provider,
        status: text("status"),
        rate_limit_type,
        overage_status: text("overageStatus"),
        is_using_overage: info
            .get("isUsingOverage")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        observed_at: Utc::now(),
        windows,
        stale_reason: None,
    })
}

/// When the next attempt may run after a usage-limit failure at `failed_at`:
/// no earlier than the provider's retry-after (the Codex `try again at` time or
/// the Claude reset epoch), and never sooner than the bounded backoff floor, so
/// a stale or zone-shifted retry-after cannot turn into a tight retry loop.
pub fn hold_until(error_text: &str, failed_at: DateTime<Utc>, attempts: u32) -> DateTime<Utc> {
    let floor = failed_at + exhaustion_backoff(attempts);
    match parse_codex_retry_after(error_text).or_else(|| parse_claude_reset_epoch(error_text)) {
        Some(retry_after) if retry_after <= failed_at + MAX_RETRY_AFTER => retry_after.max(floor),
        _ => floor,
    }
}

/// An active hold on automated dispatch to an exhausted provider account
/// (Codex #572, Claude and the plan window #6860).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageLimitHold {
    pub until: DateTime<Utc>,
    /// The exact provider text of the failure that caused the hold.
    pub provider_text: String,
    pub session_id: uuid::Uuid,
}

/// The typed refusal for an automated dispatch held until `until`.
pub fn hold_error(until: DateTime<Utc>) -> DaemonError {
    DaemonError::PolicyDenied(format!(
        "{PROVIDER_USAGE_LIMIT_HOLD_CODE}: {HOLD_UNTIL_MARKER}{}",
        until.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    ))
}

/// Stable code of the manager-policy gate's refusal while a provider's plan
/// window (five-hour, seven-day, ...) is exhausted and has not reset.
pub const PROVIDER_USAGE_WINDOW_REFUSAL_CODE: &str = "manager_v2_provider_usage_limit";

/// True when `error` is the plan-window exhaustion refusal. It describes the
/// provider account, never the wake or its target (#3066): the same delivery
/// succeeds unchanged once the window resets, so no retry budget is spent on it.
pub fn is_usage_window_refusal(error: &DaemonError) -> bool {
    error
        .to_string()
        .contains(PROVIDER_USAGE_WINDOW_REFUSAL_CODE)
}

/// The hold deadline carried by a [`hold_error`], if `error` is one.
pub fn hold_error_until(error: &DaemonError) -> Option<DateTime<Utc>> {
    let text = error.to_string();
    let after = text.split_once(PROVIDER_USAGE_LIMIT_HOLD_CODE)?.1;
    let value = after.split_once(HOLD_UNTIL_MARKER)?.1;
    let value = value.split_whitespace().next()?;
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|parsed| parsed.with_timezone(&Utc))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    const OBSERVED: &str = "Error running remote compact task: You've hit your usage limit. Visit https://chatgpt.com/codex/settings/usage to purchase more credits or try again at Sep 7th, 2026 1:05 PM.";

    #[test]
    fn retry_after_parses_the_observed_provider_format() {
        assert_eq!(
            parse_codex_retry_after(OBSERVED),
            Some(Utc.with_ymd_and_hms(2026, 9, 7, 13, 5, 0).unwrap())
        );
        assert_eq!(
            parse_codex_retry_after("try again at Aug 15th, 2026 1:29 AM."),
            Some(Utc.with_ymd_and_hms(2026, 8, 15, 1, 29, 0).unwrap())
        );
        assert_eq!(
            parse_codex_retry_after("try again at December 2, 2026 12:00 AM"),
            Some(Utc.with_ymd_and_hms(2026, 12, 2, 0, 0, 0).unwrap())
        );
        assert_eq!(
            parse_codex_retry_after("or try again at Jan 1st, 2027 12:30 PM."),
            Some(Utc.with_ymd_and_hms(2027, 1, 1, 12, 30, 0).unwrap())
        );
    }

    #[test]
    fn retry_after_is_absent_for_messages_without_a_time() {
        for message in [
            "",
            "You've hit your usage limit.",
            "You've hit your usage limit. Retry later.",
            "try again at",
            "try again at ",
        ] {
            assert_eq!(parse_codex_retry_after(message), None, "{message:?}");
        }
    }

    #[test]
    fn retry_after_garbage_never_panics_and_yields_no_time() {
        for message in [
            "try again at tomorrow",
            "try again at Sep 31st, 2026 1:05 PM.",
            "try again at Sep 7th, 2026 13:05 PM.",
            "try again at Sep 7th, 2026 1:75 PM.",
            "try again at Sep 7th, 2026 1:05",
            "try again at Smarch 7th, 2026 1:05 PM.",
            "try again at Sep 0th, 2026 1:05 PM.",
            "try again at Sep 7xx, 2026 1:05 PM.",
            "try again at Sep 7th, 99999999999999999999 1:05 PM.",
            "try again at \u{1F600}\u{1F600} \u{1F600} \u{1F600} \u{1F600}",
            "TRY AGAIN AT Sep \u{e9}th, 2026 1:05 PM.",
        ] {
            assert_eq!(parse_codex_retry_after(message), None, "{message:?}");
        }
        let long = format!("{}try again at Sep 7th, 2026 1:05 PM.", "é".repeat(5_000));
        assert_eq!(parse_codex_retry_after(&long), None);
    }

    #[test]
    fn hold_is_no_earlier_than_retry_after_and_never_below_the_backoff_floor() {
        let failed = Utc.with_ymd_and_hms(2026, 9, 4, 1, 36, 31).unwrap();
        // Provider time wins when it is later than the floor.
        assert_eq!(
            hold_until(OBSERVED, failed, 1),
            Utc.with_ymd_and_hms(2026, 9, 7, 13, 5, 0).unwrap()
        );
        // No time: the bounded backoff, growing per attempt and capped.
        assert_eq!(
            hold_until("Retry later.", failed, 1),
            failed + Duration::minutes(5)
        );
        assert_eq!(
            hold_until("Retry later.", failed, 3),
            failed + Duration::minutes(20)
        );
        assert_eq!(
            hold_until("Retry later.", failed, 50),
            failed + Duration::hours(6)
        );
        // A retry-after already in the past cannot shorten the floor.
        let late = Utc.with_ymd_and_hms(2026, 9, 7, 14, 0, 0).unwrap();
        assert_eq!(hold_until(OBSERVED, late, 1), late + Duration::minutes(5));
        // An absurd retry-after is ignored in favour of the floor.
        assert_eq!(
            hold_until("try again at Sep 7th, 2099 1:05 PM.", failed, 1),
            failed + Duration::minutes(5)
        );
    }

    /// #6860: the observed rejected `rate_limit_info` (no `unifiedWindows`)
    /// records its own window exhausted until its reset; an allowed event
    /// without windows records nothing.
    #[test]
    fn a_rejected_rate_limit_event_without_windows_records_its_window_exhausted() {
        use rsi_common::types::SessionProvider;
        let rejected = serde_json::json!({"type": "rate_limit_event", "rate_limit_info": {
            "status": "rejected", "resetsAt": 1_794_834_000_i64, "rateLimitType": "seven_day",
            "overageStatus": "rejected", "overageDisabledReason": "org_level_disabled",
            "isUsingOverage": false}});
        let snapshot = rate_limit_snapshot(SessionProvider::Claude, "rate_limit_event", &rejected)
            .expect("a rejected event records its window");
        assert_eq!(snapshot.status.as_deref(), Some("rejected"));
        assert_eq!(snapshot.windows.len(), 1);
        assert_eq!(snapshot.windows[0].window_key, "seven_day");
        assert_eq!(snapshot.windows[0].utilization, 1.0);
        assert_eq!(snapshot.windows[0].resets_at_epoch, Some(1_794_834_000));
        assert!(claude_usage_limit_signal("rate_limit_event", &rejected));

        let mut allowed = rejected.clone();
        allowed["rate_limit_info"]["status"] = "allowed".into();
        assert!(
            rate_limit_snapshot(SessionProvider::Claude, "rate_limit_event", &allowed).is_none()
        );
        assert!(!claude_usage_limit_signal("rate_limit_event", &allowed));
        assert!(rate_limit_snapshot(SessionProvider::Claude, "result", &rejected).is_none());
        // Reported windows win over the fallback.
        let mut windows = rejected;
        windows["rate_limit_info"]["unifiedWindows"] =
            serde_json::json!({"seven_day": {"utilization": 0.99, "resetsAt": 1_794_834_000_i64}});
        let snapshot =
            rate_limit_snapshot(SessionProvider::Claude, "rate_limit_event", &windows).unwrap();
        assert_eq!(snapshot.windows[0].utilization, 0.99);
    }

    #[test]
    fn the_claude_reset_epoch_bounds_the_hold() {
        let failed = Utc.with_ymd_and_hms(2026, 11, 11, 22, 51, 0).unwrap();
        let text = "Claude AI usage limit reached|1794834000";
        let reset = Utc.with_ymd_and_hms(2026, 11, 16, 13, 0, 0).unwrap();
        assert_eq!(parse_claude_reset_epoch(text), Some(reset));
        assert_eq!(hold_until(text, failed, 1), reset);
        // The current form names a zone: the bounded backoff applies.
        let weekly = "You've hit your weekly limit \u{b7} resets Nov 16, 5am (America/Los_Angeles)";
        assert_eq!(parse_claude_reset_epoch(weekly), None);
        assert_eq!(hold_until(weekly, failed, 1), failed + Duration::minutes(5));
        assert_eq!(parse_claude_reset_epoch("usage limit reached|soon"), None);
    }

    #[test]
    fn hold_error_round_trips_its_deadline() {
        let until = Utc.with_ymd_and_hms(2026, 9, 7, 13, 5, 0).unwrap();
        let error = hold_error(until);
        assert!(error.to_string().contains(PROVIDER_USAGE_LIMIT_HOLD_CODE));
        assert_eq!(hold_error_until(&error), Some(until));
        assert_eq!(
            hold_error_until(&DaemonError::PolicyDenied("something else".into())),
            None
        );
    }
}
