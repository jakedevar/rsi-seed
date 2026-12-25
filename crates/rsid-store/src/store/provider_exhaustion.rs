//! Active provider usage-limit hold, derived from rows the daemon already
//! writes: a session whose `stop_reason` is the typed usage-limit reason plus
//! the refusal it stored (Codex #572: the terminal `Process Error` event with
//! the exact provider text; Claude #6860: the CLI's short assistant refusal),
//! and the #3066 exhausted plan window. No schema change; a restart loses
//! nothing. [`Store::session_usage_limit_hold`] is the one predicate every
//! automated continuation of a session checks.

use chrono::{DateTime, Duration, Utc};
use rsi_common::types::{Session, SessionProvider, SessionStatus};
use uuid::Uuid;

use super::Store;
use crate::error::Result;
use crate::provider_exhaustion::{
    UsageLimitHold, claude_usage_model_family, exhaustion_backoff, persistence,
};
use crate::store_support::provider_defaults::is_usage_limit_stop_reason;
pub(super) use persistence::strip_event_frame;

/// Wakes delivered longer ago than this are never re-armed.
const REARM_LOOKBACK: Duration = Duration::hours(24);

fn parse(value: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|parsed| parsed.with_timezone(&Utc))
}

impl Store {
    pub fn codex_usage_limit_hold(
        &self,
        account: Option<Uuid>,
        now: DateTime<Utc>,
    ) -> Result<Option<UsageLimitHold>> {
        persistence::codex_usage_limit_hold(&self.conn, account, now)
    }

    /// #6860: the hold a Claude usage-limit refusal keeps on the account every
    /// subscription-billed Claude session on this host shares. A refusal from
    /// before the provider's last account change (#4023) or before a newer
    /// `allowed` plan-window observation no longer holds.
    pub fn claude_usage_limit_hold(
        &self,
        account: Option<Uuid>,
        now: DateTime<Utc>,
    ) -> Result<Option<UsageLimitHold>> {
        persistence::claude_usage_limit_hold_matching(&self.conn, account, now, |scope| {
            scope.is_none()
        })
    }

