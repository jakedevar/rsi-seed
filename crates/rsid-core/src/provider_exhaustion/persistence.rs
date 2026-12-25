use chrono::{DateTime, Duration, Utc};
use rsi_common::model_utils::ModelFamily;
use rsi_common::provider_resources::{
    CODEX_USAGE_LIMIT_STOP_REASON, PROVIDER_USAGE_LIMIT_STOP_REASON, ProviderUsageWindowHold,
};
use rsi_common::rpc::{ProviderRateLimitSnapshot, ProviderRateLimitWindow};
use rsi_common::types::SessionProvider;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use std::borrow::Cow;
use uuid::Uuid;

use super::{
    CLAUDE_INCLUDED_OVERAGE_WINDOW, UsageLimitHold, claude_usage_model_family,
    claude_usage_refusal_family, claude_usage_window_family, hold_until, scoped_claude_overage_key,
};
use crate::error::Result;

/// Failures older than this are never consulted for a hold.
pub const HOLD_LOOKBACK: Duration = Duration::days(8);
/// Recent exhausted sessions considered per check.
const MAX_CANDIDATES: i64 = 20;
/// Failure count window used to grow the backoff floor.
const ATTEMPT_WINDOW: Duration = Duration::hours(24);
/// Cap on the counted failures (the backoff cap is reached well before).
const MAX_COUNTED_ATTEMPTS: i64 = 16;
pub fn day_prefix(at: DateTime<Utc>) -> String {
    at.format("%Y-%m-%d").to_string()
}

fn parse(value: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|parsed| parsed.with_timezone(&Utc))
}

pub const DEFAULT_RATE_LIMIT_ACCOUNT: &str = "default";

pub fn rate_limit_account_key(account: Option<Uuid>) -> Cow<'static, str> {
    account.map_or(Cow::Borrowed(DEFAULT_RATE_LIMIT_ACCOUNT), |id| {
        Cow::Owned(id.to_string())
    })
}

pub fn rate_limit_setting_key(kind: &str, provider: &str, account: Option<Uuid>) -> String {
    match account {
        Some(account) => format!("provider_rate_limits.{kind}.{provider}.{account}"),
        None => format!("provider_rate_limits.{kind}.{provider}"),
    }
}

fn invalidated_at(
    conn: &Connection,
    provider: &str,
    account: Option<Uuid>,
) -> Result<Option<DateTime<Utc>>> {
    let value: Option<String> = conn
        .query_row(
            "SELECT value FROM daemon_settings WHERE key = ?1",
            params![rate_limit_setting_key("invalidated_at", provider, account)],
            |row| row.get(0),
        )
        .optional()?;
    Ok(value.as_deref().and_then(parse))
}

/// The latest hold on automated Codex dispatch that is still in force at
/// `now`, across every Codex session on this machine (they share one
/// provider account). `None` when no recent usage-limit failure has a
/// retry-after or backoff floor in the future. A failure from before the
/// provider's last account change or `ClearProviderUsageHold`
/// (`provider_rate_limits.invalidated_at.Codex`, #7010), or before a newer
/// `allowed` plan-window observation, no longer holds.
pub fn codex_usage_limit_hold(
    conn: &Connection,
    account: Option<Uuid>,
    now: DateTime<Utc>,
) -> Result<Option<UsageLimitHold>> {
    let cleared = usage_limit_cleared_at(conn, "Codex", account)?;
    usage_limit_failure_hold(
        conn,
        CODEX_USAGE_LIMIT_STOP_REASON,
        ["Codex", "CodexAppServer"],
        account,
        now,
        |_, failed_at| Ok(cleared.is_none_or(|cleared| failed_at > cleared)),
    )
}

/// The instant before which a `provider` usage-limit refusal no longer
/// holds: the later of its last account invalidation (account change or
/// the operator's `ClearProviderUsageHold`) and its newest `allowed`
/// plan-window observation.
fn usage_limit_cleared_at(
    conn: &Connection,
    provider: &str,
    account: Option<Uuid>,
) -> Result<Option<DateTime<Utc>>> {
    let invalidated = invalidated_at(conn, provider, account)?;
    let allowed: Option<String> = conn.query_row(
        "SELECT MAX(observed_at) FROM provider_rate_limit_windows
         WHERE provider = ?1 AND account_id = ?2 AND status LIKE 'allowed%'",
        params![provider, rate_limit_account_key(account).as_ref()],
        |row| row.get(0),
    )?;
    Ok(invalidated.max(allowed.as_deref().and_then(parse)))
}

