use chrono::{DateTime, Duration, Months, Utc};

use crate::types::{Recurrence, ScheduleSpec, ScheduledJob, SessionProvider, WakeMode};

/// Compute the next fire time after `after`, given the schedule spec.
/// For Recurrence::Once, returns None (job should be disabled after firing).
/// For recurring jobs, advances from `after` by the recurrence interval
/// until the result is strictly in the future relative to `now`.
pub fn next_fire_time(
    spec: &ScheduleSpec,
    after: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    match spec.recurrence {
        Recurrence::Once => None,
        Recurrence::EverySeconds(n) => Some(advance_fixed(after, Duration::seconds(n as i64), now)),
        Recurrence::EveryMinutes(n) => Some(advance_fixed(after, Duration::minutes(n as i64), now)),
        Recurrence::EveryHours(n) => Some(advance_fixed(after, Duration::hours(n as i64), now)),
        Recurrence::EveryDays(n) => Some(advance_fixed(after, Duration::days(n as i64), now)),
        Recurrence::EveryWeeks(n) => Some(advance_fixed(after, Duration::weeks(n as i64), now)),
        Recurrence::EveryMonths(n) => Some(advance_calendar_months(after, n, now)),
        Recurrence::EveryYears(n) => Some(advance_calendar_months(after, n * 12, now)),
    }
}

/// Advance `from` by `step` until the result is > `now`.
fn advance_fixed(from: DateTime<Utc>, step: Duration, now: DateTime<Utc>) -> DateTime<Utc> {
    if step.num_seconds() <= 0 {
        return from + Duration::seconds(1); // safety: prevent infinite loop
    }
    let mut t = from + step;
    // Fast-forward: compute how many steps needed to pass `now`
    if t <= now {
        let elapsed = (now - from).num_seconds();
        let step_secs = step.num_seconds();
        let steps_needed = elapsed / step_secs; // integer division, rounds down
        t = from + Duration::seconds(step_secs * steps_needed);
        if t <= now {
            t += step;
        }
    }
    t
}

/// Advance `from` by `months` calendar months until the result is > `now`.
fn advance_calendar_months(from: DateTime<Utc>, months: u32, now: DateTime<Utc>) -> DateTime<Utc> {
    if months == 0 {
        return from + Duration::days(30); // safety
    }
    let mut t = from;
    loop {
        t = t
            .checked_add_months(Months::new(months))
            .unwrap_or_else(|| t + Duration::days(months as i64 * 30));
        if t > now {
            return t;
        }
    }
}

/// Validate a schedule spec is legal for creation or enabling.
/// Rejects `Once` schedules whose anchor is already in the past
/// (they would fire on the very next scheduler poll, bypassing the user's intent).
/// Recurring jobs are always accepted — the daemon catches up from the past anchor.
pub fn validate_creatable(spec: &ScheduleSpec, now: DateTime<Utc>) -> Result<(), String> {
    if matches!(spec.recurrence, Recurrence::Once) && spec.anchor <= now {
        return Err(format!(
            "one-shot job anchor {} is in the past (now {}); \
             once-only jobs must have a future fire time",
            spec.anchor.to_rfc3339(),
            now.to_rfc3339()
        ));
    }
    Ok(())
}

/// Compute the initial `next_fire_at` from the anchor.
/// If the anchor is in the future, that's the first fire time.
/// If the anchor is in the past, it depends on recurrence:
/// - Once: fire immediately (anchor itself)
/// - Recurring: advance to the next future fire time
pub fn initial_next_fire_at(spec: &ScheduleSpec, now: DateTime<Utc>) -> DateTime<Utc> {
    if spec.anchor > now {
        return spec.anchor;
    }
    match spec.recurrence {
        Recurrence::Once => spec.anchor, // fire immediately on next check
        _ => next_fire_time(spec, spec.anchor, now).unwrap_or(spec.anchor),
    }
}

/// The delay a resume wake of a Claude session is armed at when it was asked
/// for inside the prompt-cache window (#7524): 55 minutes.
///
/// Claude Code writes prompt-cache entries that live one hour. A timer wake
/// fires up to a minute after its due time (scheduler tick, CLI start), so a
/// 3,600 s wake reached the provider 40-60 s after the entry expired and the
/// resumed turn re-sent the whole context at the cache-write price: 207 such
/// resumes in November 2026, every one a full rewrite. Five minutes earlier,
/// the same resume reads the cache.
pub const PROMPT_CACHE_SAFE_WAKE_SECS: u64 = 55 * 60;

