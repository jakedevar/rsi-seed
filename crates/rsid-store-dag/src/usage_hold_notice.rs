//! hub #7223: a provider usage-limit hold (#572, #6860) is a fleet-wide fact,
//! and it must be heard without a model turn. While a hold is in force the
//! daemon itself keeps exactly ONE operator to-do per held provider (the
//! account-switch steps and the reset time), and the health check reports the
//! same hold as ONE condition per provider rather than one per held session.
//!
//! Everything derives from [`Store::claude_usage_limit_hold`] and
//! [`Store::codex_usage_limit_hold`], the predicates that already gate every
//! automated continuation, so an account change or `ClearProviderUsageHold`
//! (which write `provider_rate_limits.invalidated_at.<provider>`) ends the hold
//! and the next [`Store::reconcile_provider_usage_hold_todos`] closes the item.
//! No schema change; a restart rebuilds the same answer from the same rows.

use chrono::{DateTime, SecondsFormat, Utc};
use rsi_common::types::SessionProvider;

use super::Store;
use crate::error::Result;
use rsid_store::provider_exhaustion::UsageLimitHold;

/// Key prefix of the daemon-written to-do (`<prefix><provider>:<stamp>`).
pub const USAGE_HOLD_TODO_PREFIX: &str = "provider-usage-hold:";
/// Most urgent: nothing else on the account moves until the operator acts or
/// the window resets.
const TODO_PRIORITY: u8 = 1;
const TODO_MAX_TEXT: usize = 700;

/// One provider account's engaged usage-limit hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FleetUsageHold {
    pub provider: SessionProvider,
    pub hold: UsageLimitHold,
}

/// A held provider's name as the daemon spells it (`Claude`, `Codex`).
fn provider_label(provider: SessionProvider) -> &'static str {
    match provider {
        SessionProvider::Codex => "Codex",
        _ => "Claude",
    }
}

impl FleetUsageHold {
    /// The provider's name as the daemon spells it (`Claude`, `Codex`).
    #[must_use]
    pub fn provider_name(&self) -> &'static str {
        provider_label(self.provider)
    }

    /// What the hold stops. The operator's explicit Continue is never held.
    /// Manager seats are never moved to another provider (the operator's
    /// standing directive); a new P1 Issue-worker launch falls back to an
    /// allowed OpenRouter launch and each one is listed on the to-do (hub #7223).
    #[must_use]
    pub fn effect(&self) -> String {
        format!(
            "every automated continuation of a {name} session on this host is held: scheduled \
             and predicate wakes, terminal watches, mail delivery, manager seats and topology \
             launches. New non-P1 launches on {name} are refused; a new P1 Issue-worker launch \
             falls back to an allowed OpenRouter launch, listed below. Manager seats stay on \
             {name}: switch accounts to resume them",
            name = self.provider_name()
        )
    }

    /// How the operator ends the hold early, exact keys and commands.
    #[must_use]
    pub fn switch_steps(&self) -> String {
        let login = match self.provider {
            SessionProvider::Codex => "run `codex login` with the other account",
            _ => "run `claude` then `/login` with the other account",
        };
        format!(
            "To switch accounts: {login}, then clear the hold with <Space>hu (:provider-clear-hold) \
             in the TUI or `seed-rpc ClearProviderUsageHold --params '{{\"provider\":\"{}\"}}'`. \
             Otherwise held work resumes by itself at the reset time",
            self.provider_name()
        )
    }

    /// The reset time, second precision.
    #[must_use]
    pub fn reset_at(&self) -> String {
        self.hold.until.to_rfc3339_opts(SecondsFormat::Secs, true)
    }

    /// One health-condition detail line: reset, effect and steps, no account
    /// identity and no session id.
    #[must_use]
    pub fn health_detail(&self) -> String {
        format!(
            "reset_at={} effect={} look_at={}",
            self.reset_at(),
            self.effect(),
            self.switch_steps()
        )
    }
}