pub fn claude_usage_limit_hold_matching(
    conn: &Connection,
    account: Option<Uuid>,
    now: DateTime<Utc>,
    matches: impl Fn(Option<ModelFamily>) -> bool,
) -> Result<Option<UsageLimitHold>> {
    let invalidated = invalidated_at(conn, "Claude", account)?;
    let mut stmt = conn.prepare(
        "SELECT window_key, observed_at FROM provider_rate_limit_windows
         WHERE provider = 'Claude' AND account_id = ?1 AND status LIKE 'allowed%'",
    )?;
    let allowed = stmt
        .query_map([rate_limit_account_key(account).as_ref()], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    usage_limit_failure_hold(
        conn,
        PROVIDER_USAGE_LIMIT_STOP_REASON,
        ["Claude", "Claude"],
        account,
        now,
        |text, failed_at| {
            let scope = claude_usage_refusal_family(text);
            Ok(matches(scope)
                && invalidated.is_none_or(|at| failed_at > at)
                && !allowed.iter().any(|(key, at)| {
                    claude_usage_window_family(key) == scope
                        && parse(at).is_some_and(|at| failed_at <= at)
                }))
        },
    )
}

fn claude_overage_refusal_family(
    conn: &Connection,
    account: Option<Uuid>,
    session: &str,
    observed_at: DateTime<Utc>,
) -> Result<Option<ModelFamily>> {
    let typed_refusal: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sessions
         WHERE id = ?1 AND provider = 'Claude' AND stop_reason = ?2)",
        rusqlite::params![session, PROVIDER_USAGE_LIMIT_STOP_REASON],
        |row| row.get(0),
    )?;
    if !typed_refusal {
        return Ok(None);
    }
    let invalidated = invalidated_at(conn, "Claude", account)?;
    // #7686: Only the source session's refusal near this observation can scope a legacy window.
    Ok(
        latest_usage_limit_failure(conn, session)?.and_then(|(text, at)| {
            ((observed_at - at).abs() <= Duration::minutes(1)
                && invalidated.is_none_or(|cutoff| at > cutoff))
            .then(|| claude_usage_refusal_family(&text))
            .flatten()
        }),
    )
}

// #9145: repeats both usage-limit stop reasons as literals so SQLite seeks `sessions_usage_limit_stop_reason`.
pub const USAGE_LIMIT_FAILURE_HOLD_SQL: &str =
    "SELECT s.id, e.content, e.created_at FROM sessions s
         JOIN conversation_events e ON e.id = (
           SELECT id FROM conversation_events
           WHERE session_id = s.id AND ((content LIKE '**Process Error%'
            AND content LIKE '%You''ve hit your usage limit%')
        OR (role = 'Assistant' AND event_type = 'Message'
            AND length(content) <= 300
            AND (content LIKE 'You%ve hit your%limit%'
              OR content LIKE 'Claude AI usage limit reached%')))
           ORDER BY id DESC LIMIT 1
         )
         WHERE s.stop_reason IN ('provider_usage_limit','provider_error:codex_usage_limit')
           AND s.stop_reason = ?1 AND s.provider IN (?4, ?5)
           AND s.updated_at >= ?2
           AND COALESCE((
             SELECT CASE WHEN a.is_default = 0 AND a.provider = lower(?4) THEN b.account_id END
             FROM session_account_bindings b JOIN provider_accounts a ON a.id = b.account_id
             WHERE b.session_id = s.id AND b.bound_at <= e.created_at
             ORDER BY b.bound_at DESC LIMIT 1
           ), 'default') = ?6
         ORDER BY s.updated_at DESC LIMIT ?3";

