//! Satellite limits and cached-read types the store and manager ledger use
//! (moved down from `satellite::{poll, registry}` / `satellite`, which
//! re-export them).

use chrono::{DateTime, Utc};
use rsi_common::satellite::{SatelliteHealthV1, SatellitePlatformV1, SatelliteSessionSummaryV1};
use std::sync::LazyLock;
use uuid::Uuid;

pub const MAX_REGISTERED_PEERS: usize = 128;
pub const MAX_CACHED_ROWS: usize = 1_000;
pub const MAX_CACHED_BYTES: usize = 1_048_576;

#[derive(Debug)]
pub struct PeerSnapshot {
    pub installation_id: Uuid,
    pub incarnation_id: Uuid,
    pub sessions: Vec<SatelliteSessionSummaryV1>,
    /// Health the satellite reported on its identity, if it reports any.
    pub health: Option<SatelliteHealthV1>,
}

/// Last health each peer reported, with the time the hub received it. It is
/// process-local by design: after a hub restart the value is unknown until the
/// next successful poll, so no migration or stale row can present old health.
#[derive(Debug, Clone)]
pub struct ReportedHealth {
    pub received_at: DateTime<Utc>,
    pub requested_at: DateTime<Utc>,
    pub health: SatelliteHealthV1,
}

#[derive(Debug, Clone)]
struct ReportedHealthEntry {
    requested_at: DateTime<Utc>,
    reported: Option<ReportedHealth>,
}

static REPORTED_HEALTH: LazyLock<
    std::sync::Mutex<std::collections::HashMap<Uuid, ReportedHealthEntry>>,
> = LazyLock::new(Default::default);

/// Record (or clear, for a satellite that reports none) a peer's health.
pub fn record_reported_health(peer_id: Uuid, health: Option<&SatelliteHealthV1>) {
    record_reported_health_at(peer_id, health, Utc::now());
}

// #9114: key freshness and placement claims on when the hub sent the health request, not when a delayed reply arrived.
pub fn record_reported_health_at(
    peer_id: Uuid,
    health: Option<&SatelliteHealthV1>,
    requested_at: DateTime<Utc>,
) {
    let Ok(mut cache) = REPORTED_HEALTH.lock() else {
        return;
    };
    if cache
        .get(&peer_id)
        .is_some_and(|current| current.requested_at > requested_at)
    {
        return;
    }
    let reported = health.map(|health| ReportedHealth {
        received_at: Utc::now(),
        requested_at,
        health: health.clone(),
    });
    cache.insert(
        peer_id,
        ReportedHealthEntry {
            requested_at,
            reported,
        },
    );
}

impl ReportedHealth {
    /// The daemon build the satellite reported, if it reports one.
    #[must_use]
    pub fn build_sha(&self) -> Option<&str> {
        self.health.build_sha.as_deref()
    }

    /// Running plus waiting-approval sessions the satellite reported.
    #[must_use]
    pub fn running_agents(&self) -> u32 {
        self.health
            .sessions_running
            .saturating_add(self.health.sessions_waiting_approval)
    }
}

pub fn reported_health(peer_id: Uuid) -> Option<ReportedHealth> {
    REPORTED_HEALTH.lock().ok()?.get(&peer_id)?.reported.clone()
}

/// Current manager identities from the existing hub poll, including declared
/// projects beyond the legacy eight-row summary. No satellite request.
pub fn reported_manager_policies(
    peer_id: Uuid,
) -> Vec<rsi_common::satellite_manager_policy::SatelliteManagerLaunchesV1> {
    reported_health(peer_id)
        .map(|reported| {
            reported
                .health
                .manager_policies
                .unwrap_or(reported.health.manager_launches)
        })
        .unwrap_or_default()
}

static REACHABILITY: LazyLock<
    std::sync::Mutex<
        std::collections::HashMap<Uuid, rsi_common::satellite_diagnostics::SatelliteReachabilityV1>,
    >,
> = LazyLock::new(Default::default);

/// One latest attempt per peer, bounded independently of transient registry churn.
pub fn record_reachability(
    peer_id: Uuid,
    diagnostics: rsi_common::satellite_diagnostics::SatelliteReachabilityV1,
) {
    let Ok(mut cache) = REACHABILITY.lock() else {
        return;
    };
    if cache
        .get(&peer_id)
        .is_some_and(|current| current.checked_at > diagnostics.checked_at)
    {
        return;
    }
    if cache.len() >= MAX_REGISTERED_PEERS && !cache.contains_key(&peer_id) {
        if let Some(oldest) = cache
            .iter()
            .min_by_key(|(_, value)| value.checked_at)
            .map(|(id, _)| *id)
        {
            cache.remove(&oldest);
        }
    }
    cache.insert(peer_id, diagnostics);
}

pub fn reachability(
    peer_id: Uuid,
) -> Option<rsi_common::satellite_diagnostics::SatelliteReachabilityV1> {
    REACHABILITY.lock().ok()?.get(&peer_id).cloned()
}

pub fn latest_watchdog_trip(
    peer_id: Uuid,
) -> Option<rsi_common::satellite::SatelliteWatchdogTripV1> {
    reported_health(peer_id)?.health.latest_watchdog_trip
}

/// Last reported platform for QA reasons and peer displays, without exposing
/// the store's private health-cache representation across crate boundaries.
pub fn reported_platform(peer_id: Uuid) -> Option<SatellitePlatformV1> {
    REPORTED_HEALTH
        .lock()
        .ok()?
        .get(&peer_id)?
        .reported
        .as_ref()?
        .health
        .platform
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_health(sessions_running: u32) -> SatelliteHealthV1 {
        serde_json::from_value(json!({
            "daemon_version": "0.1.0",
            "uptime_seconds": 10,
            "sessions_running": sessions_running,
            "sessions_waiting_approval": 0,
        }))
        .unwrap()
    }

    fn fixed_time(rfc3339: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(rfc3339)
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn delayed_health_reply_keeps_request_timestamp_and_never_overwrites_newer_9114() {
        let peer = Uuid::new_v4();
        let t1 = fixed_time("2026-12-16T00:00:10Z");
        let t2 = fixed_time("2026-12-16T00:00:20Z");
        let t3 = fixed_time("2026-12-16T00:00:30Z");
        let t4 = fixed_time("2026-12-16T00:00:40Z");

        record_reported_health_at(peer, Some(&sample_health(2)), t2);
        let stored = reported_health(peer).unwrap();
        assert_eq!(stored.requested_at, t2);
        assert_eq!(stored.health.sessions_running, 2);

        record_reported_health_at(peer, Some(&sample_health(0)), t1);
        let after_delayed_some = reported_health(peer).unwrap();
        assert_eq!(after_delayed_some.requested_at, t2);
        assert_eq!(after_delayed_some.health.sessions_running, 2);

        record_reported_health_at(peer, None, t1);
        let after_delayed_none = reported_health(peer).unwrap();
        assert_eq!(after_delayed_none.requested_at, t2);
        assert_eq!(after_delayed_none.health.sessions_running, 2);

        record_reported_health_at(peer, None, t3);
        assert!(reported_health(peer).is_none());

        record_reported_health_at(peer, Some(&sample_health(5)), t2);
        assert!(reported_health(peer).is_none());

        record_reported_health_at(peer, Some(&sample_health(7)), t4);
        let repopulated = reported_health(peer).unwrap();
        assert_eq!(repopulated.requested_at, t4);
        assert_eq!(repopulated.health.sessions_running, 7);
    }
}