    pub(super) fn claude_model_failure_hold(
        &self,
        account: Option<Uuid>,
        model: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<Option<UsageLimitHold>> {
        let family = model.and_then(claude_usage_model_family);
        persistence::claude_usage_limit_hold_matching(&self.conn, account, now, |scope| {
            scope.is_some() && (family.is_none() || scope == family)
        })
    }

    /// #6860: the ONE usage-limit hold predicate. Every automated continuation
    /// of `session_id` (scheduled and `when` wakes, terminal watches, merge-queue
    /// outcome wakes, mail, the manager seat) is held while it is `Some`: the
    /// latest of the session's provider failure hold (Codex #572, Claude) and
    /// its exhausted plan window (#3066). An operator's explicit Continue never
    /// consults it.
    pub fn session_usage_limit_hold(
        &self,
        session_id: Uuid,
        now: DateTime<Utc>,
    ) -> Result<Option<UsageLimitHold>> {
        let Some(session) = self.get_session(session_id)? else {
            return Ok(None);
        };
        let account = self.session_rate_limit_account(session.provider, session.id)?;
        self.session_usage_limit_hold_for(&session, account, now)
    }

    pub(super) fn session_usage_limit_hold_for(
        &self,
        session: &Session,
        account: Option<Uuid>,
        now: DateTime<Utc>,
    ) -> Result<Option<UsageLimitHold>> {
        let failure = match session.provider {
            SessionProvider::Codex | SessionProvider::CodexAppServer => {
                self.codex_usage_limit_hold(account, now)?
            }
            // Only the subscription account refuses this way; a Claude CLI
            // billed to Bedrock does not share it.
            SessionProvider::Claude
                if self.manager_resource_provider(
                    Some(session.id),
                    session.provider,
                    session.model.as_deref(),
                )? == SessionProvider::Claude =>
            {
                let family = session.model.as_deref().and_then(claude_usage_model_family);
                persistence::claude_usage_limit_hold_matching(&self.conn, account, now, |scope| {
                    scope.is_none() || family.is_none() || scope == family
                })?
            }
            _ => None,
        };
        let window = self
            .session_resource_window_hold_for(session, account, now)?
            .map(|(provider, hold)| UsageLimitHold {
                until: hold.until,
                provider_text: hold.describe(provider),
                session_id: session.id,
            });
        Ok(failure
            .into_iter()
            .chain(window)
            .max_by_key(|hold| hold.until))
    }

    /// #994: stamp `usage_limit_hold_until` on each of `sessions` a usage-limit
    /// hold applies to (`Failed` on a typed usage-limit stop reason) with the
    /// end of the hold in force at `now` (`session_usage_limit_hold`, the one
    /// predicate); a session with no hold, or whose read failed, is cleared.
    pub fn stamp_usage_limit_holds(&self, sessions: &mut [Session], now: DateTime<Utc>) {
        for session in sessions.iter_mut() {
            session.usage_limit_hold_until = session
                .refused_for_usage_limit()
                .then(|| self.session_usage_limit_hold(session.id, now))
                .and_then(|hold| {
                    hold.inspect_err(|error| {
                        tracing::warn!(session_id = %session.id, %error, "usage-limit hold read failed");
                    })
                    .ok()
                })
                .flatten()
                .map(|hold| hold.until);
        }
    }

    /// #6860: whether `session_id`'s last turn was refused for a usage limit
    /// (`Failed` on a typed usage-limit stop reason). A delivery that turn
    /// answered was not consumed, and its bounded re-delivery give-up waits
    /// for the reset instead of abandoning the notice.
    pub fn refused_for_usage_limit(&self, session_id: Uuid) -> Result<bool> {
        Ok(self.get_session(session_id)?.is_some_and(|session| {
            session.status == SessionStatus::Failed
                && session
                    .stop_reason
                    .as_deref()
                    .is_some_and(is_usage_limit_stop_reason)
        }))
    }

    /// #6860: re-arm the resume and `when` wakes a usage-limit refusal of
    /// `session_id` consumed: rows aimed at it that were delivered (settled
    /// disabled) after its last real provider output, so the refused turn was
    /// their only reader. Each fires again at the hold's deadline, where the
    /// scheduler holds it again while the account stays exhausted. Idempotent;
    /// a session that is not `Failed` on a usage limit re-arms nothing.
    pub fn rearm_wakes_refused_by_usage_limit(
        &self,
        session_id: Uuid,
        now: DateTime<Utc>,
    ) -> Result<Vec<Uuid>> {
        if !self.refused_for_usage_limit(session_id)? {
            return Ok(Vec::new());
        }
        let floor = self
            .last_provider_output_at(session_id)?
            .unwrap_or(now - REARM_LOOKBACK)
            .max(now - REARM_LOOKBACK);
        let until = self
            .session_usage_limit_hold(session_id, now)?
            .map_or(now + exhaustion_backoff(1), |hold| hold.until);
        let mut rows = self.conn.prepare(
            "SELECT id, last_fired_at FROM scheduled_jobs
             WHERE wake_session_id = ?1 AND wake_mode = 'resume' AND enabled = 0
               AND last_fired_at IS NOT NULL",
        )?;
        let delivered: Vec<(String, String)> = rows
            .query_map(rusqlite::params![session_id.to_string()], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?
            .collect::<std::result::Result<_, _>>()?;
        let stamp = |at: DateTime<Utc>| at.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
        let mut rearmed = Vec::new();
        for (id, fired) in delivered {
            if parse(&fired).is_none_or(|fired| fired <= floor || fired > now) {
                continue;
            }
            let changed = self.conn.execute(
                "UPDATE scheduled_jobs SET enabled = 1, next_fire_at = ?2, updated_at = ?3
                 WHERE id = ?1 AND enabled = 0",
                rusqlite::params![id, stamp(until), stamp(now)],
            )?;
            if changed == 1
                && let Ok(id) = Uuid::parse_str(&id)
            {
                rearmed.push(id);
            }
        }
        Ok(rearmed)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::store_support::provider_defaults::{
        CODEX_USAGE_LIMIT_STOP_REASON, PROVIDER_USAGE_LIMIT_STOP_REASON,
    };
    use chrono::TimeZone;
    use rsi_common::model_utils::ModelFamily;
    use rsi_common::types::{ConversationEvent, EventType, Role, SessionProvider, SessionStatus};

    const TEXT: &str = "Error running remote compact task: You've hit your usage limit. Visit https://chatgpt.com/codex/settings/usage to purchase more credits or try again at Sep 7th, 2026 1:05 PM.";

    pub(super) fn seed_exhausted_session(
        store: &Store,
        provider: SessionProvider,
        text: &str,
        failed_at: DateTime<Utc>,
        failures: u32,
    ) -> Uuid {
        let mut session = crate::store::tests::make_test_session();
        session.id = Uuid::new_v4();
        session.provider = provider;
        session.status = SessionStatus::Failed;
        session.stop_reason = Some(CODEX_USAGE_LIMIT_STOP_REASON.into());
        session.updated_at = failed_at;
        store.insert_session(&session).unwrap();
        for sequence in 1..=failures {
            store
                .insert_event(&ConversationEvent {
                    id: 0,
                    session_id: session.id,
                    sequence: i32::try_from(sequence).unwrap(),
                    event_type: EventType::Message,
                    role: Some(Role::Assistant),
                    content: format!("**Process Error (codex_event)**\n```\n{text}\n```"),
                    tool_name: None,
                    tool_input: None,
                    created_at: failed_at,
                    offload_id: None,
                    tool_use_id: None,
                    metadata: None,
                })
                .unwrap();
        }
        session.id
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn account_session_holds_scope_refusals_and_stream_windows() {
        use rsi_common::provider_accounts::AddProviderAccountParams;
        use rsi_common::rpc::{ProviderRateLimitSnapshot, ProviderRateLimitWindow};
        let root = crate::test_support::disk_backed_tempdir("usage-hold-accounts");
        let store = Store::open_in_memory().unwrap();
        let failed_at = Utc.with_ymd_and_hms(2026, 9, 4, 1, 36, 31).unwrap();
        let now = failed_at + Duration::seconds(1);
        let stamp =
            (failed_at - Duration::seconds(1)).to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
        for (name, provider) in [
            ("claude", SessionProvider::Claude),
            ("codex", SessionProvider::Codex),
        ] {
            let add = |label: &str| {
                store
                    .add_provider_account(
                        AddProviderAccountParams {
                            provider: name.into(),
                            label: label.into(),
                        },
                        &root.path().join("accounts"),
                    )
                    .unwrap()
                    .id
            };
            let first = add("first");
            let second = add("second");
            let seed =
                |session_provider, account: Option<Uuid>| {
                    let mut session = crate::store::tests::make_test_session();
                    session.id = Uuid::new_v4();
                    session.status = SessionStatus::Completed;
                    session.provider = session_provider;
                    store.insert_session(&session).unwrap();
                    if let Some(account) = account {
                        store.conn.execute(
                        "INSERT INTO session_account_bindings VALUES (?1, ?2, ?3, 'launch')",
                        rusqlite::params![session.id.to_string(), account.to_string(), stamp],
                    ).unwrap();
                    }
                    session.id
                };
            let refusal = if provider == SessionProvider::Claude {
                seed_claude_refusal(&store, failed_at)
            } else {
                seed_exhausted_session(
                    &store,
                    SessionProvider::CodexAppServer,
                    "You've hit your usage limit.",
                    failed_at,
                    1,
                )
            };
            store
                .conn
                .execute(
                    "INSERT INTO session_account_bindings VALUES (?1, ?2, ?3, 'launch')",
                    rusqlite::params![refusal.to_string(), first.to_string(), stamp],
                )
                .unwrap();
            let peer = seed(provider, Some(first));
            let other = seed(provider, Some(second));
            let unbound = seed(provider, None);
            let held = |session| store.session_usage_limit_hold(session, now).unwrap();
            assert_eq!(held(peer).unwrap().session_id, refusal);
            assert_eq!(held(other), None);
            assert_eq!(held(unbound), None);

            store
                .conn
                .execute(
                    "INSERT INTO session_account_bindings VALUES (?1, ?2, ?3, 'operator_move')",
                    rusqlite::params![
                        refusal.to_string(),
                        second.to_string(),
                        now.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true),
                    ],
                )
                .unwrap();
            assert_eq!(held(peer).unwrap().session_id, refusal);
            assert_eq!(held(refusal), None);

            let reset = (now + Duration::days(5)).timestamp();
            let mut snapshot = ProviderRateLimitSnapshot::invalidated(provider, now);
            snapshot.status = Some("rejected".into());
            snapshot.windows.push(ProviderRateLimitWindow {
                window_key: "five_hour".into(),
                utilization: 1.0,
                resets_at_epoch: Some(reset),
            });
            store
                .upsert_provider_rate_limit_snapshot(&snapshot, Some(peer))
                .unwrap();
            assert_eq!(held(peer).unwrap().until.timestamp(), reset);
            assert_eq!(held(other), None);
            assert_eq!(held(unbound), None);
            let row: (String, String) = store.conn.query_row(
                "SELECT account_id, observed_session_id FROM provider_rate_limit_windows WHERE provider = ?1",
                [crate::store::row_mappers::session_provider_to_str(provider)],
                |row| Ok((row.get(0)?, row.get(1)?)),
            ).unwrap();
            assert_eq!(row, (first.to_string(), peer.to_string()));
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn usage_limit_failure_holds_dispatch_until_the_provider_retry_after() {
        let store = Store::open_in_memory().unwrap();
        let failed_at = Utc.with_ymd_and_hms(2026, 9, 4, 1, 36, 31).unwrap();
        let id = seed_exhausted_session(&store, SessionProvider::Codex, TEXT, failed_at, 1);

        let now = failed_at + Duration::hours(1);
        let hold = store
            .codex_usage_limit_hold(None, now)
            .unwrap()
            .expect("hold");
        assert_eq!(
            hold.until,
            Utc.with_ymd_and_hms(2026, 9, 7, 13, 5, 0).unwrap()
        );
        assert_eq!(hold.session_id, id);
        assert_eq!(hold.provider_text, TEXT, "exact provider text is kept");

        let after = Utc.with_ymd_and_hms(2026, 9, 7, 13, 6, 0).unwrap();
        assert_eq!(store.codex_usage_limit_hold(None, after).unwrap(), None);
    }

    /// #7010: `ClearProviderUsageHold` and an account change write
    /// `provider_rate_limits.invalidated_at.Codex`; a Codex refusal from before
    /// it holds nothing, a later one holds again.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn codex_hold_ends_at_the_providers_invalidation_cutoff() {
        let store = Store::open_in_memory().unwrap();
        let failed_at = Utc.with_ymd_and_hms(2026, 9, 4, 1, 36, 31).unwrap();
        let now = failed_at + Duration::hours(1);
        let id = seed_exhausted_session(&store, SessionProvider::Codex, TEXT, failed_at, 1);
        assert!(store.codex_usage_limit_hold(None, now).unwrap().is_some());

        store
            .invalidate_provider_rate_limits(
                SessionProvider::Codex,
                None,
                failed_at + Duration::minutes(5),
            )
            .unwrap();
        assert_eq!(store.codex_usage_limit_hold(None, now).unwrap(), None);
        assert_eq!(store.session_usage_limit_hold(id, now).unwrap(), None);

        // A refusal after the cutoff is a new exhaustion and holds again.
        let later = failed_at + Duration::minutes(30);
        let again = seed_exhausted_session(&store, SessionProvider::Codex, TEXT, later, 1);
        let hold = store
            .codex_usage_limit_hold(None, now)
            .unwrap()
            .expect("hold");
        assert_eq!(hold.session_id, again);
    }

    /// #7010: a Codex poll that reports `allowed` after the refusal clears it,
    /// as for Claude; a refusal after that observation holds.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn codex_hold_ends_at_a_newer_allowed_plan_window_observation() {
        use rsi_common::rpc::{ProviderRateLimitSnapshot, ProviderRateLimitWindow};
        let store = Store::open_in_memory().unwrap();
        let failed_at = Utc.with_ymd_and_hms(2026, 9, 4, 1, 36, 31).unwrap();
        let now = failed_at + Duration::hours(1);
        seed_exhausted_session(&store, SessionProvider::Codex, TEXT, failed_at, 1);
        let observe = |status: &str, at: DateTime<Utc>| {
            store
                .upsert_provider_rate_limit_snapshot(
                    &ProviderRateLimitSnapshot {
                        provider: SessionProvider::Codex,
                        status: Some(status.into()),
                        rate_limit_type: None,
                        overage_status: None,
                        is_using_overage: false,
                        observed_at: at,
                        windows: vec![ProviderRateLimitWindow {
                            window_key: "five_hour".into(),
                            utilization: 0.1,
                            resets_at_epoch: Some((at + Duration::hours(4)).timestamp()),
                        }],
                        stale_reason: None,
                    },
                    None,
                )
                .unwrap();
        };
        observe("allowed", failed_at - Duration::minutes(1));
        assert!(
            store.codex_usage_limit_hold(None, now).unwrap().is_some(),
            "an observation older than the refusal does not clear it"
        );
        observe("allowed", failed_at + Duration::minutes(10));
        assert_eq!(store.codex_usage_limit_hold(None, now).unwrap(), None);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn usage_limit_without_a_time_holds_for_a_bounded_growing_backoff() {
        let store = Store::open_in_memory().unwrap();
        let failed_at = Utc.with_ymd_and_hms(2026, 9, 4, 1, 36, 31).unwrap();
        let text = "You've hit your usage limit. Retry later.";
        seed_exhausted_session(&store, SessionProvider::CodexAppServer, text, failed_at, 3);
        let hold = store
            .codex_usage_limit_hold(None, failed_at + Duration::minutes(1))
            .unwrap()
            .expect("hold");
        assert_eq!(hold.until, failed_at + Duration::minutes(20));
        assert_eq!(
            store
                .codex_usage_limit_hold(None, failed_at + Duration::minutes(21))
                .unwrap(),
            None
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn other_providers_and_other_stop_reasons_never_hold() {
        let store = Store::open_in_memory().unwrap();
        let failed_at = Utc.with_ymd_and_hms(2026, 9, 4, 1, 36, 31).unwrap();
        seed_exhausted_session(&store, SessionProvider::Claude, TEXT, failed_at, 1);
        let other = seed_exhausted_session(&store, SessionProvider::Codex, TEXT, failed_at, 1);
        store
            .conn
            .execute(
                "UPDATE sessions SET stop_reason = 'provider_error:unclassified' WHERE id = ?1",
                rusqlite::params![other.to_string()],
            )
            .unwrap();
        assert_eq!(
            store
                .codex_usage_limit_hold(None, failed_at + Duration::minutes(1))
                .unwrap(),
            None
        );
    }

    const WEEKLY: &str =
        "You've hit your weekly limit \u{b7} resets Nov 16, 5am (America/Los_Angeles)";

    fn event(
        session_id: Uuid,
        sequence: i32,
        content: &str,
        at: DateTime<Utc>,
    ) -> ConversationEvent {
        ConversationEvent {
            id: 0,
            session_id,
            sequence,
            event_type: EventType::Message,
            role: Some(Role::Assistant),
            content: content.into(),
            tool_name: None,
            tool_input: None,
            created_at: at,
            offload_id: None,
            tool_use_id: None,
            metadata: None,
        }
    }

    fn claude_session(store: &Store, status: SessionStatus, stop: Option<&str>) -> Uuid {
        let mut session = crate::store::tests::make_test_session();
        session.id = Uuid::new_v4();
        session.provider = SessionProvider::Claude;
        session.status = status;
        session.stop_reason = stop.map(String::from);
        store.insert_session(&session).unwrap();
        session.id
    }

    /// The Claude CLI's refusal of a turn on an exhausted account, as stored.
    fn seed_claude_refusal(store: &Store, failed_at: DateTime<Utc>) -> Uuid {
        let id = claude_session(
            store,
            SessionStatus::Failed,
            Some(PROVIDER_USAGE_LIMIT_STOP_REASON),
        );
        store
            .insert_event(&event(id, 10, WEEKLY, failed_at))
            .unwrap();
        id
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn legacy_claude_overage_window_uses_the_source_sessions_fable_refusal() {
        let store = Store::open_in_memory().unwrap();
        let now = Utc.with_ymd_and_hms(2026, 11, 24, 0, 19, 32).unwrap();
        let reset = DateTime::from_timestamp(now.timestamp() + 3600, 0).unwrap();
        let seed = |model: &str, refused| {
            let mut row = crate::store::tests::make_test_session();
            row.id = Uuid::new_v4();
            row.provider = SessionProvider::Claude;
            row.model = Some(model.into());
            row.updated_at = now;
            if refused {
                row.status = SessionStatus::Failed;
                row.stop_reason = Some(PROVIDER_USAGE_LIMIT_STOP_REASON.into());
            }
            store.insert_session(&row).unwrap();
            row.id
        };
        let source = seed("claude-fable-5-2", true);
        let fable = seed("claude-fable-5-1", false);
        let opus = seed("claude-opus-5-5", false);
        store
            .insert_event(&event(
                source,
                1,
                "You've hit your Fable limit · resets 7pm (America/Los_Angeles)",
                now,
            ))
            .unwrap();
        let record = |session, info: serde_json::Value| {
            let mut snapshot = crate::provider_exhaustion::rate_limit_snapshot(
                SessionProvider::Claude,
                "rate_limit_event",
                &serde_json::json!({"rate_limit_info": info}),
            )
            .unwrap();
            snapshot.observed_at = now;
            store
                .upsert_provider_rate_limit_snapshot(&snapshot, Some(session))
                .unwrap();
        };
        record(
            source,
            serde_json::json!({
                "status": "rejected", "rateLimitType": "seven_day_overage_included",
                "resetsAt": reset.timestamp()
            }),
        );
        record(
            opus,
            serde_json::json!({
                "status": "allowed", "rateLimitType": "seven_day", "overageStatus": "allowed",
                "unifiedWindows": {"seven_day": {"utilization": 0.65}}
            }),
        );

        assert_eq!(
            store
                .session_usage_limit_hold(fable, now)
                .unwrap()
                .map(|hold| hold.until),
            Some(reset)
        );
        assert_eq!(store.session_usage_limit_hold(opus, now).unwrap(), None);
        assert_eq!(store.claude_usage_limit_hold(None, now).unwrap(), None);

        store
            .scope_claude_overage_observation(source, now, ModelFamily::Fable)
            .unwrap();
        let snapshot = store
            .load_provider_rate_limit_snapshots()
            .unwrap()
            .pop()
            .unwrap();
        assert!(snapshot.windows.iter().any(|window| {
            window.window_key == "seven_day_overage_included_fable" && window.utilization == 1.0
        }));
        assert_eq!(
            store
                .session_usage_limit_hold(fable, now)
                .unwrap()
                .map(|hold| hold.until),
            Some(reset)
        );
        assert_eq!(store.session_usage_limit_hold(opus, now).unwrap(), None);
        store
            .invalidate_provider_rate_limits(
                SessionProvider::Claude,
                None,
                now + Duration::seconds(1),
            )
            .unwrap();
        assert_eq!(
            store
                .session_usage_limit_hold(fable, now + Duration::seconds(1))
                .unwrap(),
            None
        );
    }

    /// The observed rejected `rate_limit_info` (no `unifiedWindows`).
    fn record_rejected_window(store: &Store, resets_at: i64, observed: Uuid) {
        let rejected = serde_json::json!({"rate_limit_info": {"status": "rejected",
            "resetsAt": resets_at, "rateLimitType": "seven_day", "overageStatus": "rejected",
            "overageDisabledReason": "org_level_disabled", "isUsingOverage": false}});
        let snapshot = crate::provider_exhaustion::rate_limit_snapshot(
            SessionProvider::Claude,
            "rate_limit_event",
            &rejected,
        )
        .unwrap();
        store
            .upsert_provider_rate_limit_snapshot(&snapshot, Some(observed))
            .unwrap();
    }

    /// #6860 acceptance 1: one refused turn holds every Claude session on the
    /// account; the rejected window holds it exactly to `resetsAt`.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn a_claude_refusal_holds_every_claude_session_until_the_window_reset() {
        let store = Store::open_in_memory().unwrap();
        let failed_at = Utc.with_ymd_and_hms(2026, 11, 11, 22, 51, 0).unwrap();
        let now = failed_at + Duration::minutes(1);
        let seat = seed_claude_refusal(&store, failed_at);
        let other = claude_session(&store, SessionStatus::Completed, Some("success"));

        // No reset known yet: the bounded backoff.
        let hold = store
            .session_usage_limit_hold(other, now)
            .unwrap()
            .expect("held");
        assert_eq!(hold.until, failed_at + Duration::minutes(5));
        assert_eq!(
            (hold.session_id, hold.provider_text.as_str()),
            (seat, WEEKLY)
        );

        record_rejected_window(&store, 1_794_834_000, seat);
        let reset = Utc.with_ymd_and_hms(2026, 11, 16, 13, 0, 0).unwrap();
        for session in [seat, other] {
            let hold = store.session_usage_limit_hold(session, now).unwrap();
            assert_eq!(hold.map(|hold| hold.until), Some(reset));
        }
        assert_eq!(
            store
                .session_usage_limit_hold(other, reset + Duration::seconds(1))
                .unwrap(),
            None,
            "delivered after the reset"
        );
        let mut codex = crate::store::tests::make_test_session();
        codex.id = Uuid::new_v4();
        codex.provider = SessionProvider::Codex;
        store.insert_session(&codex).unwrap();
        assert_eq!(store.session_usage_limit_hold(codex.id, now).unwrap(), None);
    }

    /// #6860: an account change (#4023) or a newer `allowed` observation of
    /// the account clears the hold a Claude refusal derived.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn an_account_change_or_a_newer_allowed_observation_clears_the_claude_hold() {
        let failed_at = Utc.with_ymd_and_hms(2026, 11, 11, 22, 51, 0).unwrap();
        let now = failed_at + Duration::minutes(1);
        let store = Store::open_in_memory().unwrap();
        seed_claude_refusal(&store, failed_at);
        assert!(store.claude_usage_limit_hold(None, now).unwrap().is_some());
        store
            .invalidate_provider_rate_limits(
                SessionProvider::Claude,
                None,
                failed_at + Duration::seconds(1),
            )
            .unwrap();
        assert_eq!(store.claude_usage_limit_hold(None, now).unwrap(), None);

        let store = Store::open_in_memory().unwrap();
        let seat = seed_claude_refusal(&store, failed_at);
        let allowed = serde_json::json!({"rate_limit_info": {"status": "allowed",
            "unifiedWindows": {"seven_day": {"utilization": 0.0, "resetsAt": 1_794_884_400_i64}}}});
        let snapshot = crate::provider_exhaustion::rate_limit_snapshot(
            SessionProvider::Claude,
            "rate_limit_event",
            &allowed,
        )
        .unwrap();
        store
            .upsert_provider_rate_limit_snapshot(&snapshot, Some(seat))
            .unwrap();
        assert_eq!(store.claude_usage_limit_hold(None, now).unwrap(), None);
    }

    /// #6881: a rejected event without `resetsAt` holds every Claude session
    /// for a bounded life from its observation (the clock is injected), and a
    /// newer allowed observation clears it at once.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn a_reset_less_rejected_window_holds_for_a_bounded_life_6881() {
        let observed_at = Utc.with_ymd_and_hms(2026, 11, 12, 6, 0, 0).unwrap();
        let store = Store::open_in_memory().unwrap();
        let session = claude_session(&store, SessionStatus::Completed, Some("success"));
        let record = |data: serde_json::Value| {
            let mut snapshot = crate::provider_exhaustion::rate_limit_snapshot(
                SessionProvider::Claude,
                "rate_limit_event",
                &data,
            )
            .unwrap();
            snapshot.observed_at = observed_at;
            store
                .upsert_provider_rate_limit_snapshot(&snapshot, Some(session))
                .unwrap();
        };
        record(serde_json::json!({"rate_limit_info": {
            "status": "rejected", "rateLimitType": "seven_day"}}));
        let bound = observed_at + rsi_common::provider_resources::RESET_LESS_WINDOW_HOLD;
        for at in [observed_at, bound - Duration::seconds(1)] {
            let hold = store.session_usage_limit_hold(session, at).unwrap();
            assert_eq!(hold.map(|hold| hold.until), Some(bound));
        }
        assert_eq!(
            store.session_usage_limit_hold(session, bound).unwrap(),
            None
        );
        assert_eq!(
            store
                .session_usage_limit_hold(session, bound + Duration::hours(6))
                .unwrap(),
            None
        );

        // A newer allowed observation clears the reset-less hold at once.
        record(serde_json::json!({"rate_limit_info": {"status": "allowed",
            "unifiedWindows": {"seven_day": {"utilization": 0.1}}}}));
        assert_eq!(
            store
                .session_usage_limit_hold(session, observed_at)
                .unwrap(),
            None
        );
    }

    /// #6900: an exhausted window holds a Claude session only while the same
    /// snapshot says overage is refused or says nothing about it; overage
    /// `allowed` or in use holds nothing (the clock is injected).
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn an_exhausted_window_with_overage_allowed_holds_nothing_6900() {
        let observed_at = Utc.with_ymd_and_hms(2026, 11, 12, 6, 0, 0).unwrap();
        let reset = observed_at + Duration::days(3);
        let now = observed_at + Duration::hours(1);
        let store = Store::open_in_memory().unwrap();
        let session = claude_session(&store, SessionStatus::Completed, Some("success"));
        let record = |overage: serde_json::Value| {
            let mut info = serde_json::json!({"status": "allowed",
                "rateLimitType": "seven_day",
                "unifiedWindows": {"seven_day": {"utilization": 1.0,
                    "resetsAt": reset.timestamp()}}});
            info.as_object_mut()
                .unwrap()
                .extend(overage.as_object().unwrap().clone());
            let mut snapshot = crate::provider_exhaustion::rate_limit_snapshot(
                SessionProvider::Claude,
                "rate_limit_event",
                &serde_json::json!({ "rate_limit_info": info }),
            )
            .unwrap();
            snapshot.observed_at = observed_at;
            store
                .upsert_provider_rate_limit_snapshot(&snapshot, Some(session))
                .unwrap();
            store
                .session_usage_limit_hold(session, now)
                .unwrap()
                .map(|hold| hold.until)
        };
        assert_eq!(
            record(serde_json::json!({"overageStatus": "allowed"})),
            None
        );
        assert_eq!(record(serde_json::json!({"isUsingOverage": true})), None);
        assert_eq!(
            record(serde_json::json!({"overageStatus": "rejected"})),
            Some(reset)
        );
        assert_eq!(record(serde_json::json!({})), Some(reset));
    }

    /// #6860 acceptance 3: the wake delivered into the refused turn is re-armed
    /// at the reset, not retired; a wake an earlier real turn consumed and a
    /// still-armed wake are untouched; the refusal is not provider output.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn the_wake_a_usage_limit_refusal_consumed_is_rearmed_at_the_reset() {
        use rsi_common::types::{Recurrence, ScheduleSpec, ScheduledJob, WakeMode};
        let store = Store::open_in_memory().unwrap();
        let now = Utc.with_ymd_and_hms(2026, 11, 11, 23, 0, 0).unwrap();
        let worked = now - Duration::minutes(10);
        let delivered = now - Duration::seconds(30);
        let session = seed_claude_refusal(&store, delivered + Duration::seconds(1));
        store
            .insert_event(&event(session, 5, "All checks are clean.", worked))
            .unwrap();
        assert_eq!(
            store.last_provider_output_at(session).unwrap(),
            Some(worked),
            "the refusal is not provider output"
        );
        let reset = now + Duration::hours(30);
        record_rejected_window(&store, reset.timestamp(), session);
        let job = |fired: Option<DateTime<Utc>>, enabled: bool| ScheduledJob {
            id: Uuid::new_v4(),
            name: "merge-queue-outcome".into(),
            message: "published".into(),
            schedule: ScheduleSpec {
                recurrence: Recurrence::Once,
                anchor: worked,
            },
            last_fired_at: fired,
            next_fire_at: fired.unwrap_or(now),
            enabled,
            working_dir: None,
            provider: None,
            model: None,
            project_id: None,
            created_at: worked,
            updated_at: worked,
            wake_mode: WakeMode::Resume,
            wake_session_id: Some(session),
        };
        let refused = job(Some(delivered), false);
        let consumed = job(Some(worked - Duration::minutes(1)), false);
        let armed = job(None, true);
        for row in [&refused, &consumed, &armed] {
            store.insert_scheduled_job(row).unwrap();
        }

        assert_eq!(
            store
                .rearm_wakes_refused_by_usage_limit(session, now)
                .unwrap(),
            vec![refused.id]
        );
        let row = store.get_scheduled_job(&refused.id).unwrap().unwrap();
        assert!(row.enabled, "re-armed, not retired");
        assert_eq!(row.next_fire_at, reset);
        assert!(
            !store
                .get_scheduled_job(&consumed.id)
                .unwrap()
                .unwrap()
                .enabled
        );
        assert_eq!(
            store
                .get_scheduled_job(&armed.id)
                .unwrap()
                .unwrap()
                .next_fire_at,
            now
        );
        assert!(
            store
                .rearm_wakes_refused_by_usage_limit(session, now)
                .unwrap()
                .is_empty(),
            "idempotent"
        );
        let finished = claude_session(&store, SessionStatus::Completed, Some("success"));
        // The watch re-delivery give-up waits on the refused tip, not the other.
        assert!(store.refused_for_usage_limit(session).unwrap());
        assert!(!store.refused_for_usage_limit(finished).unwrap());
        assert!(
            store
                .rearm_wakes_refused_by_usage_limit(finished, now)
                .unwrap()
                .is_empty()
        );
    }
}