/// The longest requested delay that is pulled forward to
/// [`PROMPT_CACHE_SAFE_WAKE_SECS`]: 65 minutes. A longer wait is kept as asked;
/// its cache has expired whatever the daemon does.
pub const PROMPT_CACHE_WAKE_WINDOW_END_SECS: u64 = 65 * 60;

/// The note an arming receipt carries when its delay was pulled forward.
pub const PROMPT_CACHE_WAKE_NOTE: &str = "A Claude session's prompt cache lives one hour, so a \
     resume wake asked for 55 to 65 minutes out is armed at 55 minutes: the resume then reads the \
     cache instead of re-sending the whole context at the write price (#7524). Ask for more than \
     65 minutes to wait longer.";

/// The delay to arm for a timer wake asked for `secs` from now (or every
/// `secs`): [`PROMPT_CACHE_SAFE_WAKE_SECS`] when the wake resumes a Claude
/// session and `secs` lies in the window just around the one-hour cache
/// lifetime, `secs` unchanged otherwise. Only the `Claude` provider writes
/// one-hour entries, and a wake that starts a new session has no cache to keep.
#[must_use]
pub fn prompt_cache_safe_wake_secs(
    provider: Option<SessionProvider>,
    resumes_session: bool,
    secs: u64,
) -> u64 {
    let in_window = secs > PROMPT_CACHE_SAFE_WAKE_SECS && secs <= PROMPT_CACHE_WAKE_WINDOW_END_SECS;
    if resumes_session && provider == Some(SessionProvider::Claude) && in_window {
        PROMPT_CACHE_SAFE_WAKE_SECS
    } else {
        secs
    }
}

/// What an arming receipt says when the requested timing was pulled forward:
/// the delay asked for and the one armed, per field, with
/// [`PROMPT_CACHE_WAKE_NOTE`]. `None` when the wake is armed as asked.
#[must_use]
pub fn prompt_cache_wake_adjustment(
    provider: Option<SessionProvider>,
    resumes_session: bool,
    in_seconds: Option<i64>,
    every_seconds: Option<i64>,
) -> Option<serde_json::Value> {
    let pulled = |asked: Option<i64>| {
        let asked = u64::try_from(asked?).ok()?;
        let armed = prompt_cache_safe_wake_secs(provider, resumes_session, asked);
        (armed != asked).then(|| serde_json::json!({ "requested": asked, "armed": armed }))
    };
    let (in_seconds, every_seconds) = (pulled(in_seconds), pulled(every_seconds));
    if in_seconds.is_none() && every_seconds.is_none() {
        return None;
    }
    let mut adjustment = serde_json::json!({ "note": PROMPT_CACHE_WAKE_NOTE });
    if let Some(in_seconds) = in_seconds {
        adjustment["in_seconds"] = in_seconds;
    }
    if let Some(every_seconds) = every_seconds {
        adjustment["every_seconds"] = every_seconds;
    }
    Some(adjustment)
}

/// The schedule the scheduler advances `job` by. It is the stored schedule,
/// except that a recurring resume wake of a Claude session stored with an
/// interval inside the prompt-cache window (one armed before #7524, or handed
/// to a successor seat) recurs at [`PROMPT_CACHE_SAFE_WAKE_SECS`].
#[must_use]
pub fn prompt_cache_safe_schedule(job: &ScheduledJob) -> ScheduleSpec {
    let mut spec = job.schedule.clone();
    if let Recurrence::EverySeconds(every) = spec.recurrence {
        spec.recurrence = Recurrence::EverySeconds(prompt_cache_safe_wake_secs(
            job.provider,
            job.wake_mode == WakeMode::Resume,
            every,
        ));
    }
    spec
}