fn clip(text: String) -> String {
    if text.len() <= TODO_MAX_TEXT {
        return text;
    }
    let mut end = TODO_MAX_TEXT;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

#[rsid_store_ext::store_ext(UsageHoldNoticeStore)]
impl Store {
    /// Every provider usage-limit hold in force at `now`, at most one per
    /// provider account (Claude, then Codex): the fleet-wide condition, not
    /// the per-session view of `session_usage_limit_hold`.
    ///
    /// # Errors
    /// A persistence error.
    pub fn fleet_usage_limit_holds(&self, now: DateTime<Utc>) -> Result<Vec<FleetUsageHold>> {
        let mut holds = Vec::new();
        if let Some(hold) = self.claude_usage_limit_hold(None, now)? {
            holds.push(FleetUsageHold {
                provider: SessionProvider::Claude,
                hold,
            });
        }
        if let Some(hold) = self.codex_usage_limit_hold(None, now)? {
            holds.push(FleetUsageHold {
                provider: SessionProvider::Codex,
                hold,
            });
        }
        Ok(holds)
    }

    /// Scheduler pass, no model call: for each held provider keep exactly one
    /// open operator-scope to-do; close the item of every provider whose hold
    /// has ended (reset, account change, `ClearProviderUsageHold`). Returns the
    /// number of items opened or closed. A to-do the operator closed by hand
    /// stays closed for that episode (the replay under its key is refused and
    /// ignored); a later episode has a new key.
    ///
    /// # Errors
    /// A persistence error reading the holds or the open items.
    pub fn reconcile_provider_usage_hold_todos(&self, now: DateTime<Utc>) -> Result<usize> {
        let holds = self.fleet_usage_limit_holds(now)?;
        let open = self.operator_todo_open_system_keys(USAGE_HOLD_TODO_PREFIX)?;
        let mut changed = 0;
        for key in &open {
            let provider = key
                .strip_prefix(USAGE_HOLD_TODO_PREFIX)
                .and_then(|rest| rest.split_once(':'))
                .map_or("", |(provider, _)| provider);
            if holds.iter().any(|held| held.provider_name() == provider) {
                continue;
            }
            self.operator_todo_system_resolve(
                key,
                "resolved: the provider usage-limit hold ended (reset, account change or cleared)",
            )?;
            changed += 1;
        }
        for held in &holds {
            let prefix = format!("{USAGE_HOLD_TODO_PREFIX}{}:", held.provider_name());
            if open.iter().any(|key| key.starts_with(&prefix)) {
                continue;
            }
            let key = format!("{prefix}{}", now.format("%Y%m%dT%H%M%SZ"));
            let title = format!(
                "{} usage limit reached: automated work on this account is held until {}",
                held.provider_name(),
                held.reset_at()
            );
            let how = clip(format!("{}. Held: {}", held.switch_steps(), held.effect()));
            match self.operator_todo_system_notice(&key, None, &title, &how, TODO_PRIORITY) {
                Ok(_) => changed += 1,
                Err(error) => {
                    tracing::warn!(%error, key, "provider usage-hold to-do not written");
                }
            }
        }
        Ok(changed)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use chrono::{Duration, TimeZone};
    use rsi_common::types::{ConversationEvent, EventType, Role, SessionStatus};
    use uuid::Uuid;

    use rsid_store::store_support::provider_defaults::PROVIDER_USAGE_LIMIT_STOP_REASON;

    const TEXT: &str = "You've hit your limit \u{b7} resets Nov 17, 3am (UTC)";

    fn refused_claude_session(store: &Store, failed_at: DateTime<Utc>) -> Uuid {
        let mut session = rsid_store::test_support::make_test_session();
        session.id = Uuid::new_v4();
        session.provider = SessionProvider::Claude;
        session.status = SessionStatus::Failed;
        session.stop_reason = Some(PROVIDER_USAGE_LIMIT_STOP_REASON.into());
        session.updated_at = failed_at;
        store.insert_session(&session).unwrap();
        store
            .insert_event(&ConversationEvent {
                id: 0,
                session_id: session.id,
                sequence: 1,
                event_type: EventType::Message,
                role: Some(Role::Assistant),
                content: TEXT.into(),
                tool_name: None,
                tool_input: None,
                created_at: failed_at,
                offload_id: None,
                tool_use_id: None,
                metadata: None,
            })
            .unwrap();
        session.id
    }

    fn open_hold_todos(store: &Store) -> Vec<rsi_common::operator_todos::OperatorTodoV1> {
        store
            .operator_todo_list(None)
            .unwrap()
            .open
            .into_iter()
            .filter(|todo| todo.todo_key.starts_with(USAGE_HOLD_TODO_PREFIX))
            .collect()
    }

    /// hub #7223: an engaged hold raises exactly one to-do with the reset and
    /// the switch steps, a replay raises nothing, and the end of the hold closes it.
    #[test]
    fn an_engaged_hold_keeps_one_todo_and_its_end_closes_it() {
        let store = Store::open_in_memory().unwrap();
        let failed_at = Utc.with_ymd_and_hms(2026, 11, 15, 8, 59, 0).unwrap();
        let now = failed_at + Duration::minutes(2);
        assert_eq!(store.reconcile_provider_usage_hold_todos(now).unwrap(), 0);
        assert!(open_hold_todos(&store).is_empty());

        refused_claude_session(&store, failed_at);
        let holds = store.fleet_usage_limit_holds(now).unwrap();
        assert_eq!(holds.len(), 1, "one condition per provider");
        assert_eq!(store.reconcile_provider_usage_hold_todos(now).unwrap(), 1);
        // Still inside the hold (its end is the provider text or the backoff
        // floor, not a fixed offset): a replay opens and closes nothing.
        let until = holds[0].hold.until;
        for at in [now + (until - now) / 2, until - Duration::seconds(1)] {
            assert_eq!(store.reconcile_provider_usage_hold_todos(at).unwrap(), 0);
        }
        let todos = open_hold_todos(&store);
        assert_eq!(todos.len(), 1, "exactly one open to-do");
        let todo = &todos[0];
        assert_eq!(todo.priority, 1);
        assert!(todo.title.contains("Claude") && todo.title.contains(&holds[0].reset_at()));
        assert!(todo.how.contains("ClearProviderUsageHold"));
        assert!(todo.how.contains("/login"));
        // hub #7223 part 2: the fallback is for new P1 Issue workers only;
        // manager seats stay on their provider (the text is not clipped).
        assert!(
            todo.how.contains("new P1 Issue-worker launch"),
            "{}",
            todo.how
        );
        assert!(
            todo.how.ends_with("switch accounts to resume them"),
            "{}",
            todo.how
        );

        // An account change invalidates the provider's rate limits: the hold
        // ends, the to-do closes, nothing else is opened.
        store
            .invalidate_provider_rate_limits(
                SessionProvider::Claude,
                None,
                failed_at + Duration::minutes(10),
            )
            .unwrap();
        assert_eq!(store.reconcile_provider_usage_hold_todos(now).unwrap(), 1);
        assert!(open_hold_todos(&store).is_empty());
        assert_eq!(store.reconcile_provider_usage_hold_todos(now).unwrap(), 0);
    }

    /// The hold ends by itself at the reset: the to-do closes with no operator
    /// action, and a later episode opens a new one.
    #[test]
    fn a_hold_that_expires_closes_its_todo_and_a_new_episode_opens_another() {
        let store = Store::open_in_memory().unwrap();
        let failed_at = Utc.with_ymd_and_hms(2026, 11, 15, 8, 59, 0).unwrap();
        refused_claude_session(&store, failed_at);
        let now = failed_at + Duration::minutes(1);
        store.reconcile_provider_usage_hold_todos(now).unwrap();
        assert_eq!(open_hold_todos(&store).len(), 1);

        let until = store.fleet_usage_limit_holds(now).unwrap()[0].hold.until;
        let after = until + Duration::minutes(1);
        assert_eq!(store.reconcile_provider_usage_hold_todos(after).unwrap(), 1);
        assert!(open_hold_todos(&store).is_empty());

        let second = after + Duration::hours(1);
        refused_claude_session(&store, second);
        assert_eq!(
            store
                .reconcile_provider_usage_hold_todos(second + Duration::seconds(5))
                .unwrap(),
            1
        );
        assert_eq!(open_hold_todos(&store).len(), 1);
    }
}
