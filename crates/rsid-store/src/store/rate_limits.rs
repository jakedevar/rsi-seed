//! Account-level provider rate-limit window persistence (V99, P1-B).
//!
//! The Claude CLI emits a `rate_limit_event` carrying the account's plan-window
//! utilization. RSI dropped it on the stream loop's catch-all arm, which meant
//! the single highest-value signal for a multi-session manager — "how much of
//! my plan window is left before I launch ten more agents?" — was never
//! visible anywhere.

use super::Store;
use super::row_mappers::{session_provider_to_str, str_to_session_provider};
use crate::error::{DaemonError, Result};
use crate::provider_exhaustion::persistence::{self, rate_limit_setting_key};
use chrono::{DateTime, Utc};
use rsi_common::model_utils::ModelFamily;
use rsi_common::rpc::ProviderRateLimitSnapshot;
use rsi_common::types::SessionProvider;
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use uuid::Uuid;

/// Baseline source of the Codex login probe. The plan-window poll fingerprints the
/// same account from a different identity field (an e-mail), so the two sources
/// keep separate baselines.
pub const CODEX_AUTH_ACCOUNT_SOURCE: &str = "auth";

/// Opaque account-observation state of one provider (digests and cutoff only,
/// no `Debug`); equal values mean no observer wrote since the first was taken.
#[derive(Clone, PartialEq, Eq)]
pub struct ProviderRateLimitGeneration {
    provider: SessionProvider,
    account: Option<Uuid>,
    invalidated_at: Option<String>,
    poll_baseline: Option<String>,
    auth_baseline: Option<String>,
}

/// How a fenced plan-window write ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FencedPollWrite {
    /// Written; `invalidated` is whether the account reconcile invalidated.
    Stored { invalidated: bool },
    /// An account observation or invalidation intervened; nothing was written.
    Superseded,
}

/// Wakes parked for a provider window that no manager episode owns. The
/// `kind LIKE` literal lets the provider-window partial index serve the subquery (#6423).
pub(crate) const UNMANAGED_HOLD_WAKES_SQL: &str =
    "SELECT id, json_extract(schedule_json,'$.provider_window_hold'), wake_session_id FROM scheduled_jobs j
     WHERE enabled=1 AND json_valid(schedule_json)
       AND json_extract(schedule_json,'$.provider_window_hold') IS NOT NULL
       AND j.id NOT IN (SELECT json_extract(e.payload_json,'$.id') FROM harness_manager_v2_events e
         WHERE e.kind LIKE 'provider_window_%' AND e.kind='provider_window_work'
           AND json_extract(e.payload_json,'$.kind')='wake'
           AND json_extract(e.payload_json,'$.id') IS NOT NULL)";

pub(super) fn login_provider(provider: SessionProvider) -> Option<&'static str> {
    match provider {
        SessionProvider::Claude => Some("claude"),
        SessionProvider::Codex | SessionProvider::CodexAppServer => Some("codex"),
        _ => None,
    }
}

impl Store {
    pub fn resolve_rate_limit_account(
        &self,
        provider: SessionProvider,
        account: Option<Uuid>,
    ) -> Result<Option<Uuid>> {
        let Some(account) = account else {
            return Ok(None);
        };
        let is_default: Option<bool> = self
            .conn
            .query_row(
                "SELECT is_default FROM provider_accounts
             WHERE id = ?1 AND provider = ?2 AND tombstoned_at IS NULL",
                params![account.to_string(), login_provider(provider)],
                |row| row.get(0),
            )
            .optional()?;
        match is_default {
            Some(true) => Ok(None),
            Some(false) => Ok(Some(account)),
            None => Err(DaemonError::InvalidParam(
                "Provider account is unavailable".into(),
            )),
        }
    }