pub const PROMPT_CACHE_KEEPALIVE_SETTING: &str = "claude_prompt_cache_keepalive";
pub const PROMPT_CACHE_KEEPALIVE_DEFAULT: bool = false;
pub const PROMPT_CACHE_KEEPALIVES_PER_PARK: u32 = 1;
pub const PROMPT_CACHE_KEEPALIVE_MIN_INTERVAL_SECS: u64 = PROMPT_CACHE_SAFE_WAKE_SECS;
pub const PROMPT_CACHE_LIFETIME_SECS: u64 = 60 * 60;
pub const PROMPT_CACHE_KEEPALIVE_SOURCE: &str = "prompt-cache-keepalive";
pub const PROMPT_CACHE_KEEPALIVE_MAX_TURNS: u32 = 1;
pub const PROMPT_CACHE_KEEPALIVE_MESSAGE: &str =
    "No action is needed: reply with the one word `waiting` and end the turn.";

#[must_use]
pub fn parse_prompt_cache_keepalive_setting(raw: Option<&str>) -> bool {
    match raw.map(|raw| raw.trim().to_ascii_lowercase()) {
        Some(raw) if raw == "true" => true,
        Some(raw) if raw == "false" => false,
        _ => PROMPT_CACHE_KEEPALIVE_DEFAULT,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchedJobs {
    Running,
    AwaitingAdmission,
    Settled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PromptCacheKeepAliveInputs {
    pub enabled: bool,
    pub offline: bool,
    pub provider: Option<SessionProvider>,
    pub ttl_one_hour: bool,
    pub manager_seat: bool,
    pub idle: bool,
    pub jobs: WatchedJobs,
    pub other_wake_ready: bool,
    pub at_context_cap: bool,
    pub sent_this_park: u32,
    pub last_keepalive_at: Option<DateTime<Utc>>,
    pub last_provider_output_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptCacheKeepAlive {
    Send,
    Skip(&'static str),
}

/// #7607, #7747: one keep-alive read per park refreshes the one-hour cache of a session parked on a job.
#[must_use]
pub fn prompt_cache_keepalive(
    inputs: &PromptCacheKeepAliveInputs,
    now: DateTime<Utc>,
) -> PromptCacheKeepAlive {
    use PromptCacheKeepAlive::{Send, Skip};
    if !inputs.enabled {
        return Skip("disabled");
    }
    if inputs.offline {
        return Skip("offline");
    }
    if inputs.provider != Some(SessionProvider::Claude) {
        return Skip("not_claude");
    }
    if !inputs.ttl_one_hour {
        return Skip("ttl_not_1h");
    }
    if inputs.manager_seat {
        return Skip("manager_seat");
    }
    match inputs.jobs {
        WatchedJobs::Running => {}
        WatchedJobs::AwaitingAdmission => return Skip("jobs_awaiting_admission"),
        WatchedJobs::Settled => return Skip("jobs_settled"),
    }
    if inputs.other_wake_ready {
        return Skip("other_wake_ready");
    }
    if !inputs.idle {
        return Skip("not_idle");
    }
    if inputs.at_context_cap {
        return Skip("context_cap");
    }
    if inputs.sent_this_park >= PROMPT_CACHE_KEEPALIVES_PER_PARK {
        return Skip("bound_reached");
    }
    if inputs.last_keepalive_at.is_some_and(|last| {
        (now - last).num_seconds() < PROMPT_CACHE_KEEPALIVE_MIN_INTERVAL_SECS as i64
    }) {
        return Skip("min_interval");
    }
    let Some(last) = inputs.last_provider_output_at else {
        return Skip("no_provider_call");
    };
    let idle_secs = (now - last).num_seconds();
    if idle_secs < PROMPT_CACHE_SAFE_WAKE_SECS as i64 {
        return Skip("cache_warm");
    }
    if idle_secs >= PROMPT_CACHE_LIFETIME_SECS as i64 {
        return Skip("cache_expired");
    }
    Send
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn keepalive_inputs(now: DateTime<Utc>) -> PromptCacheKeepAliveInputs {
        PromptCacheKeepAliveInputs {
            enabled: true,
            offline: false,
            provider: Some(SessionProvider::Claude),
            ttl_one_hour: true,
            manager_seat: false,
            idle: true,
            jobs: WatchedJobs::Running,
            other_wake_ready: false,
            at_context_cap: false,
            sent_this_park: 0,
            last_keepalive_at: None,
            last_provider_output_at: Some(now - Duration::minutes(56)),
        }
    }

    #[test]
    fn keepalive_sends_only_for_an_idle_claude_park_past_55_minutes_7607() {
        let now = utc(2026, 11, 23, 12, 0, 0);
        let send = keepalive_inputs(now);
        assert_eq!(
            prompt_cache_keepalive(&send, now),
            PromptCacheKeepAlive::Send
        );
        let at = |minutes: i64| PromptCacheKeepAliveInputs {
            last_provider_output_at: Some(now - Duration::minutes(minutes)),
            ..send
        };
        assert_eq!(
            prompt_cache_keepalive(&at(55), now),
            PromptCacheKeepAlive::Send
        );
        assert_eq!(
            prompt_cache_keepalive(&at(59), now),
            PromptCacheKeepAlive::Send
        );
        for (inputs, reason) in [
            (
                PromptCacheKeepAliveInputs {
                    enabled: false,
                    ..send
                },
                "disabled",
            ),
            (
                PromptCacheKeepAliveInputs {
                    offline: true,
                    ..send
                },
                "offline",
            ),
            (
                PromptCacheKeepAliveInputs {
                    provider: Some(SessionProvider::Codex),
                    ..send
                },
                "not_claude",
            ),
            (
                PromptCacheKeepAliveInputs {
                    provider: None,
                    ..send
                },
                "not_claude",
            ),
            (
                PromptCacheKeepAliveInputs {
                    jobs: WatchedJobs::Settled,
                    ..send
                },
                "jobs_settled",
            ),
            (
                PromptCacheKeepAliveInputs {
                    jobs: WatchedJobs::AwaitingAdmission,
                    ..send
                },
                "jobs_awaiting_admission",
            ),
            (
                PromptCacheKeepAliveInputs {
                    other_wake_ready: true,
                    ..send
                },
                "other_wake_ready",
            ),
            (
                PromptCacheKeepAliveInputs {
                    manager_seat: true,
                    ..send
                },
                "manager_seat",
            ),
            (
                PromptCacheKeepAliveInputs {
                    ttl_one_hour: false,
                    ..send
                },
                "ttl_not_1h",
            ),
            (
                PromptCacheKeepAliveInputs {
                    idle: false,
                    ..send
                },
                "not_idle",
            ),
            (
                PromptCacheKeepAliveInputs {
                    at_context_cap: true,
                    ..send
                },
                "context_cap",
            ),
            (
                PromptCacheKeepAliveInputs {
                    last_provider_output_at: None,
                    ..send
                },
                "no_provider_call",
            ),
            (at(54), "cache_warm"),
            (at(60), "cache_expired"),
            (at(26 * 60), "cache_expired"),
        ] {
            assert_eq!(
                prompt_cache_keepalive(&inputs, now),
                PromptCacheKeepAlive::Skip(reason),
                "{reason}"
            );
        }
    }

    #[test]
    fn keepalive_bound_is_one_per_park_and_one_per_interval_7747() {
        let now = utc(2026, 11, 23, 12, 0, 0);
        let mut inputs = keepalive_inputs(now);
        let mut sent = 0;
        for _ in 0..10 {
            if prompt_cache_keepalive(&inputs, now) == PromptCacheKeepAlive::Send {
                sent += 1;
                inputs.sent_this_park += 1;
            }
        }
        assert_eq!(sent, 1);
        assert_eq!(PROMPT_CACHE_KEEPALIVES_PER_PARK, 1);
        assert_eq!(
            prompt_cache_keepalive(&inputs, now),
            PromptCacheKeepAlive::Skip("bound_reached")
        );
        let next_park = PromptCacheKeepAliveInputs {
            sent_this_park: 0,
            last_keepalive_at: Some(now - Duration::minutes(54)),
            ..inputs
        };
        assert_eq!(
            prompt_cache_keepalive(&next_park, now),
            PromptCacheKeepAlive::Skip("min_interval")
        );
        assert_eq!(
            prompt_cache_keepalive(
                &PromptCacheKeepAliveInputs {
                    last_keepalive_at: Some(now - Duration::minutes(55)),
                    ..next_park
                },
                now
            ),
            PromptCacheKeepAlive::Send
        );
    }

    #[test]
    fn keepalive_setting_defaults_off_and_reads_the_persisted_text_7747() {
        assert!(!PROMPT_CACHE_KEEPALIVE_DEFAULT);
        assert!(!parse_prompt_cache_keepalive_setting(None));
        assert!(parse_prompt_cache_keepalive_setting(Some("true")));
        assert!(parse_prompt_cache_keepalive_setting(Some(" TRUE ")));
        assert!(!parse_prompt_cache_keepalive_setting(Some("false")));
        assert!(!parse_prompt_cache_keepalive_setting(Some("garbage")));
    }

    fn utc(y: i32, m: u32, d: u32, h: u32, min: u32, s: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, d, h, min, s).unwrap()
    }

    #[test]
    fn test_once_returns_none() {
        let spec = ScheduleSpec {
            recurrence: Recurrence::Once,
            anchor: utc(2026, 1, 1, 0, 0, 0),
        };
        assert_eq!(
            next_fire_time(&spec, utc(2026, 1, 1, 0, 0, 0), utc(2026, 1, 1, 0, 0, 1)),
            None
        );
    }

    #[test]
    fn test_every_hour_catches_up() {
        let spec = ScheduleSpec {
            recurrence: Recurrence::EveryHours(1),
            anchor: utc(2026, 1, 1, 0, 0, 0),
        };
        // Daemon was down for 3 days — should advance to next future time, not fire 72 times
        let now = utc(2026, 1, 4, 0, 0, 0);
        let last_fired = utc(2026, 1, 1, 0, 0, 0);
        let next = next_fire_time(&spec, last_fired, now).unwrap();
        assert!(next > now);
        assert!(next <= now + Duration::hours(1));
    }

    #[test]
    fn test_every_minute_basic() {
        let spec = ScheduleSpec {
            recurrence: Recurrence::EveryMinutes(5),
            anchor: utc(2026, 1, 1, 0, 0, 0),
        };
        let now = utc(2026, 1, 1, 0, 3, 0);
        let last_fired = utc(2026, 1, 1, 0, 0, 0);
        let next = next_fire_time(&spec, last_fired, now).unwrap();
        assert_eq!(next, utc(2026, 1, 1, 0, 5, 0));
    }

    #[test]
    fn test_every_day_catches_up() {
        let spec = ScheduleSpec {
            recurrence: Recurrence::EveryDays(1),
            anchor: utc(2026, 1, 1, 0, 0, 0),
        };
        let now = utc(2026, 1, 10, 12, 0, 0);
        let last_fired = utc(2026, 1, 1, 0, 0, 0);
        let next = next_fire_time(&spec, last_fired, now).unwrap();
        assert!(next > now);
        assert!(next <= now + Duration::days(1));
    }

    #[test]
    fn test_every_week() {
        let spec = ScheduleSpec {
            recurrence: Recurrence::EveryWeeks(2),
            anchor: utc(2026, 1, 1, 0, 0, 0),
        };
        let now = utc(2026, 1, 1, 0, 0, 1);
        let last_fired = utc(2026, 1, 1, 0, 0, 0);
        let next = next_fire_time(&spec, last_fired, now).unwrap();
        assert_eq!(next, utc(2026, 1, 15, 0, 0, 0));
    }

    #[test]
    fn test_every_month_advances() {
        let spec = ScheduleSpec {
            recurrence: Recurrence::EveryMonths(1),
            anchor: utc(2026, 1, 15, 0, 0, 0),
        };
        let now = utc(2026, 4, 1, 0, 0, 0);
        let next = next_fire_time(&spec, utc(2026, 1, 15, 0, 0, 0), now).unwrap();
        assert!(next > now);
        assert_eq!(next.month(), 4); // April 15th
    }

    #[test]
    fn test_every_year() {
        let spec = ScheduleSpec {
            recurrence: Recurrence::EveryYears(1),
            anchor: utc(2026, 6, 1, 0, 0, 0),
        };
        let now = utc(2027, 1, 1, 0, 0, 0);
        let last_fired = utc(2026, 6, 1, 0, 0, 0);
        let next = next_fire_time(&spec, last_fired, now).unwrap();
        assert!(next > now);
        assert_eq!(next, utc(2027, 6, 1, 0, 0, 0));
    }

    #[test]
    fn test_initial_future_anchor() {
        let now = utc(2026, 1, 1, 0, 0, 0);
        let spec = ScheduleSpec {
            recurrence: Recurrence::EveryDays(1),
            anchor: utc(2026, 6, 1, 0, 0, 0),
        };
        assert_eq!(initial_next_fire_at(&spec, now), utc(2026, 6, 1, 0, 0, 0));
    }

    #[test]
    fn test_initial_past_anchor_once() {
        let now = utc(2026, 6, 1, 0, 0, 0);
        let spec = ScheduleSpec {
            recurrence: Recurrence::Once,
            anchor: utc(2026, 1, 1, 0, 0, 0),
        };
        // Once jobs with past anchor fire immediately
        assert_eq!(initial_next_fire_at(&spec, now), utc(2026, 1, 1, 0, 0, 0));
    }

    #[test]
    fn test_initial_past_anchor_recurring() {
        let now = utc(2026, 3, 1, 0, 0, 0);
        let spec = ScheduleSpec {
            recurrence: Recurrence::EveryDays(7),
            anchor: utc(2026, 1, 1, 0, 0, 0),
        };
        let next = initial_next_fire_at(&spec, now);
        assert!(next > now);
        assert!(next <= now + Duration::days(7));
    }

    #[test]
    fn test_every_seconds() {
        let spec = ScheduleSpec {
            recurrence: Recurrence::EverySeconds(30),
            anchor: utc(2026, 1, 1, 0, 0, 0),
        };
        let now = utc(2026, 1, 1, 0, 0, 45);
        let last_fired = utc(2026, 1, 1, 0, 0, 0);
        let next = next_fire_time(&spec, last_fired, now).unwrap();
        assert_eq!(next, utc(2026, 1, 1, 0, 1, 0));
    }

    #[test]
    fn test_zero_interval_safety() {
        let spec = ScheduleSpec {
            recurrence: Recurrence::EverySeconds(0),
            anchor: utc(2026, 1, 1, 0, 0, 0),
        };
        let now = utc(2026, 1, 1, 0, 0, 0);
        // Should not infinite loop — returns safety value
        let next = next_fire_time(&spec, utc(2026, 1, 1, 0, 0, 0), now);
        assert!(next.is_some());
    }

    use chrono::Datelike;

    #[test]
    fn test_validate_creatable_once_past_rejects() {
        let now = utc(2026, 6, 1, 12, 0, 0);
        let spec = ScheduleSpec {
            recurrence: Recurrence::Once,
            anchor: utc(2026, 6, 1, 11, 59, 59),
        };
        assert!(validate_creatable(&spec, now).is_err());
    }

    #[test]
    fn test_validate_creatable_once_future_accepts() {
        let now = utc(2026, 6, 1, 12, 0, 0);
        let spec = ScheduleSpec {
            recurrence: Recurrence::Once,
            anchor: utc(2026, 6, 1, 12, 0, 1),
        };
        assert!(validate_creatable(&spec, now).is_ok());
    }

    #[test]
    fn test_validate_creatable_recurring_past_accepts() {
        let now = utc(2026, 6, 1, 12, 0, 0);
        let spec = ScheduleSpec {
            recurrence: Recurrence::EveryDays(1),
            anchor: utc(2026, 1, 1, 0, 0, 0),
        };
        assert!(validate_creatable(&spec, now).is_ok());
    }

    #[test]
    fn test_validate_creatable_once_at_now_rejects() {
        let now = utc(2026, 6, 1, 12, 0, 0);
        let spec = ScheduleSpec {
            recurrence: Recurrence::Once,
            anchor: utc(2026, 6, 1, 12, 0, 0), // exactly now — also past
        };
        assert!(validate_creatable(&spec, now).is_err());
    }

    /// #7524: an hourly resume wake of a Claude session is armed inside the
    /// one-hour prompt cache; every other delay, provider and mode is kept.
    #[test]
    fn a_claude_resume_wake_around_one_hour_is_armed_inside_the_prompt_cache() {
        let claude = Some(SessionProvider::Claude);
        assert_eq!(prompt_cache_safe_wake_secs(claude, true, 3600), 3300);
        assert_eq!(prompt_cache_safe_wake_secs(claude, true, 3301), 3300);
        assert_eq!(prompt_cache_safe_wake_secs(claude, true, 3900), 3300);
        // Outside the window the caller's delay stands.
        assert_eq!(prompt_cache_safe_wake_secs(claude, true, 3300), 3300);
        assert_eq!(prompt_cache_safe_wake_secs(claude, true, 600), 600);
        assert_eq!(prompt_cache_safe_wake_secs(claude, true, 3901), 3901);
        assert_eq!(prompt_cache_safe_wake_secs(claude, true, 7200), 7200);
        // A wake that starts a new session has no cache to keep.
        assert_eq!(prompt_cache_safe_wake_secs(claude, false, 3600), 3600);
        // Only the Claude provider writes one-hour entries.
        for other in [
            Some(SessionProvider::Codex),
            Some(SessionProvider::Harness),
            None,
        ] {
            assert_eq!(prompt_cache_safe_wake_secs(other, true, 3600), 3600);
        }
    }

    /// #7524: the receipt names the delay asked for and the one armed, so the
    /// caller is never surprised by an earlier wake; an unchanged wake says
    /// nothing.
    #[test]
    fn the_arming_receipt_names_a_pulled_forward_delay() {
        let claude = Some(SessionProvider::Claude);
        let hourly = prompt_cache_wake_adjustment(claude, true, Some(3600), Some(3600))
            .expect("an hourly wake is pulled forward");
        assert_eq!(hourly["in_seconds"]["requested"], 3600);
        assert_eq!(hourly["in_seconds"]["armed"], 3300);
        assert_eq!(hourly["every_seconds"]["armed"], 3300);
        assert_eq!(hourly["note"], PROMPT_CACHE_WAKE_NOTE);

        let once = prompt_cache_wake_adjustment(claude, true, Some(3600), None)
            .expect("a one-shot hourly wake is pulled forward");
        assert_eq!(once["in_seconds"]["armed"], 3300);
        assert!(once.get("every_seconds").is_none());

        assert_eq!(
            prompt_cache_wake_adjustment(claude, true, Some(600), None),
            None
        );
        assert_eq!(
            prompt_cache_wake_adjustment(claude, false, Some(3600), None),
            None
        );
        assert_eq!(
            prompt_cache_wake_adjustment(None, true, Some(3600), None),
            None
        );
        assert_eq!(prompt_cache_wake_adjustment(claude, true, None, None), None);
    }

    fn stored_wake(
        provider: Option<SessionProvider>,
        wake_mode: WakeMode,
        recurrence: Recurrence,
    ) -> ScheduledJob {
        let at = utc(2026, 11, 22, 23, 31, 0);
        ScheduledJob {
            id: uuid::Uuid::new_v4(),
            name: "gm-capacity-resample".into(),
            message: "resample".into(),
            schedule: ScheduleSpec {
                recurrence,
                anchor: at,
            },
            last_fired_at: None,
            next_fire_at: at,
            enabled: true,
            working_dir: None,
            provider,
            model: None,
            project_id: None,
            created_at: at,
            updated_at: at,
            wake_mode,
            wake_session_id: Some(uuid::Uuid::new_v4()),
        }
    }

    /// #7524: a recurring hourly wake stored before the fix (the shape of the
    /// live global-manager capacity wake) recurs every 55 minutes once the
    /// scheduler advances it, so its next resume reads the cache.
    #[test]
    fn a_stored_hourly_claude_resume_wake_recurs_inside_the_prompt_cache() {
        let claude = Some(SessionProvider::Claude);
        let hourly = Recurrence::EverySeconds(3600);
        let fired = utc(2026, 11, 23, 4, 33, 18);

        let job = stored_wake(claude, WakeMode::Resume, hourly);
        let spec = prompt_cache_safe_schedule(&job);
        assert_eq!(spec.recurrence, Recurrence::EverySeconds(3300));
        assert_eq!(spec.anchor, job.schedule.anchor);
        assert_eq!(
            next_fire_time(&spec, fired, fired),
            Some(fired + Duration::seconds(3300))
        );

        // Kept as stored: a fresh launch, another provider, another interval
        // and a one-shot wake.
        for kept in [
            stored_wake(claude, WakeMode::Fresh, hourly),
            stored_wake(Some(SessionProvider::Codex), WakeMode::Resume, hourly),
            stored_wake(claude, WakeMode::Resume, Recurrence::EverySeconds(7200)),
            stored_wake(claude, WakeMode::Resume, Recurrence::EveryHours(1)),
            stored_wake(claude, WakeMode::Resume, Recurrence::Once),
        ] {
            assert_eq!(
                prompt_cache_safe_schedule(&kept).recurrence,
                kept.schedule.recurrence
            );
        }
    }
}