fn usage_limit_failure_hold(
    conn: &Connection,
    stop_reason: &str,
    providers: [&str; 2],
    account: Option<Uuid>,
    now: DateTime<Utc>,
    is_current: impl Fn(&str, DateTime<Utc>) -> Result<bool>,
) -> Result<Option<UsageLimitHold>> {
    let failures = conn
        .prepare_cached(USAGE_LIMIT_FAILURE_HOLD_SQL)?
        .query_map(
            params![
                stop_reason,
                day_prefix(now - HOLD_LOOKBACK),
                MAX_CANDIDATES,
                providers[0],
                providers[1],
                rate_limit_account_key(account).as_ref(),
            ],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut best: Option<UsageLimitHold> = None;
    for (id, content, created_at) in failures {
        let (Ok(session_id), Some(failed_at)) = (Uuid::parse_str(&id), parse(&created_at)) else {
            continue;
        };
        let text = strip_event_frame(&content);
        if !is_current(&text, failed_at)? {
            continue;
        }
        let attempts = recent_usage_limit_failures(conn, &id, failed_at)?;
        let until = hold_until(&text, failed_at, attempts);
        if until > now && best.as_ref().is_none_or(|held| until > held.until) {
            best = Some(UsageLimitHold {
                until,
                provider_text: text,
                session_id,
            });
        }
    }
    Ok(best)
}

/// The provider text and time of the session's latest usage-limit refusal:
/// a Codex terminal `Process Error` event, or the short assistant message
/// the Claude CLI answers an exhausted account with.
fn latest_usage_limit_failure(
    conn: &Connection,
    session_id: &str,
) -> Result<Option<(String, DateTime<Utc>)>> {
    let row: Option<(String, String)> = conn
        .query_row(
            "SELECT content, created_at FROM conversation_events
             WHERE session_id = ?1
               AND ((content LIKE '**Process Error%'
                     AND content LIKE '%You''ve hit your usage limit%')
                 OR (role = 'Assistant' AND event_type = 'Message'
                     AND length(content) <= 300
                     AND (content LIKE 'You%ve hit your%limit%'
                       OR content LIKE 'Claude AI usage limit reached%')))
             ORDER BY id DESC LIMIT 1",
            rusqlite::params![session_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    Ok(row
        .and_then(|(content, created_at)| Some((strip_event_frame(&content), parse(&created_at)?))))
}

/// Usage-limit refusals of the session in the 24 h up to `failed_at`; at
/// least 1.
fn recent_usage_limit_failures(
    conn: &Connection,
    session_id: &str,
    failed_at: DateTime<Utc>,
) -> Result<u32> {
    let since = (failed_at - ATTEMPT_WINDOW).to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM (
            SELECT 1 FROM conversation_events
            WHERE session_id = ?1
              AND ((content LIKE '**Process Error%'
                    AND content LIKE '%You''ve hit your usage limit%')
                OR (role = 'Assistant' AND event_type = 'Message'
                    AND length(content) <= 300
                    AND (content LIKE 'You%ve hit your%limit%'
                      OR content LIKE 'Claude AI usage limit reached%')))
              AND created_at >= ?2
            LIMIT ?3)",
        rusqlite::params![session_id, since, MAX_COUNTED_ATTEMPTS],
        |row| row.get(0),
    )?;
    Ok(u32::try_from(count.max(1)).unwrap_or(1))
}

/// The daemon renders a provider diagnostic as ``**heading**\n```\n<text>\n```
/// ``; the exact provider text is the fenced body.
pub fn strip_event_frame(content: &str) -> String {
    let body = content
        .split_once("```\n")
        .map_or(content, |(_, rest)| rest);
    body.trim_end_matches("```").trim().to_string()
}

/// Upsert every window in a snapshot, latest-wins.
///
/// Windows are keyed by the provider's own `unifiedWindows` key rather than
/// by an enum, so a provider that starts reporting a third window is
/// captured rather than dropped.
pub fn upsert_provider_rate_limit_snapshot(
    conn: &Connection,
    provider: &str,
    account: Option<Uuid>,
    snapshot: &ProviderRateLimitSnapshot,
    observed_session_id: Option<Uuid>,
) -> Result<()> {
    let observed_at = snapshot
        .observed_at
        .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
    let observed_session = observed_session_id.map(|id| id.to_string());

    let account_key = rate_limit_account_key(account);
    for window in &snapshot.windows {
        conn.execute(
            "INSERT INTO provider_rate_limit_windows (
                 provider, account_id, window_key, utilization, resets_at_epoch, status,
                 rate_limit_type, overage_status, is_using_overage,
                 observed_at, observed_session_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
             ON CONFLICT(provider, account_id, window_key) DO UPDATE SET
                 utilization         = excluded.utilization,
                 resets_at_epoch     = excluded.resets_at_epoch,
                 status              = excluded.status,
                 rate_limit_type     = excluded.rate_limit_type,
                 overage_status      = excluded.overage_status,
                 is_using_overage    = excluded.is_using_overage,
                 observed_at         = excluded.observed_at,
                 observed_session_id = excluded.observed_session_id",
            params![
                provider,
                account_key.as_ref(),
                window.window_key,
                window.utilization,
                window.resets_at_epoch,
                snapshot.status.as_deref(),
                snapshot.rate_limit_type.as_deref(),
                snapshot.overage_status.as_deref(),
                i64::from(snapshot.is_using_overage),
                observed_at,
                observed_session.as_deref(),
            ],
        )?;
    }
    Ok(())
}

pub fn scope_claude_overage_observation(
    conn: &Connection,
    account: Option<Uuid>,
    session: Uuid,
    observed_at: DateTime<Utc>,
    family: ModelFamily,
) -> Result<()> {
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let observed_at = observed_at.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
    let session = session.to_string();
    let old_key = CLAUDE_INCLUDED_OVERAGE_WINDOW;
    let scoped_key = scoped_claude_overage_key(family);
    let account_key = rate_limit_account_key(account);
    conn.execute(
        "INSERT INTO provider_rate_limit_windows (
             provider, account_id, window_key, utilization, resets_at_epoch, status, rate_limit_type,
             overage_status, is_using_overage, observed_at, observed_session_id)
         SELECT provider, account_id, ?4, utilization, resets_at_epoch, status, rate_limit_type,
                overage_status, is_using_overage, observed_at, observed_session_id
         FROM provider_rate_limit_windows
         WHERE provider = 'Claude' AND account_id = ?5 AND window_key = ?1 AND observed_session_id = ?2
             AND observed_at = ?3 AND utilization >= 1.0
         ON CONFLICT(provider, account_id, window_key) DO UPDATE SET
             utilization = excluded.utilization, resets_at_epoch = excluded.resets_at_epoch,
             status = excluded.status, rate_limit_type = excluded.rate_limit_type,
             overage_status = excluded.overage_status, is_using_overage = excluded.is_using_overage,
             observed_at = excluded.observed_at, observed_session_id = excluded.observed_session_id
         WHERE excluded.observed_at >= provider_rate_limit_windows.observed_at",
        params![old_key, session, observed_at, scoped_key, account_key.as_ref()],
    )?;
    conn.execute(
        "UPDATE provider_rate_limit_windows SET utilization = 0, rate_limit_type = ?4
         WHERE provider = 'Claude' AND account_id = ?5 AND window_key = ?1 AND observed_session_id = ?2
             AND observed_at = ?3 AND utilization >= 1.0",
        params![old_key, session, observed_at, scoped_key, account_key.as_ref()],
    )?;
    tx.commit()?;
    Ok(())
}

pub fn read_provider_rate_limit_snapshots(
    conn: &Connection,
    account: Option<Uuid>,
    hold: Option<(SessionProvider, Option<ModelFamily>)>,
    parse_provider: impl Fn(&str) -> Result<SessionProvider>,
) -> Result<Vec<ProviderRateLimitSnapshot>> {
    let mut stmt = conn.prepare(
        "SELECT provider, window_key, utilization, resets_at_epoch, status,
                rate_limit_type, overage_status, is_using_overage, observed_at, observed_session_id
         FROM provider_rate_limit_windows
         WHERE account_id = ?1 AND observed_at > COALESCE((SELECT value FROM daemon_settings
             WHERE key = 'provider_rate_limits.invalidated_at.' || provider || ?2), '')
         ORDER BY provider ASC, window_key ASC",
    )?;

    struct Row {
        provider: String,
        window_key: String,
        utilization: f64,
        resets_at_epoch: Option<i64>,
        status: Option<String>,
        rate_limit_type: Option<String>,
        overage_status: Option<String>,
        is_using_overage: i64,
        observed_at: String,
        observed_session_id: Option<String>,
    }

    let suffix = account.map(|id| format!(".{id}")).unwrap_or_default();
    let rows = stmt
        .query_map(
            params![rate_limit_account_key(account).as_ref(), suffix],
            |row| {
                Ok(Row {
                    provider: row.get(0)?,
                    window_key: row.get(1)?,
                    utilization: row.get(2)?,
                    resets_at_epoch: row.get(3)?,
                    status: row.get(4)?,
                    rate_limit_type: row.get(5)?,
                    overage_status: row.get(6)?,
                    is_using_overage: row.get(7)?,
                    observed_at: row.get(8)?,
                    observed_session_id: row.get(9)?,
                })
            },
        )?
        .collect::<std::result::Result<Vec<_>, _>>()?;

    let mut snapshots: Vec<(Option<ModelFamily>, ProviderRateLimitSnapshot)> = Vec::new();
    for row in rows {
        let Ok(provider) = parse_provider(&row.provider) else {
            tracing::warn!(
                provider = %row.provider,
                "Skipping rate-limit row with unparseable provider"
            );
            continue;
        };
        let Ok(observed_at) = chrono::DateTime::parse_from_rfc3339(&row.observed_at) else {
            tracing::warn!(
                observed_at = %row.observed_at,
                "Skipping rate-limit row with unparseable observed_at"
            );
            continue;
        };
        let observed_at = observed_at.with_timezone(&chrono::Utc);
        let scope = match hold {
            Some((target, _)) if target != provider => continue,
            Some((SessionProvider::Claude, family)) => {
                let scope = claude_rate_limit_window_family(
                    conn,
                    account,
                    &row.window_key,
                    row.rate_limit_type.as_deref(),
                    row.observed_session_id.as_deref(),
                    observed_at,
                )?;
                if scope.is_some() && family.is_some() && scope != family {
                    continue;
                }
                scope
            }
            _ => None,
        };

        let window = ProviderRateLimitWindow {
            window_key: row.window_key,
            utilization: row.utilization,
            resets_at_epoch: row.resets_at_epoch,
        };

        match snapshots.iter_mut().find(|(existing_scope, snapshot)| {
            *existing_scope == scope && snapshot.provider == provider
        }) {
            Some((_, existing)) => {
                // Keep the newest observation's snapshot-level fields.
                if observed_at > existing.observed_at {
                    existing.observed_at = observed_at;
                    existing.status = row.status;
                    existing.rate_limit_type = row.rate_limit_type;
                    existing.overage_status = row.overage_status;
                    existing.is_using_overage = row.is_using_overage != 0;
                }
                existing.windows.push(window);
            }
            None => snapshots.push((
                scope,
                ProviderRateLimitSnapshot {
                    provider,
                    status: row.status,
                    rate_limit_type: row.rate_limit_type,
                    overage_status: row.overage_status,
                    is_using_overage: row.is_using_overage != 0,
                    observed_at,
                    windows: vec![window],
                    stale_reason: None,
                },
            )),
        }
    }
    Ok(snapshots
        .into_iter()
        .map(|(_, snapshot)| snapshot)
        .collect())
}

fn claude_rate_limit_window_family(
    conn: &Connection,
    account: Option<Uuid>,
    window_key: &str,
    rate_limit_type: Option<&str>,
    observed_session_id: Option<&str>,
    observed_at: DateTime<Utc>,
) -> Result<Option<ModelFamily>> {
    if window_key == CLAUDE_INCLUDED_OVERAGE_WINDOW {
        if let Some(scope) = rate_limit_type
            .filter(|kind| kind.starts_with(CLAUDE_INCLUDED_OVERAGE_WINDOW))
            .and_then(claude_usage_window_family)
        {
            return Ok(Some(scope));
        }
        if let Some(session) = observed_session_id {
            return claude_overage_refusal_family(conn, account, session, observed_at);
        }
    }
    Ok(claude_usage_window_family(window_key))
}

pub fn provider_usage_window_hold(
    conn: &Connection,
    provider: SessionProvider,
    provider_key: &str,
    account: Option<Uuid>,
    model: Option<&str>,
    parse_provider: impl Fn(&str) -> Result<SessionProvider>,
    now: DateTime<Utc>,
) -> Result<Option<ProviderUsageWindowHold>> {
    // A reset-less window's bound runs from its own row (#6881), not from
    // the provider's newest observation of any window.
    let account_key = rate_limit_account_key(account);
    let window_observed_at = |window_key: &str| {
        let observed: Option<String> = conn
            .query_row(
                "SELECT observed_at FROM provider_rate_limit_windows
                 WHERE provider = ?1 AND account_id = ?2 AND window_key = ?3",
                params![provider_key, account_key.as_ref(), window_key],
                |row| row.get(0),
            )
            .ok();
        DateTime::parse_from_rfc3339(&observed?)
            .ok()
            .map(|at| at.with_timezone(&Utc))
    };
    let Some(mut hold) = ProviderUsageWindowHold::from_snapshots(
        &read_provider_rate_limit_snapshots(
            conn,
            account,
            Some((provider, model.and_then(claude_usage_model_family))),
            parse_provider,
        )?,
        provider,
        now,
        window_observed_at,
    ) else {
        return Ok(None);
    };
    let row: Option<(String, Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT observed_at, observed_session_id, rate_limit_type FROM provider_rate_limit_windows
             WHERE provider = ?1 AND account_id = ?2 AND window_key = ?3",
            params![provider_key, account_key.as_ref(), hold.window_key],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    if let Some((observed_at, session, rate_limit_type)) = row {
        hold.observed_at = DateTime::parse_from_rfc3339(&observed_at)
            .ok()
            .map(|at| at.with_timezone(&Utc));
        if provider == SessionProvider::Claude
            && hold.window_key == CLAUDE_INCLUDED_OVERAGE_WINDOW
            && let Some(observed_at) = hold.observed_at
            && let Some(family) = claude_rate_limit_window_family(
                conn,
                account,
                &hold.window_key,
                rate_limit_type.as_deref(),
                session.as_deref(),
                observed_at,
            )?
        {
            hold.window_key.push('_');
            hold.window_key.push_str(family.as_str());
        }
        hold.source = match (session, provider) {
            (Some(session), _) => format!("session {session}"),
            (None, SessionProvider::Codex) => "codex plan-window poll".into(),
            (None, _) => "daemon plan-window record".into(),
        };
    }
    Ok(Some(hold))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scoping_a_claude_window_checks_its_source_and_preserves_its_reset() -> Result<()> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(
            "CREATE TABLE daemon_settings (key TEXT PRIMARY KEY, value TEXT);
             CREATE TABLE provider_rate_limit_windows (
                 provider TEXT NOT NULL, account_id TEXT NOT NULL, window_key TEXT NOT NULL, utilization REAL NOT NULL,
                 resets_at_epoch INTEGER, status TEXT, rate_limit_type TEXT, overage_status TEXT,
                 is_using_overage INTEGER NOT NULL, observed_at TEXT NOT NULL,
                 observed_session_id TEXT, PRIMARY KEY (provider, account_id, window_key)
             );",
        )?;
        let observed = DateTime::UNIX_EPOCH + Duration::seconds(1_795_478_371);
        let reset = observed + Duration::hours(2);
        let source = Uuid::new_v4();
        let snapshot = ProviderRateLimitSnapshot {
            provider: SessionProvider::Claude,
            status: Some("rejected".into()),
            rate_limit_type: Some(CLAUDE_INCLUDED_OVERAGE_WINDOW.into()),
            overage_status: Some("rejected".into()),
            is_using_overage: false,
            observed_at: observed,
            windows: vec![ProviderRateLimitWindow {
                window_key: CLAUDE_INCLUDED_OVERAGE_WINDOW.into(),
                utilization: 1.0,
                resets_at_epoch: Some(reset.timestamp()),
            }],
            stale_reason: None,
        };
        upsert_provider_rate_limit_snapshot(&conn, "Claude", None, &snapshot, Some(source))?;
        scope_claude_overage_observation(&conn, None, Uuid::new_v4(), observed, ModelFamily::Opus)?;
        scope_claude_overage_observation(&conn, None, source, observed, ModelFamily::Fable)?;
        let hold = |model| {
            provider_usage_window_hold(
                &conn,
                SessionProvider::Claude,
                "Claude",
                None,
                Some(model),
                |_| Ok(SessionProvider::Claude),
                observed,
            )
        };
        assert_eq!(
            hold("claude-fable-5-1")?.map(|hold| hold.until),
            Some(reset)
        );
        assert_eq!(hold("claude-opus-5-5")?, None);
        Ok(())
    }
}