    pub(super) fn session_rate_limit_account(
        &self,
        provider: SessionProvider,
        session: Uuid,
    ) -> Result<Option<Uuid>> {
        let Some(provider) = login_provider(provider) else {
            return Ok(None);
        };
        let account: Option<String> = self
            .conn
            .query_row(
                "SELECT CASE WHEN a.provider = ?2 AND a.is_default = 0 THEN b.account_id END
             FROM session_account_bindings b JOIN provider_accounts a ON a.id = b.account_id
             WHERE b.session_id = ?1 ORDER BY b.bound_at DESC LIMIT 1",
                params![session.to_string(), provider],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        account
            .map(|id| Uuid::parse_str(&id).map_err(|_| rusqlite::Error::InvalidQuery.into()))
            .transpose()
    }

    /// Invalidate old telemetry without deleting account history. Internal state,
    /// not an operator setting; the operator uses ClearProviderUsageHold.
    pub fn invalidate_provider_rate_limits(
        &self,
        provider: SessionProvider,
        account: Option<Uuid>,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<()> {
        let key =
            rate_limit_setting_key("invalidated_at", session_provider_to_str(provider), account);
        let previous = self.get_daemon_setting(&key)?;
        if previous
            .as_deref()
            .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
            .is_some_and(|at| at >= now)
        {
            return Ok(());
        }
        self.set_daemon_setting(
            &key,
            &now.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true),
        )
    }

    /// Compare opaque account fingerprints across probes and daemon restarts.
    /// The first identifiable account establishes a baseline; missing identity
    /// must never clear a known hold. No personal account fields are persisted.
    pub fn observe_provider_rate_limit_account(
        &self,
        provider: SessionProvider,
        account: Option<Uuid>,
        fingerprint: &str,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool> {
        self.observe_provider_rate_limit_account_source(provider, account, None, fingerprint, now)
    }

    /// As [`Self::observe_provider_rate_limit_account`], with the baseline kept
    /// per observation `source`. Two sources fingerprint the same account from
    /// different identity fields, so each is compared only with its own previous
    /// value (comparing across them would read as a switch on every alternation);
    /// a change seen by either one invalidates the provider's windows.
    pub fn observe_provider_rate_limit_account_source(
        &self,
        provider: SessionProvider,
        account: Option<Uuid>,
        source: Option<&str>,
        fingerprint: &str,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool> {
        self.observe_provider_rate_limit_account_paired(
            provider,
            account,
            source,
            fingerprint,
            &[],
            now,
        )
    }

    /// As [`Self::observe_provider_rate_limit_account_source`], for a source that
    /// can name what the OTHER sources will fingerprint for the account it just
    /// saw. `paired` lists `(source, fingerprint)` in those sources' own
    /// namespaces; the invalidating call stores them as the one handled switch
    /// (`provider_rate_limits.switch_handled.<provider>`, digests only).
    ///
    /// A switch is otherwise detected by each source in turn, and a second
    /// invalidation would hide the new account's genuine windows that the first
    /// source already stored. A source suppresses its invalidation only when its
    /// new fingerprint equals the one the handled switch was paired with, which
    /// is proof of the same transition rather than of elapsed time: a later
    /// switch to a third account never matches, so it still invalidates. The
    /// pairing is consumed on use, replaced by the next invalidation, and absent
    /// for a legacy baseline, a source that could not read its own identity or a
    /// pair that is unknown: every such case invalidates (a spurious
    /// invalidation only re-reads the windows; a wrong suppression would keep
    /// an old account's state). Returns whether this call invalidated.
    pub fn observe_provider_rate_limit_account_paired(
        &self,
        provider: SessionProvider,
        account: Option<Uuid>,
        source: Option<&str>,
        fingerprint: &str,
        paired: &[(Option<&str>, &str)],
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let invalidate = self.observe_account_in_transaction(
            provider,
            account,
            source,
            fingerprint,
            paired,
            now,
        )?;
        tx.commit()?;
        Ok(invalidate)
    }

    /// The body of [`Self::observe_provider_rate_limit_account_paired`]; the
    /// caller owns the open write transaction.
    fn observe_account_in_transaction(
        &self,
        provider: SessionProvider,
        account: Option<Uuid>,
        source: Option<&str>,
        fingerprint: &str,
        paired: &[(Option<&str>, &str)],
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool> {
        let key = Self::account_baseline_key(provider, account, source);
        let handled_key =
            rate_limit_setting_key("switch_handled", session_provider_to_str(provider), account);
        let previous = self.get_daemon_setting(&key)?;
        let switched = previous.as_deref().is_some_and(|old| old != fingerprint);
        let name = Self::account_source_name(source);
        let mut handled: std::collections::BTreeMap<String, String> = self
            .get_daemon_setting(&handled_key)?
            .and_then(|json| serde_json::from_str(&json).ok())
            .unwrap_or_default();
        let same_switch = switched
            && handled
                .get(name)
                .is_some_and(|paired| paired == fingerprint);
        let invalidate = switched && !same_switch;
        if same_switch {
            handled.remove(name);
        }
        if invalidate {
            self.invalidate_provider_rate_limits(provider, account, now)?;
            handled = paired
                .iter()
                .filter(|(other, _)| Self::account_source_name(*other) != name)
                .map(|(other, paired)| {
                    (
                        Self::account_source_name(*other).to_string(),
                        (*paired).to_string(),
                    )
                })
                .collect();
        }
        if same_switch || invalidate {
            self.set_daemon_setting(&handled_key, &serde_json::to_string(&handled)?)?;
        }
        if previous.as_deref() != Some(fingerprint) {
            self.set_daemon_setting(&key, fingerprint)?;
        }
        self.reconcile_account_row_state(
            provider,
            account,
            source,
            previous.as_deref().unwrap_or(fingerprint),
            fingerprint,
            now,
        )?;
        Ok(invalidate)
    }

    /// #8334: `mismatch` compares each source with its own registered fingerprint (a digest), never the row's single one.
    fn reconcile_account_row_state(
        &self,
        provider: SessionProvider,
        account: Option<Uuid>,
        source: Option<&str>,
        baseline: &str,
        fingerprint: &str,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<()> {
        let Some(login) = login_provider(provider) else {
            return Ok(());
        };
        let row: Option<(String, Option<String>, String)> = self
            .conn
            .query_row(
                "SELECT id, fingerprint, state FROM provider_accounts
                 WHERE provider = ?1 AND (id = ?2 OR (?2 IS NULL AND is_default = 1))
                   AND tombstoned_at IS NULL",
                params![login, account.map(|id| id.to_string())],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((row_id, row_fingerprint, state)) = row else {
            return Ok(());
        };
        let registered_key = Self::account_registered_key(provider, account, source);
        let mut registered = self.get_daemon_setting(&registered_key)?;
        if registered.is_none() {
            let adopted = if state != "mismatch" {
                Some(baseline)
            } else {
                row_fingerprint.as_deref().filter(|row| *row == fingerprint)
            };
            if let Some(adopted) = adopted {
                self.set_daemon_setting(&registered_key, adopted)?;
                registered = Some(adopted.to_string());
            }
        }
        let next = match registered.as_deref() {
            Some(registered) if registered != fingerprint => "mismatch",
            Some(_) if state == "mismatch" => {
                if self.other_source_mismatches(provider, account, source)? {
                    "mismatch"
                } else {
                    "logged_in"
                }
            }
            _ if state == "unknown" => "logged_in",
            _ => state.as_str(),
        };
        if next != state || row_fingerprint.is_none() {
            self.conn.execute(
                "UPDATE provider_accounts
                 SET fingerprint = COALESCE(fingerprint, ?2), state = ?3, updated_at = ?4
                 WHERE id = ?1",
                params![
                    row_id,
                    baseline,
                    next,
                    now.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true),
                ],
            )?;
        }
        Ok(())
    }

    fn other_source_mismatches(
        &self,
        provider: SessionProvider,
        account: Option<Uuid>,
        source: Option<&str>,
    ) -> Result<bool> {
        for other in [None, Some(CODEX_AUTH_ACCOUNT_SOURCE)] {
            if other == source {
                continue;
            }
            let registered =
                self.get_daemon_setting(&Self::account_registered_key(provider, account, other))?;
            let observed =
                self.get_daemon_setting(&Self::account_baseline_key(provider, account, other))?;
            if matches!((registered, observed), (Some(r), Some(o)) if r != o) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn account_registered_key(
        provider: SessionProvider,
        account: Option<Uuid>,
        source: Option<&str>,
    ) -> String {
        let key = rate_limit_setting_key("registered", session_provider_to_str(provider), account);
        match source {
            Some(source) => format!("{key}.{source}"),
            None => key,
        }
    }

    /// The account-observation state a slow reader fences its write on (hub
    /// #4264): the invalidation cutoff and every source's baseline. Take it
    /// BEFORE the I/O whose answer will be stored.
    pub fn provider_rate_limit_generation(
        &self,
        provider: SessionProvider,
        account: Option<Uuid>,
    ) -> Result<ProviderRateLimitGeneration> {
        let cutoff_key =
            rate_limit_setting_key("invalidated_at", session_provider_to_str(provider), account);
        Ok(ProviderRateLimitGeneration {
            provider,
            account,
            invalidated_at: self.get_daemon_setting(&cutoff_key)?,
            poll_baseline: self
                .get_daemon_setting(&Self::account_baseline_key(provider, account, None))?,
            auth_baseline: self.get_daemon_setting(&Self::account_baseline_key(
                provider,
                account,
                Some(CODEX_AUTH_ACCOUNT_SOURCE),
            ))?,
        })
    }

    /// Reconcile the account a plan-window read saw and store its snapshot, in
    /// one transaction, only if no account observation or invalidation happened
    /// since `expected` was taken. A read that was in flight while the operator
    /// switched accounts holds evidence of an account that is no longer current;
    /// writing it would stamp the old account's windows newer than the cutoff the
    /// newer observation set, so it is discarded ([`FencedPollWrite::Superseded`])
    /// and nothing is written. `observed` is the account fingerprint with the
    /// pairing of [`Self::observe_provider_rate_limit_account_paired`].
    pub fn store_provider_rate_limit_read_fenced(
        &self,
        expected: &ProviderRateLimitGeneration,
        observed: Option<(&str, &[(Option<&str>, &str)])>,
        now: chrono::DateTime<chrono::Utc>,
        snapshot: Option<&ProviderRateLimitSnapshot>,
    ) -> Result<FencedPollWrite> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let ProviderRateLimitGeneration {
            provider, account, ..
        } = *expected;
        if self.provider_rate_limit_generation(provider, account)? != *expected {
            return Ok(FencedPollWrite::Superseded);
        }
        let invalidated = match observed {
            Some((fingerprint, paired)) => self.observe_account_in_transaction(
                provider,
                account,
                None,
                fingerprint,
                paired,
                now,
            )?,
            None => false,
        };
        if let Some(snapshot) = snapshot {
            if snapshot.provider != provider {
                return Err(DaemonError::InvalidParam(
                    "Rate-limit snapshot provider mismatch".into(),
                ));
            }
            self.upsert_account_rate_limit_snapshot(snapshot, account, None)?;
        }
        tx.commit()?;
        Ok(FencedPollWrite::Stored { invalidated })
    }

    /// The name a source goes by inside the handled-switch record.
    fn account_source_name(source: Option<&str>) -> &str {
        source.unwrap_or("poll")
    }

    fn account_baseline_key(
        provider: SessionProvider,
        account: Option<Uuid>,
        source: Option<&str>,
    ) -> String {
        let key = rate_limit_setting_key("account", session_provider_to_str(provider), account);
        match source {
            Some(source) => format!("{key}.{source}"),
            None => key,
        }
    }

    /// Whether any source has recorded an account baseline for `provider`: the
    /// plan-window poll's, or the Codex login probe's. Fingerprints stay private.
    pub fn provider_rate_limit_account_recorded(
        &self,
        provider: SessionProvider,
        account: Option<Uuid>,
    ) -> Result<bool> {
        for source in [None, Some(CODEX_AUTH_ACCOUNT_SOURCE)] {
            let key = Self::account_baseline_key(provider, account, source);
            if self.get_daemon_setting(&key)?.is_some() {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Fresh evidence is required after a released wake was refused again.
    pub(super) fn provider_capacity_observed_since(
        &self,
        provider: SessionProvider,
        account: Option<Uuid>,
        since: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool> {
        let invalidated_at = self.get_daemon_setting(&rate_limit_setting_key(
            "invalidated_at",
            session_provider_to_str(provider),
            account,
        ))?;
        let switched = invalidated_at
            .as_deref()
            .and_then(|at| chrono::DateTime::parse_from_rfc3339(at).ok())
            .is_some_and(|at| at > since);
        Ok(switched
            || self
                .load_account_rate_limit_snapshots(account)?
                .iter()
                .any(|snapshot| snapshot.provider == provider && snapshot.observed_at > since))
    }

    /// Keep a durable marker even for a wake outside a manager notice cohort.
    pub fn mark_provider_window_wake_hold(
        &self,
        id: uuid::Uuid,
        provider: SessionProvider,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE scheduled_jobs SET schedule_json=json_set(schedule_json,'$.provider_window_hold',?2)
             WHERE id=?1 AND enabled=1 AND json_valid(schedule_json)",
            params![id.to_string(), session_provider_to_str(provider)],
        )?;
        Ok(())
    }

    /// Manager episodes release their own wakes with their normal bounded
    /// staggering. Wakes without an episode must also recover on a switch.
    pub(super) fn release_unmanaged_provider_window_wakes(
        &self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<()> {
        let mut statement = self.conn.prepare(UNMANAGED_HOLD_WAKES_SQL)?;
        let held = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (id, provider, target) in held {
            let provider = str_to_session_provider(&provider)?;
            if !self.provider_window_holds_wake(provider, target.as_deref(), now)? {
                self.conn.execute(
                    "UPDATE scheduled_jobs SET next_fire_at=MIN(next_fire_at,?2),
                       schedule_json=json_remove(schedule_json,'$.provider_window_hold')
                     WHERE id=?1 AND enabled=1",
                    params![id, now.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)],
                )?;
            }
        }
        Ok(())
    }

    pub(super) fn provider_window_holds_wake(
        &self,
        provider: SessionProvider,
        target: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<bool> {
        let target = target.and_then(|id| Uuid::parse_str(id).ok());
        let account = match target {
            Some(target) => self.session_rate_limit_account(provider, target)?,
            None => None,
        };
        if provider == SessionProvider::Claude
            && let Some(target) = target
            && let Some(session) = self.get_session(target)?
        {
            return Ok(self
                .session_usage_limit_hold_for(&session, account, now)?
                .is_some());
        }
        Ok(self
            .provider_usage_window_hold_for_model(provider, account, None, now)?
            .is_some())
    }

    pub fn upsert_provider_rate_limit_snapshot(
        &self,
        snapshot: &ProviderRateLimitSnapshot,
        observed_session_id: Option<Uuid>,
    ) -> Result<bool> {
        let account = match observed_session_id {
            Some(session) => self.session_rate_limit_account(snapshot.provider, session)?,
            None => None,
        };
        self.upsert_account_rate_limit_snapshot(snapshot, account, observed_session_id)?;
        Ok(account.is_none())
    }

    fn upsert_account_rate_limit_snapshot(
        &self,
        snapshot: &ProviderRateLimitSnapshot,
        account: Option<Uuid>,
        observed_session_id: Option<Uuid>,
    ) -> Result<()> {
        persistence::upsert_provider_rate_limit_snapshot(
            &self.conn,
            session_provider_to_str(snapshot.provider),
            account,
            snapshot,
            observed_session_id,
        )
    }

    pub fn scope_claude_overage_observation(
        &self,
        session: uuid::Uuid,
        observed_at: DateTime<Utc>,
        family: ModelFamily,
    ) -> Result<()> {
        let account = self.session_rate_limit_account(SessionProvider::Claude, session)?;
        persistence::scope_claude_overage_observation(
            &self.conn,
            account,
            session,
            observed_at,
            family,
        )
    }

    /// Load the latest snapshot per provider, ordered by provider then window
    /// key (both ascending) so the output is stable across calls.
    ///
    /// The ordering is alphabetical, not chronological: `window_key` values are
    /// names like `five_hour` and `seven_day`, so this is a deterministic
    /// presentation order, not "soonest reset first". Callers that need the
    /// nearest-expiry window must compare `resets_at_epoch` themselves.
    ///
    /// Rows whose `provider` string does not parse are skipped rather than
    /// failing the whole read: this is advisory telemetry, and a health-status
    /// call must not error because one stale row is unreadable.
    pub fn load_provider_rate_limit_snapshots(&self) -> Result<Vec<ProviderRateLimitSnapshot>> {
        self.load_account_rate_limit_snapshots(None)
    }

    pub fn load_provider_rate_limit_snapshots_at(
        &self,
        now: DateTime<Utc>,
    ) -> Result<Vec<ProviderRateLimitSnapshot>> {
        let mut snapshots = self.load_provider_rate_limit_snapshots()?;
        for snapshot in &mut snapshots {
            snapshot.expire_elapsed_windows(now);
        }
        Ok(snapshots)
    }

    fn load_account_rate_limit_snapshots(
        &self,
        account: Option<Uuid>,
    ) -> Result<Vec<ProviderRateLimitSnapshot>> {
        persistence::read_provider_rate_limit_snapshots(
            &self.conn,
            account,
            None,
            str_to_session_provider,
        )
    }
}

#[cfg(all(
    test,
    any(not(feature = "test-shard-mode"), feature = "test-shard-store-03")
))]
mod tests {
    use super::*;
    use chrono::{Duration, Utc};
    use rsi_common::rpc::ProviderRateLimitWindow;
    use rsi_common::types::SessionProvider;

    fn codex_window(now: DateTime<Utc>) -> ProviderRateLimitSnapshot {
        ProviderRateLimitSnapshot {
            provider: SessionProvider::Codex,
            status: Some("rejected".into()),
            rate_limit_type: None,
            overage_status: None,
            is_using_overage: false,
            observed_at: now,
            windows: vec![ProviderRateLimitWindow {
                window_key: "five_hour".into(),
                utilization: 1.0,
                resets_at_epoch: Some((now + Duration::hours(5)).timestamp()),
            }],
            stale_reason: None,
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn account_windows_rewind_and_replay_preserve_default_history() {
        let dir = crate::test_support::disk_backed_tempdir("account-windows-replay");
        let path = dir.path().join("state.db");
        let store = Store::open_test_fixture(&path).unwrap();
        let version = crate::store::tests::PROVIDER_ACCOUNT_WINDOWS_MIGRATION_VERSION;
        let session = crate::test_support::test_session(Uuid::new_v4(), dir.path().to_path_buf());
        store.insert_session(&session).unwrap();
        let now = DateTime::from_timestamp(1_797_000_000, 0).unwrap();
        store
            .upsert_provider_rate_limit_snapshot(&codex_window(now), Some(session.id))
            .unwrap();
        crate::store::tests::rewind_post_v121_tail_to(&store.conn, version - 1);
        let key_columns: i64 = store.conn.query_row(
            "SELECT COUNT(*) FROM pragma_table_info('provider_rate_limit_windows') WHERE pk > 0",
            [], |row| row.get(0),
        ).unwrap();
        assert_eq!(key_columns, 2);
        let prior = crate::store::catalog_sql_by_name(&store.conn);
        drop(store);

        let store = Store::open(&path).unwrap();
        crate::store::assert_catalog_preserved_across_replay(&prior, &store.conn, version - 1);
        crate::store::tests::assert_post_v77_chain_replayed(&store.conn);
        let row: (String, String) = store
            .conn
            .query_row(
                "SELECT account_id, observed_session_id FROM provider_rate_limit_windows",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(row, ("default".into(), session.id.to_string()));
        assert_eq!(
            store.load_provider_rate_limit_snapshots().unwrap(),
            vec![codex_window(now)]
        );
        store
            .adopt_default_provider_account("codex", &dir.path().join("codex"))
            .unwrap();
        let account = store.list_provider_accounts().unwrap()[0].id;
        assert_eq!(
            store
                .resolve_rate_limit_account(SessionProvider::Codex, Some(account))
                .unwrap(),
            None
        );
        assert_eq!(
            store.load_provider_rate_limit_snapshots().unwrap(),
            vec![codex_window(now)]
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn overview_never_serves_pre_reset_utilization_after_resets_at_1264() {
        let store = Store::open_in_memory().unwrap();
        let observed = DateTime::from_timestamp(1_797_000_000, 0).unwrap();
        let reset = observed + Duration::minutes(5);
        let mut snapshot = codex_window(observed);
        snapshot.provider = SessionProvider::Claude;
        snapshot.status = Some("allowed_warning".into());
        snapshot.rate_limit_type = Some("seven_day".into());
        snapshot.windows = vec![ProviderRateLimitWindow {
            window_key: "seven_day".into(),
            utilization: 0.82,
            resets_at_epoch: Some(reset.timestamp()),
        }];
        store
            .upsert_provider_rate_limit_snapshot(&snapshot, None)
            .unwrap();

        let before = store
            .fleet_overview(reset - Duration::seconds(1))
            .unwrap()
            .plan_windows;
        assert_eq!(before[0].windows[0].utilization, 0.82);
        assert_eq!(before[0].status.as_deref(), Some("allowed_warning"));
        assert_eq!(before[0].stale_reason, None);

        let after = store
            .fleet_overview(reset + Duration::minutes(10))
            .unwrap()
            .plan_windows;
        assert_eq!(after.len(), 1);
        assert!(after[0].windows.is_empty());
        assert_eq!(after[0].status, None);
        assert_eq!(after[0].rate_limit_type, None);
        assert_eq!(
            after[0].stale_reason.as_deref(),
            Some(rsi_common::rpc::PLAN_WINDOW_RESET_ELAPSED)
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn codex_fingerprint_mismatch_and_poll_fence_are_isolated_by_account() {
        use rsi_common::provider_accounts::{AccountState, AddProviderAccountParams};
        let dir = crate::test_support::disk_backed_tempdir("account-windows-mismatch");
        let store = Store::open_in_memory().unwrap();
        let add = |label: &str| {
            store
                .add_provider_account(
                    AddProviderAccountParams {
                        provider: "codex".into(),
                        label: label.into(),
                    },
                    &dir.path().join("accounts"),
                )
                .unwrap()
                .id
        };
        let first = add("first");
        let second = add("second");
        let now = DateTime::from_timestamp(1_797_000_000, 0).unwrap();
        let provider = SessionProvider::Codex;
        let snapshot = codex_window(now);
        for account in [first, second] {
            let generation = store
                .provider_rate_limit_generation(provider, Some(account))
                .unwrap();
            assert_eq!(
                store
                    .store_provider_rate_limit_read_fenced(
                        &generation,
                        Some(("initial", &[])),
                        now,
                        Some(&snapshot),
                    )
                    .unwrap(),
                FencedPollWrite::Stored { invalidated: false }
            );
        }
        let states = || {
            store
                .list_provider_accounts()
                .unwrap()
                .into_iter()
                .map(|account| (account.id, account.state))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            states(),
            vec![
                (first, AccountState::LoggedIn),
                (second, AccountState::LoggedIn)
            ]
        );
        let first_generation = store
            .provider_rate_limit_generation(provider, Some(first))
            .unwrap();
        let second_generation = store
            .provider_rate_limit_generation(provider, Some(second))
            .unwrap();
        let changed_at = now + Duration::seconds(1);
        assert!(
            store
                .observe_provider_rate_limit_account(provider, Some(first), "different", changed_at)
                .unwrap()
        );
        assert_eq!(
            states(),
            vec![
                (first, AccountState::Mismatch),
                (second, AccountState::LoggedIn)
            ]
        );
        assert_eq!(
            store
                .store_provider_rate_limit_read_fenced(
                    &first_generation,
                    None,
                    now,
                    Some(&snapshot),
                )
                .unwrap(),
            FencedPollWrite::Superseded
        );
        assert_eq!(
            store
                .store_provider_rate_limit_read_fenced(
                    &second_generation,
                    None,
                    now,
                    Some(&snapshot),
                )
                .unwrap(),
            FencedPollWrite::Stored { invalidated: false }
        );
        assert_eq!(
            store
                .provider_usage_window_hold_for_model(provider, Some(first), None, changed_at)
                .unwrap(),
            None
        );
        assert_eq!(
            store
                .provider_usage_window_hold_for_model(provider, Some(second), None, changed_at)
                .unwrap()
                .unwrap()
                .until
                .timestamp(),
            snapshot.windows[0].resets_at_epoch.unwrap()
        );
        assert!(
            store
                .load_provider_rate_limit_snapshots()
                .unwrap()
                .is_empty()
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn unmanaged_wake_release_ignores_null_event_ids_and_preserves_episode_members() {
        let store = Store::open_in_memory().unwrap();
        let now = Utc::now();
        let later = (now + Duration::hours(1)).to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
        let free = uuid::Uuid::new_v4().to_string();
        let managed = uuid::Uuid::new_v4().to_string();
        for id in [&free, &managed] {
            store.conn.execute(
                "INSERT INTO scheduled_jobs(id,name,message,schedule_json,next_fire_at,enabled,created_at,updated_at)
                 VALUES(?1,?1,'test','{\"provider_window_hold\":\"Codex\"}',?2,1,?2,?2)",
                params![id, later],
            ).unwrap();
        }
        // Membership lookup only uses the event payload; isolate it from unrelated
        // project and session fixtures, including the malformed historical event.
        store
            .conn
            .pragma_update(None, "foreign_keys", false)
            .unwrap();
        for payload in [
            serde_json::json!({"kind": "wake"}),
            serde_json::json!({"kind": "wake", "id": managed}),
        ] {
            store.conn.execute(
                "INSERT INTO harness_manager_v2_events(project_id,manager_session_id,scope_version,kind,record_key,row_version,payload_json,created_at)
                 VALUES('project','manager',1,'provider_window_work','episode',0,?1,?2)",
                params![payload.to_string(), later],
            ).unwrap();
        }
        store
            .conn
            .pragma_update(None, "foreign_keys", true)
            .unwrap();

        store.release_unmanaged_provider_window_wakes(now).unwrap();
        let state = |id: &str| -> (Option<String>, String) {
            store.conn.query_row(
                "SELECT json_extract(schedule_json,'$.provider_window_hold'), next_fire_at FROM scheduled_jobs WHERE id=?1",
                [id], |row| Ok((row.get(0)?, row.get(1)?)),
            ).unwrap()
        };
        assert_eq!(
            state(&free),
            (
                None,
                now.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)
            )
        );
        assert_eq!(state(&managed), (Some("Codex".into()), later));
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn account_switch_invalidates_old_windows_and_fresh_usage_enforces_again() {
        let store = Store::open_in_memory().unwrap();
        let now = DateTime::from_timestamp(1_797_000_000, 0).unwrap();
        let snapshot = |provider, observed_at| ProviderRateLimitSnapshot {
            provider,
            status: Some("rejected".into()),
            rate_limit_type: None,
            overage_status: None,
            is_using_overage: false,
            observed_at,
            windows: vec![ProviderRateLimitWindow {
                window_key: "seven_day".into(),
                utilization: 1.0,
                resets_at_epoch: Some((now + Duration::days(4)).timestamp()),
            }],
            stale_reason: None,
        };
        store
            .upsert_provider_rate_limit_snapshot(&snapshot(SessionProvider::Claude, now), None)
            .unwrap();
        store
            .upsert_provider_rate_limit_snapshot(&snapshot(SessionProvider::Codex, now), None)
            .unwrap();
        // The first observation cannot establish which account old rows belonged to.
        assert!(
            !store
                .observe_provider_rate_limit_account(
                    SessionProvider::Claude,
                    None,
                    "account-a",
                    now
                )
                .unwrap()
        );
        assert!(
            !store
                .observe_provider_rate_limit_account(
                    SessionProvider::Claude,
                    None,
                    "account-a",
                    now
                )
                .unwrap()
        );
        assert!(
            store
                .provider_usage_window_hold_until(
                    SessionProvider::Claude,
                    now + Duration::seconds(5)
                )
                .unwrap()
                .is_some()
        );
        assert!(
            store
                .observe_provider_rate_limit_account(
                    SessionProvider::Claude,
                    None,
                    "account-b",
                    now + Duration::seconds(1)
                )
                .unwrap()
        );
        assert!(
            store
                .provider_usage_window_hold_until(
                    SessionProvider::Claude,
                    now + Duration::seconds(5)
                )
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .provider_usage_window_hold_until(
                    SessionProvider::Codex,
                    now + Duration::seconds(5)
                )
                .unwrap()
                .is_some()
        );
        let retained: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM provider_rate_limit_windows",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(retained, 2, "invalidation preserves the rows");
        assert!(
            !store
                .observe_provider_rate_limit_account(
                    SessionProvider::Claude,
                    None,
                    "account-b",
                    now + Duration::seconds(2)
                )
                .unwrap()
        );
        store
            .upsert_provider_rate_limit_snapshot(
                &snapshot(SessionProvider::Claude, now + Duration::seconds(3)),
                None,
            )
            .unwrap();
        assert!(
            store
                .provider_usage_window_hold_until(
                    SessionProvider::Claude,
                    now + Duration::seconds(5)
                )
                .unwrap()
                .is_some(),
            "fresh exhausted telemetry still gates launches"
        );
        store
            .invalidate_provider_rate_limits(
                SessionProvider::Claude,
                None,
                now + Duration::seconds(4),
            )
            .unwrap();
        assert!(
            store
                .provider_usage_window_hold_until(
                    SessionProvider::Claude,
                    now + Duration::seconds(5)
                )
                .unwrap()
                .is_none()
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn account_baseline_is_recorded_by_either_source() {
        let store = Store::open_in_memory().unwrap();
        let now = Utc::now();
        assert!(
            !store
                .provider_rate_limit_account_recorded(SessionProvider::Codex, None)
                .unwrap()
        );
        store
            .observe_provider_rate_limit_account_source(
                SessionProvider::Codex,
                None,
                Some(CODEX_AUTH_ACCOUNT_SOURCE),
                "probe-a",
                now,
            )
            .unwrap();
        assert!(
            store
                .provider_rate_limit_account_recorded(SessionProvider::Codex, None)
                .unwrap(),
            "the probe baseline alone counts"
        );
        let other = Store::open_in_memory().unwrap();
        other
            .observe_provider_rate_limit_account(SessionProvider::Codex, None, "poll-a", now)
            .unwrap();
        assert!(
            other
                .provider_rate_limit_account_recorded(SessionProvider::Codex, None)
                .unwrap(),
            "the poll baseline alone counts"
        );
        assert!(
            !other
                .provider_rate_limit_account_recorded(SessionProvider::Claude, None)
                .unwrap()
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    fn two_source_store() -> Store {
        let store = Store::open_in_memory().unwrap();
        let now = Utc::now();
        store
            .observe_provider_rate_limit_account_source(
                SessionProvider::Codex,
                None,
                Some(CODEX_AUTH_ACCOUNT_SOURCE),
                "probe-a",
                now,
            )
            .unwrap();
        store
            .observe_provider_rate_limit_account(SessionProvider::Codex, None, "poll-a", now)
            .unwrap();
        store
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    fn probe_sees(store: &Store, fingerprint: &str) -> bool {
        store
            .observe_provider_rate_limit_account_source(
                SessionProvider::Codex,
                None,
                Some(CODEX_AUTH_ACCOUNT_SOURCE),
                fingerprint,
                Utc::now(),
            )
            .unwrap()
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    fn poll_sees(store: &Store, fingerprint: &str, paired: &[(Option<&str>, &str)]) -> bool {
        store
            .observe_provider_rate_limit_account_paired(
                SessionProvider::Codex,
                None,
                None,
                fingerprint,
                paired,
                Utc::now(),
            )
            .unwrap()
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    const PAIR_B: &[(Option<&str>, &str)] = &[(Some(CODEX_AUTH_ACCOUNT_SOURCE), "probe-b")];

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn the_same_switch_seen_by_the_poll_then_the_probe_invalidates_once() {
        let store = two_source_store();
        assert!(poll_sees(&store, "poll-b", PAIR_B), "the poll invalidates");
        assert!(
            !probe_sees(&store, "probe-b"),
            "the probe's fingerprint is the one the poll paired with B"
        );
        assert!(!probe_sees(&store, "probe-b") && !poll_sees(&store, "poll-b", PAIR_B));
        assert!(probe_sees(&store, "probe-c"), "a later switch invalidates");
    }

    /// hub #4212: B is handled by the poll, the operator moves to C before the
    /// probe looks. The probe compares C with its stale A baseline; C is not the
    /// account the poll handled, so the invalidation must not be suppressed.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn a_to_b_to_c_before_the_probe_still_invalidates_for_c() {
        let store = two_source_store();
        let before = store
            .get_daemon_setting("provider_rate_limits.invalidated_at.Codex")
            .unwrap();
        assert!(poll_sees(&store, "poll-b", PAIR_B));
        let after_b = store
            .get_daemon_setting("provider_rate_limits.invalidated_at.Codex")
            .unwrap();
        assert_ne!(before, after_b);
        assert!(probe_sees(&store, "probe-c"), "C is a different transition");
        let after_c = store
            .get_daemon_setting("provider_rate_limits.invalidated_at.Codex")
            .unwrap();
        assert_ne!(after_b, after_c, "the cutoff moved for C");
        // The pairing is spent: returning to B is a new transition too.
        assert!(probe_sees(&store, "probe-b"));
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn an_unpaired_or_legacy_switch_invalidates_in_the_other_source() {
        // The poll could not read the login: no proof of the same transition.
        let store = two_source_store();
        assert!(poll_sees(&store, "poll-b", &[]));
        assert!(probe_sees(&store, "probe-b"));
        // A paired switch is suppressed once, and its pairing is then spent.
        let store = two_source_store();
        assert!(poll_sees(&store, "poll-b", PAIR_B));
        assert!(!probe_sees(&store, "probe-b"));
        assert!(probe_sees(&store, "probe-d"));
        // A pairing is consumed: it cannot suppress a second probe switch to B.
        assert!(probe_sees(&store, "probe-b"));
        // A stored record that is not the expected shape pairs nothing.
        let store = two_source_store();
        store
            .set_daemon_setting("provider_rate_limits.switch_handled.Codex", "not json")
            .unwrap();
        assert!(probe_sees(&store, "probe-b"));
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn a_pairing_stores_digests_only_and_never_names_the_polls_own_source() {
        let store = two_source_store();
        assert!(poll_sees(
            &store,
            "poll-b",
            &[(None, "own"), (Some(CODEX_AUTH_ACCOUNT_SOURCE), "probe-b")]
        ));
        let record = store
            .get_daemon_setting("provider_rate_limits.switch_handled.Codex")
            .unwrap()
            .unwrap();
        assert_eq!(record, r#"{"auth":"probe-b"}"#);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn a_fenced_read_is_discarded_when_an_observer_wrote_since_its_generation() {
        let store = Store::open_in_memory().unwrap();
        let now = Utc::now();
        let provider = SessionProvider::Codex;
        let exhausted = ProviderRateLimitSnapshot {
            provider,
            status: Some("rejected".into()),
            rate_limit_type: None,
            overage_status: None,
            is_using_overage: false,
            observed_at: now + Duration::seconds(5),
            windows: vec![ProviderRateLimitWindow {
                window_key: "five_hour".into(),
                utilization: 1.0,
                resets_at_epoch: Some((now + Duration::days(1)).timestamp()),
            }],
            stale_reason: None,
        };
        let generation = store
            .provider_rate_limit_generation(provider, None)
            .unwrap();
        // Another source observes a new account while the read is in flight.
        store
            .observe_provider_rate_limit_account_source(
                provider,
                None,
                Some(CODEX_AUTH_ACCOUNT_SOURCE),
                "probe-c",
                now,
            )
            .unwrap();
        let outcome = store
            .store_provider_rate_limit_read_fenced(
                &generation,
                Some(("poll-b", &[])),
                now,
                Some(&exhausted),
            )
            .unwrap();
        assert_eq!(outcome, FencedPollWrite::Superseded);
        assert!(
            store
                .load_provider_rate_limit_snapshots()
                .unwrap()
                .is_empty()
        );
        assert!(
            store
                .get_daemon_setting("provider_rate_limits.account.Codex")
                .unwrap()
                .is_none(),
            "a discarded read leaves the poll's own baseline alone"
        );
        // A read that started after that observation is stored.
        let generation = store
            .provider_rate_limit_generation(provider, None)
            .unwrap();
        let outcome = store
            .store_provider_rate_limit_read_fenced(
                &generation,
                Some(("poll-c", &[])),
                now,
                Some(&exhausted),
            )
            .unwrap();
        assert_eq!(outcome, FencedPollWrite::Stored { invalidated: false });
        assert_eq!(store.load_provider_rate_limit_snapshots().unwrap().len(), 1);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    fn store_with_defaults() -> Store {
        let store = Store::open_in_memory().unwrap();
        for provider in ["claude", "codex"] {
            store
                .adopt_default_provider_account(
                    provider,
                    std::path::Path::new("/opt/rsi-test-home"),
                )
                .unwrap();
        }
        store
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    fn default_state(store: &Store, provider: &str) -> rsi_common::provider_accounts::AccountState {
        store
            .list_provider_accounts()
            .unwrap()
            .into_iter()
            .find(|account| account.provider == provider && account.is_default)
            .unwrap()
            .state
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    fn observe(store: &Store, provider: SessionProvider, source: Option<&str>, fingerprint: &str) {
        store
            .observe_provider_rate_limit_account_source(
                provider,
                None,
                source,
                fingerprint,
                Utc::now(),
            )
            .unwrap();
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn f1_f2_f1_on_the_default_account_ends_logged_in_for_every_provider_and_source() {
        use rsi_common::provider_accounts::AccountState;
        let cases: [(SessionProvider, &str, Option<&str>); 3] = [
            (SessionProvider::Claude, "claude", None),
            (SessionProvider::Codex, "codex", None),
            (
                SessionProvider::Codex,
                "codex",
                Some(CODEX_AUTH_ACCOUNT_SOURCE),
            ),
        ];
        for (provider, name, source) in cases {
            let store = store_with_defaults();
            assert_eq!(default_state(&store, name), AccountState::Unknown);
            observe(&store, provider, source, "f1");
            assert_eq!(default_state(&store, name), AccountState::LoggedIn);
            observe(&store, provider, source, "f2");
            assert_eq!(default_state(&store, name), AccountState::Mismatch);
            observe(&store, provider, source, "f2");
            assert_eq!(default_state(&store, name), AccountState::Mismatch);
            observe(&store, provider, source, "f1");
            assert_eq!(
                default_state(&store, name),
                AccountState::LoggedIn,
                "{name} {source:?}"
            );
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn a_second_source_with_its_own_identity_field_never_reads_as_a_mismatch() {
        use rsi_common::provider_accounts::AccountState;
        let store = store_with_defaults();
        let provider = SessionProvider::Codex;
        observe(&store, provider, None, "email-hash-1");
        observe(
            &store,
            provider,
            Some(CODEX_AUTH_ACCOUNT_SOURCE),
            "account-id-hash-1",
        );
        observe(&store, provider, None, "email-hash-1");
        assert_eq!(default_state(&store, "codex"), AccountState::LoggedIn);

        observe(&store, provider, None, "email-hash-2");
        assert_eq!(default_state(&store, "codex"), AccountState::Mismatch);
        observe(
            &store,
            provider,
            Some(CODEX_AUTH_ACCOUNT_SOURCE),
            "account-id-hash-2",
        );
        observe(&store, provider, None, "email-hash-1");
        assert_eq!(
            default_state(&store, "codex"),
            AccountState::Mismatch,
            "the probe still sees the other account"
        );
        observe(
            &store,
            provider,
            Some(CODEX_AUTH_ACCOUNT_SOURCE),
            "account-id-hash-1",
        );
        assert_eq!(default_state(&store, "codex"), AccountState::LoggedIn);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn f1_f2_f1_on_a_registered_account_ends_logged_in() {
        use rsi_common::provider_accounts::{AccountState, AddProviderAccountParams};
        let dir = crate::test_support::disk_backed_tempdir("account-mismatch-clears");
        let store = Store::open_in_memory().unwrap();
        let account = store
            .add_provider_account(
                AddProviderAccountParams {
                    provider: "codex".into(),
                    label: "second".into(),
                },
                &dir.path().join("accounts"),
            )
            .unwrap()
            .id;
        let now = Utc::now();
        let provider = SessionProvider::Codex;
        let state = || {
            store
                .list_provider_accounts()
                .unwrap()
                .into_iter()
                .find(|row| row.id == account)
                .unwrap()
                .state
        };
        for (fingerprint, expected) in [
            ("f1", AccountState::LoggedIn),
            ("f2", AccountState::Mismatch),
            ("f1", AccountState::LoggedIn),
        ] {
            store
                .observe_provider_rate_limit_account(provider, Some(account), fingerprint, now)
                .unwrap();
            assert_eq!(state(), expected, "{fingerprint}");
        }
    }
}
