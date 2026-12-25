//! Durable but inert hub registry for satellite installations and links.
//!
//! This migration creates no peer and starts no connection. S3 will provide
//! operator RPC and TUI controls before any registry state can be enabled.

use super::Store;
use crate::error::{DaemonError, Result};
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use std::path::{Path, PathBuf};
use uuid::Uuid;

use crate::store_support::satellite::{MAX_CACHED_BYTES, PeerSnapshot};
use crate::store_support::satellite_registry::{
    LinkDirection, MAX_LINKS_PER_PEER, RegistryLink, RegistryPeer,
};
use rsi_common::satellite::{
    ProviderUsageRollupV1, SatelliteHubSessionV1, SatelliteHubSessionsPageV1,
    SatelliteHubSessionsRequestV1, SatelliteLinkConfigV1, SatelliteLinkDirectionV1,
    SatelliteObservationV1, SatellitePeerConfigV1, SatellitePeerV1, SatellitePutLinkRequestV1,
    SatellitePutPeerRequestV1, SatelliteRegistryV1, SatelliteSessionKeyV1,
    SatelliteSessionSummaryV1, SatelliteUuidV1, USAGE_OVERFLOW_PROVIDER, USAGE_ROWS_PER_WINDOW,
    USAGE_WINDOW_1H, USAGE_WINDOW_24H,
};

const USAGE_ROLLUP_SQL: &str = "SELECT COALESCE(provider,'Unknown'), model, effort, count(*),
        COALESCE(SUM(input_tokens),0), COALESCE(SUM(output_tokens),0),
        COALESCE(SUM(cache_creation_tokens),0), COALESCE(SUM(cache_read_tokens),0),
        COALESCE(SUM(reasoning_tokens),0)
     FROM model_invocations
     WHERE admission_status='admitted' AND created_at>=?1
     GROUP BY 1,2,3 ORDER BY 1,2,3";

/// #4049: a model or effort label a satellite may report: a short printable
/// ASCII token, else absent (the health validator refuses anything else).
fn usage_label(value: Option<String>) -> Option<String> {
    value.filter(|label| {
        !label.is_empty()
            && label.len() <= rsi_common::satellite::SATELLITE_MAX_HEALTH_TEXT_BYTES
            && label.bytes().all(|byte| byte.is_ascii_graphic())
    })
}

fn add_usage(into: &mut ProviderUsageRollupV1, row: &ProviderUsageRollupV1) {
    into.invocations = into.invocations.saturating_add(row.invocations);
    into.input_tokens = into.input_tokens.saturating_add(row.input_tokens);
    into.output_tokens = into.output_tokens.saturating_add(row.output_tokens);
    into.cache_creation_tokens = into
        .cache_creation_tokens
        .saturating_add(row.cache_creation_tokens);
    into.cache_read_tokens = into.cache_read_tokens.saturating_add(row.cache_read_tokens);
    into.reasoning_tokens = into.reasoning_tokens.saturating_add(row.reasoning_tokens);
}

/// Live activity counts from one satellite store snapshot.
pub struct SatelliteHealthCounts {
    pub sessions_running: u32,
    pub sessions_waiting_approval: u32,
    pub workers_parked: u32,
    pub open_jobs: u32,
    pub schema_version: i32,
}

// RSI-RELEASED-MIGRATION-BEGIN: satellite-registry-catalog
const REGISTRY_SQL: &str = "CREATE TABLE satellite_registry (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    revision INTEGER NOT NULL CHECK(revision>0),
    updated_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(updated_at))
)";
const PEERS_SQL: &str = "CREATE TABLE satellite_peers (
    id TEXT PRIMARY KEY CHECK(rsi_uuid_is_canonical(id)),
    label TEXT NOT NULL CHECK(length(label)>0 AND length(CAST(label AS BLOB))<=128),
    expected_installation_id TEXT CHECK(expected_installation_id IS NULL OR rsi_uuid_is_canonical(expected_installation_id)),
    enabled INTEGER NOT NULL DEFAULT 0 CHECK(enabled IN (0,1)),
    read_enabled INTEGER NOT NULL DEFAULT 0 CHECK(read_enabled IN (0,1)),
    launch_enabled INTEGER NOT NULL DEFAULT 0 CHECK(launch_enabled IN (0,1)),
    dispatch_enabled INTEGER NOT NULL DEFAULT 0 CHECK(dispatch_enabled IN (0,1)),
    row_version INTEGER NOT NULL DEFAULT 1 CHECK(row_version>0),
    created_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(created_at)),
    updated_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(updated_at)),
    CHECK((read_enabled=0 AND launch_enabled=0 AND dispatch_enabled=0)
        OR (enabled=1 AND expected_installation_id IS NOT NULL))
)";
const LINKS_SQL: &str = "CREATE TABLE satellite_links (
    id TEXT PRIMARY KEY CHECK(rsi_uuid_is_canonical(id)),
    peer_id TEXT NOT NULL REFERENCES satellite_peers(id) ON DELETE RESTRICT,
    direction TEXT NOT NULL CHECK(direction IN ('dial_home_reverse','direct_local_forward')),
    socket_path TEXT NOT NULL UNIQUE CHECK(length(socket_path)>0 AND length(CAST(socket_path AS BLOB))<=107),
    ssh_target TEXT CHECK(ssh_target IS NULL OR length(CAST(ssh_target AS BLOB))<=256),
    trust_reference TEXT NOT NULL CHECK(length(trust_reference)>0 AND length(CAST(trust_reference AS BLOB))<=256),
    enabled INTEGER NOT NULL DEFAULT 0 CHECK(enabled IN (0,1)),
    priority INTEGER NOT NULL DEFAULT 0 CHECK(priority BETWEEN 0 AND 255),
    row_version INTEGER NOT NULL DEFAULT 1 CHECK(row_version>0),
    created_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(created_at)),
    updated_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(updated_at)),
    CHECK(direction!='direct_local_forward' OR ssh_target IS NOT NULL)
)";
const LINK_ORDER_SQL: &str =
    "CREATE INDEX satellite_links_by_peer ON satellite_links(peer_id,enabled DESC,priority,id)";
const LINK_LIMIT_SQL: &str =
    "CREATE TRIGGER satellite_links_limit_insert BEFORE INSERT ON satellite_links
    WHEN (SELECT count(*) FROM satellite_links WHERE peer_id=NEW.peer_id)>=4
    BEGIN SELECT RAISE(ABORT,'satellite peer link limit exceeded'); END";
const OBSERVATIONS_SQL: &str = "CREATE TABLE satellite_observations (
    peer_id TEXT PRIMARY KEY REFERENCES satellite_peers(id) ON DELETE RESTRICT,
    state TEXT NOT NULL CHECK(state IN ('unconfigured','connecting','healthy','degraded','offline','insecure','incompatible','disabled')),
    installation_id TEXT CHECK(installation_id IS NULL OR rsi_uuid_is_canonical(installation_id)),
    incarnation_id TEXT CHECK(incarnation_id IS NULL OR rsi_uuid_is_canonical(incarnation_id)),
    last_observed_at TEXT CHECK(last_observed_at IS NULL OR rsi_rfc3339_nanos_is_canonical(last_observed_at)),
    last_good_summary_json TEXT CHECK(last_good_summary_json IS NULL OR (length(CAST(last_good_summary_json AS BLOB))<=1048576 AND json_valid(last_good_summary_json))),
    last_error TEXT CHECK(last_error IS NULL OR length(CAST(last_error AS BLOB))<=256),
    updated_at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(updated_at)),
    CHECK(state!='healthy' OR (installation_id IS NOT NULL AND incarnation_id IS NOT NULL AND last_observed_at IS NOT NULL))
)";
const CATALOG: [(&str, &str, &str); 6] = [
    ("table", "satellite_registry", REGISTRY_SQL),
    ("table", "satellite_peers", PEERS_SQL),
    ("table", "satellite_links", LINKS_SQL),
    ("index", "satellite_links_by_peer", LINK_ORDER_SQL),
    ("trigger", "satellite_links_limit_insert", LINK_LIMIT_SQL),
    ("table", "satellite_observations", OBSERVATIONS_SQL),
];
// RSI-RELEASED-MIGRATION-END: satellite-registry-catalog

// RSI-RELEASED-MIGRATION-BEGIN: satellite-registry-migration
pub(crate) fn apply_migration(store: &Store, version: i32) -> Result<()> {
    let tx = Transaction::new_unchecked(&store.conn, TransactionBehavior::Immediate)?;
    let predecessor: i32 = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if predecessor != version - 1 {
        return Err(DaemonError::Store(format!(
            "satellite registry migration requires V{}, found V{predecessor}",
            version - 1
        )));
    }
    for (_, _, sql) in CATALOG {
        tx.execute_batch(sql)?;
    }
    tx.execute(
        "INSERT INTO satellite_registry(singleton,revision,updated_at) VALUES(1,1,?1)",
        params![Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true)],
    )?;
    tx.pragma_update(None, "user_version", version)?;
    validate_catalog(&tx)?;
    tx.commit()?;
    Ok(())
}
// RSI-RELEASED-MIGRATION-END: satellite-registry-migration

// RSI-RELEASED-MIGRATION-BEGIN: satellite-registry-validator
pub(crate) fn validate_catalog(conn: &Connection) -> Result<()> {
    for (kind, name, expected) in CATALOG {
        let actual: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type=?1 AND name=?2",
                params![kind, name],
                |row| row.get(0),
            )
            .map_err(|_| {
                DaemonError::Store(format!("satellite registry catalog missing {name}"))
            })?;
        if actual != expected {
            return Err(DaemonError::Store(format!(
                "satellite registry catalog changed {name}"
            )));
        }
    }
    Ok(())
}
// RSI-RELEASED-MIGRATION-END: satellite-registry-validator

fn parse_stored_uuid(value: &str) -> Result<Uuid> {
    let parsed = Uuid::parse_str(value)
        .map_err(|_| DaemonError::Store("invalid satellite registry UUID".into()))?;
    if parsed.is_nil() || parsed.to_string() != value {
        return Err(DaemonError::Store("invalid satellite registry UUID".into()));
    }
    Ok(parsed)
}

pub(super) fn next_registry_revision(tx: &Transaction<'_>, expected: u64) -> Result<i64> {
    let current: i64 = tx.query_row(
        "SELECT revision FROM satellite_registry WHERE singleton=1",
        [],
        |row| row.get(0),
    )?;
    if u64::try_from(current).ok() != Some(expected) {
        return Err(DaemonError::PolicyDenied(
            "satellite registry revision changed; refresh before editing".into(),
        ));
    }
    current
        .checked_add(1)
        .ok_or_else(|| DaemonError::Store("satellite registry revision overflow".into()))
}

pub struct SatelliteRelayPeer {
    pub id: Uuid,
    pub label: String,
    pub revision: u64,
    pub enabled: bool,
    pub read_enabled: bool,
    pub expected_installation: Option<Uuid>,
    pub observed_installation: Option<Uuid>,
    pub observed_incarnation: Option<Uuid>,
    pub quarantined: bool,
    pub links: Vec<SatelliteLinkConfigV1>,
}

impl Store {
    pub fn satellite_registry_revision(&self) -> Result<u64> {
        let revision: i64 = self.conn.query_row(
            "SELECT revision FROM satellite_registry WHERE singleton=1",
            [],
            |row| row.get(0),
        )?;
        u64::try_from(revision)
            .map_err(|_| DaemonError::Store("invalid satellite registry revision".into()))
    }

    pub fn satellite_relay_peer(&self, id: Uuid) -> Result<Option<SatelliteRelayPeer>> {
        let row = self
            .conn
            .query_row(
                "SELECT p.label,p.enabled,p.read_enabled,p.expected_installation_id,
                    o.installation_id,o.incarnation_id,COALESCE(o.state='insecure',0)
             FROM satellite_peers p LEFT JOIN satellite_observations o ON o.peer_id=p.id
             WHERE p.id=?1",
                [id.to_string()],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, bool>(1)?,
                        row.get::<_, bool>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, Option<String>>(5)?,
                        row.get::<_, bool>(6)?,
                    ))
                },
            )
            .optional()?;
        let Some((label, enabled, read_enabled, expected, observed, incarnation, quarantined)) =
            row
        else {
            return Ok(None);
        };
        Ok(Some(SatelliteRelayPeer {
            id,
            label,
            revision: self.satellite_registry_revision()?,
            enabled,
            read_enabled,
            expected_installation: expected.as_deref().map(parse_stored_uuid).transpose()?,
            observed_installation: observed.as_deref().map(parse_stored_uuid).transpose()?,
            observed_incarnation: incarnation.as_deref().map(parse_stored_uuid).transpose()?,
            quarantined,
            links: self.satellite_links_for_peer(id)?,
        }))
    }

    /// Each paired satellite's own provider CLI login probes (#2753), as it
    /// last reported them in its health snapshot: `(label, probes)`. State,
    /// method and check time only. A satellite that reports none is absent.
    pub fn satellite_provider_logins(
        &self,
    ) -> Result<
        Vec<(
            String,
            Vec<rsi_common::provider_login::ProviderLoginHealthV1>,
        )>,
    > {
        let view = self.satellite_registry_view()?;
        Ok(view
            .peers
            .into_iter()
            .filter_map(|peer| {
                let reported =
                    crate::store_support::satellite::reported_health(peer.config.peer_id.0)?;
                (!reported.health.provider_logins.is_empty())
                    .then(|| (peer.config.label, reported.health.provider_logins))
            })
            .collect())
    }

    /// #4069: account plan windows on the hub and every registered host.
    /// Uses cached health only, with explicit unknown/old-peer states.
    pub fn provider_host_plan_windows(
        &self,
        now: DateTime<Utc>,
    ) -> Result<Vec<rsi_common::agent_provider_status::ProviderHostPlanWindowsV1>> {
        use rsi_common::agent_provider_status::{
            PROVIDER_PLAN_STALE_SECS, ProviderHostPlanWindowsV1,
            ProviderPlanWindowsStateV1 as State, bounded_plan_windows,
        };
        let mut hosts = vec![ProviderHostPlanWindowsV1 {
            host: "hub".into(),
            peer_id: None,
            received_at: None,
            state: State::Available,
            snapshots: bounded_plan_windows(self.load_provider_rate_limit_snapshots_at(now)?),
        }];
        for peer in self.satellite_registry_view()?.peers {
            let reported = crate::store_support::satellite::reported_health(peer.config.peer_id.0);
            let received_at = reported.as_ref().map(|reported| reported.received_at);
            let stale = !peer.config.enabled
                || peer
                    .observation
                    .as_ref()
                    .is_none_or(|observation| observation.stale || observation.state != "healthy")
                || received_at
                    .is_some_and(|at| (now - at).num_seconds() > PROVIDER_PLAN_STALE_SECS);
            let (state, snapshots) = match reported {
                None => (State::Unavailable, Vec::new()),
                Some(reported) => match reported.health.plan_windows {
                    None => (State::Unsupported, Vec::new()),
                    Some(snapshots) => (
                        if stale {
                            State::Stale
                        } else {
                            State::Available
                        },
                        snapshots,
                    ),
                },
            };
            hosts.push(ProviderHostPlanWindowsV1 {
                host: peer.config.label,
                peer_id: Some(peer.config.peer_id.0),
                received_at,
                state,
                snapshots,
            });
        }
        Ok(hosts)
    }

    /// Read one bounded operator view from the hub database. No peer socket is
    /// contacted while serving this view.
    pub fn satellite_registry_view(&self) -> Result<SatelliteRegistryV1> {
        let revision = self.satellite_registry_revision()?;
        let mut statement = self.conn.prepare(
            "SELECT id,label,expected_installation_id,enabled,read_enabled,row_version,dispatch_enabled
             FROM satellite_peers ORDER BY label,id LIMIT 129",
        )?;
        let raw = statement.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, bool>(3)?,
                row.get::<_, bool>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, bool>(6)?,
            ))
        })?;
        let mut peers = Vec::new();
        for row in raw {
            let (id, label, expected, enabled, read_enabled, row_version, dispatch_enabled) = row?;
            let peer_id = parse_stored_uuid(&id)?;
            let row_version = u64::try_from(row_version)
                .map_err(|_| DaemonError::Store("invalid satellite peer version".into()))?;
            peers.push(SatellitePeerV1 {
                config: SatellitePeerConfigV1 {
                    peer_id: SatelliteUuidV1(peer_id),
                    label,
                    expected_installation_id: expected
                        .as_deref()
                        .map(parse_stored_uuid)
                        .transpose()?
                        .map(SatelliteUuidV1),
                    enabled,
                    read_enabled,
                    dispatch_enabled,
                },
                row_version,
                links: self.satellite_links_for_peer(peer_id)?,
                observation: self.satellite_observation_for_peer(peer_id)?,
                dispatch_scope: self.satellite_peer_scope(peer_id)?,
                dispatch_project_scope: self.satellite_peer_project_scope(peer_id)?,
            });
        }
        if peers.len() > crate::store_support::satellite::MAX_REGISTERED_PEERS {
            return Err(DaemonError::Store("satellite peer limit exceeded".into()));
        }
        Ok(SatelliteRegistryV1 { revision, peers })
    }

    /// Page a single peer's last good cache. A stale snapshot is still useful
    /// to inspect, but its state travels with every page and it never becomes a
    /// local session in the hub.
    pub fn satellite_cached_sessions_page(
        &self,
        request: &SatelliteHubSessionsRequestV1,
    ) -> Result<SatelliteHubSessionsPageV1> {
        if request.peer_id.0.is_nil()
            || request.limit == 0
            || request.limit > 100
            || request.offset > crate::store_support::satellite::MAX_CACHED_ROWS as u32
        {
            return Err(DaemonError::InvalidParam(
                "invalid satellite cache page request".into(),
            ));
        }
        let view = self.satellite_registry_view()?;
        let peer = view
            .peers
            .into_iter()
            .find(|peer| peer.config.peer_id == request.peer_id)
            .ok_or_else(|| DaemonError::InvalidParam("satellite peer does not exist".into()))?;
        let observation = peer.observation.unwrap_or(SatelliteObservationV1 {
            sessions_running: None,
            workers_parked: None,
            open_jobs: None,
            platform: None,
            state: "unconfigured".into(),
            installation_id: None,
            incarnation_id: None,
            last_observed_at: None,
            last_error: None,
            cached_session_count: 0,
            stale: true,
            manager_launches: Vec::new(),
        });
        let allowed = peer.config.enabled
            && peer.config.read_enabled
            && peer.config.expected_installation_id == observation.installation_id;
        let json: Option<String> = if allowed {
            self.conn
                .query_row(
                    "SELECT last_good_summary_json FROM satellite_observations WHERE peer_id=?1",
                    [request.peer_id.0.to_string()],
                    |row| row.get(0),
                )
                .optional()?
                .flatten()
        } else {
            None
        };
        let rows: Vec<SatelliteSessionSummaryV1> = json
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?
            .unwrap_or_default();
        if rows.len() > crate::store_support::satellite::MAX_CACHED_ROWS {
            return Err(DaemonError::Store(
                "satellite cache row count exceeds limit".into(),
            ));
        }
        let offset = request.offset as usize;
        if offset > rows.len() {
            return Err(DaemonError::InvalidParam(
                "satellite cache offset exceeds row count".into(),
            ));
        }
        let end = (offset + usize::from(request.limit)).min(rows.len());
        let sessions = rows[offset..end]
            .iter()
            .cloned()
            .map(|summary| SatelliteHubSessionV1 {
                key: SatelliteSessionKeyV1 {
                    peer_id: request.peer_id,
                    remote_session_id: summary.session_id,
                },
                summary,
            })
            .collect();
        Ok(SatelliteHubSessionsPageV1 {
            peer_id: request.peer_id,
            observation,
            offset: request.offset,
            sessions,
            next_offset: (end < rows.len()).then_some(end as u32),
        })
    }

    pub(crate) fn satellite_links_for_peer(
        &self,
        peer_id: Uuid,
    ) -> Result<Vec<SatelliteLinkConfigV1>> {
        let mut statement = self.conn.prepare(
            "SELECT id,direction,socket_path,ssh_target,trust_reference,enabled,priority
             FROM satellite_links WHERE peer_id=?1 ORDER BY enabled DESC,priority,id LIMIT 5",
        )?;
        let raw = statement.query_map([peer_id.to_string()], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, bool>(5)?,
                row.get::<_, i64>(6)?,
            ))
        })?;
        let mut links = Vec::new();
        for row in raw {
            let (id, direction, socket_path, ssh_target, trust_reference, enabled, priority) = row?;
            let direction = match direction.as_str() {
                "dial_home_reverse" => SatelliteLinkDirectionV1::DialHomeReverse,
                "direct_local_forward" => SatelliteLinkDirectionV1::DirectLocalForward,
                _ => {
                    return Err(DaemonError::Store(
                        "invalid satellite link direction".into(),
                    ));
                }
            };
            let priority = u8::try_from(priority)
                .map_err(|_| DaemonError::Store("invalid satellite link priority".into()))?;
            links.push(SatelliteLinkConfigV1 {
                link_id: SatelliteUuidV1(parse_stored_uuid(&id)?),
                direction,
                socket_path,
                ssh_target,
                trust_reference,
                enabled,
                priority,
            });
        }
        if links.len() > MAX_LINKS_PER_PEER {
            return Err(DaemonError::Store("satellite link limit exceeded".into()));
        }
        Ok(links)
    }

    fn satellite_observation_for_peer(
        &self,
        peer_id: Uuid,
    ) -> Result<Option<SatelliteObservationV1>> {
        let row = self.conn.query_row(
            "SELECT state,installation_id,incarnation_id,last_observed_at,last_good_summary_json,last_error
             FROM satellite_observations WHERE peer_id=?1",
            [peer_id.to_string()],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                ))
            },
        ).optional()?;
        let Some((state, installation, incarnation, observed, cached, last_error)) = row else {
            return Ok(None);
        };
        let cached_session_count = match cached {
            Some(ref json) => {
                let rows: Vec<SatelliteSessionSummaryV1> = serde_json::from_str(json)?;
                if rows.len() > crate::store_support::satellite::MAX_CACHED_ROWS {
                    return Err(DaemonError::Store(
                        "satellite cached row count exceeds limit".into(),
                    ));
                }
                u32::try_from(rows.len()).map_err(|_| {
                    DaemonError::Store("satellite cached row count exceeds limit".into())
                })?
            }
            None => 0,
        };
        let health = crate::store_support::satellite::reported_health(peer_id);
        Ok(Some(SatelliteObservationV1 {
            sessions_running: health.as_ref().map(|value| value.health.sessions_running),
            workers_parked: health
                .as_ref()
                .and_then(|value| value.health.workers_parked),
            open_jobs: health.as_ref().and_then(|value| value.health.open_jobs),
            platform: crate::store_support::satellite::reported_platform(peer_id),
            stale: state != "healthy",
            state,
            installation_id: installation
                .as_deref()
                .map(parse_stored_uuid)
                .transpose()?
                .map(SatelliteUuidV1),
            incarnation_id: incarnation
                .as_deref()
                .map(parse_stored_uuid)
                .transpose()?
                .map(SatelliteUuidV1),
            last_observed_at: observed
                .as_deref()
                .map(|value| {
                    chrono::DateTime::parse_from_rfc3339(value)
                        .map(|value| value.with_timezone(&Utc))
                        .map_err(|_| {
                            DaemonError::Store("invalid satellite observation timestamp".into())
                        })
                })
                .transpose()?,
            last_error,
            cached_session_count,
            manager_launches: crate::store_support::satellite::reported_health(peer_id)
                .map(|reported| reported.health.manager_launches)
                .unwrap_or_default(),
        }))
    }

    /// Upsert operator-owned peer policy with a global revision fence. Link
    /// rows are separate so editing a label never removes a transport route.
    pub fn put_satellite_peer(
        &self,
        request: &SatellitePutPeerRequestV1,
        satellite_root: &Path,
    ) -> Result<u64> {
        let peer = &request.peer;
        if request.repair_quarantine && peer.expected_installation_id.is_none() {
            return Err(DaemonError::InvalidParam(
                "repair requires an expected satellite installation ID".into(),
            ));
        }
        RegistryPeer {
            id: peer.peer_id.0,
            label: peer.label.clone(),
            expected_installation_id: peer.expected_installation_id.map(|id| id.0),
            enabled: peer.enabled,
            read_enabled: peer.read_enabled,
            launch_enabled: false,
            dispatch_enabled: peer.dispatch_enabled,
            links: Vec::new(),
        }
        .validate(satellite_root)
        .map_err(|message| DaemonError::InvalidParam(message.into()))?;
        if peer.dispatch_enabled && !peer.read_enabled {
            return Err(DaemonError::InvalidParam(
                "dispatch requires read access to the peer".into(),
            ));
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let next = next_registry_revision(&tx, request.expected_registry_revision)?;
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM satellite_peers WHERE id=?1)",
            [peer.peer_id.0.to_string()],
            |row| row.get(0),
        )?;
        if !exists {
            let count: i64 =
                tx.query_row("SELECT count(*) FROM satellite_peers", [], |row| row.get(0))?;
            if count >= crate::store_support::satellite::MAX_REGISTERED_PEERS as i64 {
                return Err(DaemonError::PolicyDenied(
                    "satellite peer limit reached".into(),
                ));
            }
        }
        let now = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
        tx.execute(
            "INSERT INTO satellite_peers(
                id,label,expected_installation_id,enabled,read_enabled,dispatch_enabled,created_at,updated_at)
             VALUES(?1,?2,?3,?4,?5,?7,?6,?6)
             ON CONFLICT(id) DO UPDATE SET
                label=excluded.label,
                expected_installation_id=excluded.expected_installation_id,
                enabled=excluded.enabled,
                read_enabled=excluded.read_enabled,
                dispatch_enabled=excluded.dispatch_enabled,
                row_version=satellite_peers.row_version+1,
                updated_at=excluded.updated_at",
            params![
                peer.peer_id.0.to_string(),
                peer.label,
                peer.expected_installation_id.map(|id| id.0.to_string()),
                peer.enabled,
                peer.read_enabled,
                now,
                peer.dispatch_enabled,
            ],
        )?;
        tx.execute(
            "UPDATE satellite_observations SET state='degraded',
                last_error=CASE WHEN state='insecure' THEN 'operator repair pending recheck'
                    ELSE 'registry changed' END,updated_at=?2
             WHERE peer_id=?1 AND (state!='insecure' OR ?3=1)",
            params![peer.peer_id.0.to_string(), now, request.repair_quarantine],
        )?;
        tx.execute(
            "UPDATE satellite_registry SET revision=?1,updated_at=?2 WHERE singleton=1",
            params![next, now],
        )?;
        tx.commit()?;
        u64::try_from(next).map_err(|_| DaemonError::Store("invalid satellite revision".into()))
    }

    /// Add or update one link. An existing link cannot be silently reassigned
    /// to another peer, and an omitted link is retained until disabled.
    pub fn put_satellite_link(
        &self,
        request: &SatellitePutLinkRequestV1,
        satellite_root: &Path,
    ) -> Result<u64> {
        let link = &request.link;
        let direction = match link.direction {
            SatelliteLinkDirectionV1::DialHomeReverse => LinkDirection::DialHomeReverse,
            SatelliteLinkDirectionV1::DirectLocalForward => LinkDirection::DirectLocalForward,
        };
        RegistryLink {
            id: link.link_id.0,
            direction,
            socket_path: PathBuf::from(&link.socket_path),
            ssh_target: link.ssh_target.clone(),
            trust_reference: link.trust_reference.clone(),
            enabled: link.enabled,
            priority: link.priority,
        }
        .validate(satellite_root)
        .map_err(|message| DaemonError::InvalidParam(message.into()))?;
        if request.peer_id.0.is_nil() {
            return Err(DaemonError::InvalidParam("peer ID is nil".into()));
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let next = next_registry_revision(&tx, request.expected_registry_revision)?;
        let peer_exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM satellite_peers WHERE id=?1)",
            [request.peer_id.0.to_string()],
            |row| row.get(0),
        )?;
        if !peer_exists {
            return Err(DaemonError::InvalidParam(
                "satellite peer does not exist".into(),
            ));
        }
        let existing_peer: Option<String> = tx
            .query_row(
                "SELECT peer_id FROM satellite_links WHERE id=?1",
                [link.link_id.0.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        if existing_peer
            .as_deref()
            .is_some_and(|id| id != request.peer_id.0.to_string())
        {
            return Err(DaemonError::PolicyDenied(
                "satellite link belongs to another peer".into(),
            ));
        }
        let direction = match direction {
            LinkDirection::DialHomeReverse => "dial_home_reverse",
            LinkDirection::DirectLocalForward => "direct_local_forward",
        };
        let now = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
        tx.execute(
            "INSERT INTO satellite_links(
                id,peer_id,direction,socket_path,ssh_target,trust_reference,
                enabled,priority,created_at,updated_at)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?9)
             ON CONFLICT(id) DO UPDATE SET
                direction=excluded.direction,
                socket_path=excluded.socket_path,
                ssh_target=excluded.ssh_target,
                trust_reference=excluded.trust_reference,
                enabled=excluded.enabled,
                priority=excluded.priority,
                row_version=satellite_links.row_version+1,
                updated_at=excluded.updated_at",
            params![
                link.link_id.0.to_string(),
                request.peer_id.0.to_string(),
                direction,
                link.socket_path,
                link.ssh_target,
                link.trust_reference,
                link.enabled,
                link.priority,
                now,
            ],
        )?;
        tx.execute(
            "UPDATE satellite_observations SET state='degraded',last_error='registry changed',updated_at=?2
             WHERE peer_id=?1 AND state!='insecure'",
            params![request.peer_id.0.to_string(), now],
        )?;
        tx.execute(
            "UPDATE satellite_registry SET revision=?1,updated_at=?2 WHERE singleton=1",
            params![next, now],
        )?;
        tx.commit()?;
        u64::try_from(next).map_err(|_| DaemonError::Store("invalid satellite revision".into()))
    }

    /// A hub restart invalidates the former healthy state until the poller
    /// rechecks the forwarded socket and installation identity.
    pub fn mark_satellite_observations_stale(&self) -> Result<()> {
        let now = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
        self.conn.execute(
            "UPDATE satellite_observations SET state='degraded',
                last_error='awaiting identity recheck',updated_at=?1 WHERE state='healthy'",
            [now],
        )?;
        Ok(())
    }

    /// Activity and schema version from one consistent snapshot. Parked workers
    /// use the roster's classification, including its final-handoff rules.
    pub fn satellite_health_counts(&self) -> Result<SatelliteHealthCounts> {
        let _snapshot = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
        let (running, waiting): (i64, i64) = self.conn.query_row(
            "SELECT COALESCE(SUM(status='Running'),0),COALESCE(SUM(status='WaitingApproval'),0)
             FROM sessions WHERE status IN ('Running','WaitingApproval')",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let schema: i32 = self
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))?;
        // Only inspect completed leaves with possible continuation evidence;
        // history without wakes or open jobs never needs transcript reads.
        let mut candidates = self.conn.prepare(
            "SELECT s.id FROM sessions s WHERE s.status='Completed'
               AND s.session_kind NOT IN ('Group','Epic')
               AND (EXISTS(SELECT 1 FROM scheduled_jobs w
                            WHERE w.wake_session_id=s.id AND w.enabled=1)
                 OR EXISTS(SELECT 1 FROM agent_jobs j
                            WHERE j.owner_session_id=s.id AND j.state IN ('queued','running')))",
        )?;
        let ids = candidates.query_map([], |row| row.get::<_, String>(0))?;
        let mut workers_parked = 0u32;
        for id in ids {
            let id = parse_stored_uuid(&id?)?;
            if let Some(session) = self.get_session(id)?
                && self
                    .worker_roster_state(&session)?
                    .is_some_and(|(state, _)| state.is_parked())
            {
                workers_parked = workers_parked.saturating_add(1);
            }
        }
        let open_jobs: i64 = self.conn.query_row(
            "SELECT count(*) FROM agent_jobs WHERE state IN ('queued','running')",
            [],
            |row| row.get(0),
        )?;
        Ok(SatelliteHealthCounts {
            sessions_running: u32::try_from(running).unwrap_or(u32::MAX),
            sessions_waiting_approval: u32::try_from(waiting).unwrap_or(u32::MAX),
            workers_parked,
            open_jobs: u32::try_from(open_jobs).unwrap_or(u32::MAX),
            schema_version: schema,
        })
    }

    /// #4008, keyed by model and effort in #4049: admitted model invocations
    /// and token totals per (provider, model, effort) over the last hour and
    /// the last 24 hours, read from this host's own `model_invocations`.
    /// Counts only. Each window keeps its [`USAGE_ROWS_PER_WINDOW`] largest
    /// buckets by invocations (ties by name); a window with more folds the
    /// rest into one [`USAGE_OVERFLOW_PROVIDER`] row, so the totals stay whole
    /// and the report never exceeds [`rsi_common::satellite::SATELLITE_MAX_USAGE_ROWS`] rows. A model
    /// or effort that is not a short printable token is reported as absent.
    pub fn provider_usage_rollup(&self, now: DateTime<Utc>) -> Result<Vec<ProviderUsageRollupV1>> {
        let mut rows = Vec::new();
        for (window, span) in [
            (USAGE_WINDOW_1H, Duration::hours(1)),
            (USAGE_WINDOW_24H, Duration::hours(24)),
        ] {
            let since = (now - span).to_rfc3339_opts(SecondsFormat::Nanos, true);
            let mut statement = self.conn.prepare(USAGE_ROLLUP_SQL)?;
            let found = statement.query_map(params![since], |row| {
                let count = |index: usize| row.get::<_, i64>(index).map(|n| n.max(0) as u64);
                Ok(ProviderUsageRollupV1 {
                    provider: row.get(0)?,
                    model: usage_label(row.get(1)?),
                    effort: usage_label(row.get(2)?),
                    window: window.to_owned(),
                    invocations: count(3)?,
                    input_tokens: count(4)?,
                    output_tokens: count(5)?,
                    cache_creation_tokens: count(6)?,
                    cache_read_tokens: count(7)?,
                    reasoning_tokens: count(8)?,
                })
            })?;
            let mut buckets: std::collections::BTreeMap<
                (String, Option<String>, Option<String>),
                ProviderUsageRollupV1,
            > = std::collections::BTreeMap::new();
            for row in found {
                let row = row?;
                let key = (row.provider.clone(), row.model.clone(), row.effort.clone());
                match buckets.get_mut(&key) {
                    // Two labels that sanitize to the same key add up.
                    Some(existing) => add_usage(existing, &row),
                    None => {
                        buckets.insert(key, row);
                    }
                }
            }
            let mut ranked: Vec<ProviderUsageRollupV1> = buckets.into_values().collect();
            ranked.sort_by(|a, b| b.invocations.cmp(&a.invocations));
            if ranked.len() > USAGE_ROWS_PER_WINDOW {
                let rest = ranked.split_off(USAGE_ROWS_PER_WINDOW - 1);
                let mut overflow = ProviderUsageRollupV1 {
                    provider: USAGE_OVERFLOW_PROVIDER.to_owned(),
                    window: window.to_owned(),
                    ..Default::default()
                };
                for row in &rest {
                    add_usage(&mut overflow, row);
                }
                ranked.push(overflow);
            }
            rows.extend(ranked);
        }
        Ok(rows)
    }

    /// Persist only bounded read summaries. The peer's conversation bodies are
    /// never part of this record, and only a completed snapshot is healthy.
    pub fn record_satellite_snapshot(&self, peer_id: Uuid, snapshot: &PeerSnapshot) -> Result<()> {
        if peer_id.is_nil() || snapshot.installation_id.is_nil() || snapshot.incarnation_id.is_nil()
        {
            return Err(DaemonError::Store(
                "invalid satellite observation identity".into(),
            ));
        }
        let summary = serde_json::to_string(&snapshot.sessions)?;
        if snapshot.sessions.len() > crate::store_support::satellite::MAX_CACHED_ROWS
            || summary.len() > MAX_CACHED_BYTES
        {
            return Err(DaemonError::Store(
                "satellite observation exceeds cache limit".into(),
            ));
        }
        let now = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
        let changed = self.conn.execute(
            "INSERT INTO satellite_observations(
                peer_id,state,installation_id,incarnation_id,last_observed_at,
                last_good_summary_json,last_error,updated_at)
             VALUES(?1,'healthy',?2,?3,?4,?5,NULL,?4)
             ON CONFLICT(peer_id) DO UPDATE SET
                state='healthy',installation_id=excluded.installation_id,
                incarnation_id=excluded.incarnation_id,
                last_observed_at=excluded.last_observed_at,
                last_good_summary_json=excluded.last_good_summary_json,
                last_error=NULL,updated_at=excluded.updated_at
             WHERE satellite_observations.state!='insecure'",
            params![
                peer_id.to_string(),
                snapshot.installation_id.to_string(),
                snapshot.incarnation_id.to_string(),
                now,
                summary
            ],
        )?;
        if changed == 0 {
            return Err(DaemonError::PolicyDenied(
                "satellite peer is quarantined until operator repair".into(),
            ));
        }
        Ok(())
    }

    /// Record a fixed failure class while retaining the last good summary.
    /// Remote error text is deliberately not written to this table.
    pub fn record_satellite_failure(&self, peer_id: Uuid, failure: SatelliteFailure) -> Result<()> {
        if peer_id.is_nil() {
            return Err(DaemonError::Store("invalid satellite peer identity".into()));
        }
        let now = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
        self.conn.execute(
            "INSERT INTO satellite_observations(peer_id,state,last_error,updated_at)
             VALUES(?1,?2,?3,?4)
             ON CONFLICT(peer_id) DO UPDATE SET
                state=excluded.state,last_error=excluded.last_error,
                updated_at=excluded.updated_at
             WHERE satellite_observations.state!='insecure' OR excluded.state='insecure'",
            params![peer_id.to_string(), failure.state(), failure.reason(), now],
        )?;
        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
pub enum SatelliteFailure {
    Offline,
    Insecure,
    Incompatible,
    Degraded,
}

impl SatelliteFailure {
    const fn state(self) -> &'static str {
        match self {
            Self::Offline => "offline",
            Self::Insecure => "insecure",
            Self::Incompatible => "incompatible",
            Self::Degraded => "degraded",
        }
    }

    const fn reason(self) -> &'static str {
        match self {
            Self::Offline => "peer unavailable",
            Self::Insecure => "socket or identity custody failed",
            Self::Incompatible => "peer read protocol incompatible",
            Self::Degraded => "bounded peer read failed",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsi_common::satellite::SATELLITE_MAX_USAGE_ROWS;

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn inert_registry_survives_restart_without_peers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hub.db");
        let first = Store::open(&path).unwrap();
        assert_eq!(first.satellite_registry_revision().unwrap(), 1);
        let peers: i64 = first
            .conn
            .query_row("SELECT count(*) FROM satellite_peers", [], |row| row.get(0))
            .unwrap();
        assert_eq!(peers, 0);
        validate_catalog(&first.conn).unwrap();
        let peer = Uuid::new_v4();
        let now = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
        first.conn.execute(
            "INSERT INTO satellite_peers(id,label,created_at,updated_at) VALUES(?1,'test peer',?2,?2)",
            params![peer.to_string(), now],
        ).unwrap();
        first
            .record_satellite_snapshot(
                peer,
                &PeerSnapshot {
                    health: None,
                    installation_id: Uuid::new_v4(),
                    incarnation_id: Uuid::new_v4(),
                    sessions: Vec::new(),
                },
            )
            .unwrap();
        first
            .record_satellite_failure(peer, SatelliteFailure::Offline)
            .unwrap();
        drop(first);
        let reopened = Store::open(&path).unwrap();
        assert_eq!(reopened.satellite_registry_revision().unwrap(), 1);
        let (state, cached): (String, String) = reopened
            .conn
            .query_row(
                "SELECT state,last_good_summary_json FROM satellite_observations WHERE peer_id=?1",
                params![peer.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(state, "offline");
        assert_eq!(cached, "[]");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn two_links_share_one_peer_and_constraints_reject_bad_rows() {
        let store = Store::open_in_memory().unwrap();
        let now = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
        let peer = Uuid::new_v4().to_string();
        store.conn.execute(
            "INSERT INTO satellite_peers(id,label,created_at,updated_at) VALUES(?1,'work laptop',?2,?2)",
            params![peer, now],
        ).unwrap();
        for (direction, suffix, target) in [
            ("dial_home_reverse", "reverse", None),
            ("direct_local_forward", "direct", Some("work-laptop")),
        ] {
            store.conn.execute(
                "INSERT INTO satellite_links(id,peer_id,direction,socket_path,ssh_target,trust_reference,created_at,updated_at)
                 VALUES(?1,?2,?3,?4,?5,'ssh-config:work-laptop',?6,?6)",
                params![Uuid::new_v4().to_string(), peer, direction, format!("/tmp/satellites/{suffix}.sock"), target, now],
            ).unwrap();
        }
        let links: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM satellite_links WHERE peer_id=?1",
                params![peer],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(links, 2);
        assert!(
            store
                .conn
                .execute(
                    "UPDATE satellite_peers SET read_enabled=1 WHERE id=?1",
                    params![peer]
                )
                .is_err()
        );
        assert!(store.conn.execute(
            "INSERT INTO satellite_links(id,peer_id,direction,socket_path,trust_reference,created_at,updated_at)
             VALUES(?1,?2,'direct_local_forward','/tmp/satellites/bad.sock','trust',?3,?3)",
            params![Uuid::new_v4().to_string(), peer, now]
        ).is_err());
        for index in 0..2 {
            store.conn.execute(
                "INSERT INTO satellite_links(id,peer_id,direction,socket_path,trust_reference,created_at,updated_at)
                 VALUES(?1,?2,'dial_home_reverse',?3,'trust',?4,?4)",
                params![Uuid::new_v4().to_string(), peer, format!("/tmp/satellites/extra-{index}.sock"), now],
            ).unwrap();
        }
        assert!(store.conn.execute(
            "INSERT INTO satellite_links(id,peer_id,direction,socket_path,trust_reference,created_at,updated_at)
             VALUES(?1,?2,'dial_home_reverse','/tmp/satellites/fifth.sock','trust',?3,?3)",
            params![Uuid::new_v4().to_string(), peer, now]
        ).is_err());
        assert!(store.conn.execute(
            "INSERT INTO satellite_observations(peer_id,state,last_good_summary_json,updated_at)
             VALUES(?1,'offline','not json',?2)",
            params![peer, now]
        ).is_err());
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn operator_registry_fences_edits_and_marks_restarted_cache_stale() {
        let store = Store::open_in_memory().unwrap();
        let root = Path::new("/tmp/satellites");
        let peer_id = SatelliteUuidV1(Uuid::new_v4());
        let installation_id = SatelliteUuidV1(Uuid::new_v4());
        let mut peer = SatellitePeerConfigV1 {
            peer_id,
            label: "work laptop".into(),
            expected_installation_id: None,
            enabled: true,
            read_enabled: false,
            dispatch_enabled: false,
        };
        assert_eq!(
            store
                .put_satellite_peer(
                    &SatellitePutPeerRequestV1 {
                        expected_registry_revision: 1,
                        peer: peer.clone(),
                        repair_quarantine: false,
                    },
                    root,
                )
                .unwrap(),
            2
        );
        let first_link = SatelliteLinkConfigV1 {
            link_id: SatelliteUuidV1(Uuid::new_v4()),
            direction: SatelliteLinkDirectionV1::DialHomeReverse,
            socket_path: "/tmp/satellites/work.sock".into(),
            ssh_target: None,
            trust_reference: "ssh-config:work-laptop".into(),
            enabled: true,
            priority: 0,
        };
        assert_eq!(
            store
                .put_satellite_link(
                    &SatellitePutLinkRequestV1 {
                        expected_registry_revision: 2,
                        peer_id,
                        link: first_link.clone(),
                    },
                    root,
                )
                .unwrap(),
            3
        );
        let second_link = SatelliteLinkConfigV1 {
            link_id: SatelliteUuidV1(Uuid::new_v4()),
            direction: SatelliteLinkDirectionV1::DirectLocalForward,
            socket_path: "/tmp/satellites/work-direct.sock".into(),
            ssh_target: Some("work-laptop".into()),
            trust_reference: "ssh-config:work-laptop".into(),
            enabled: true,
            priority: 1,
        };
        assert_eq!(
            store
                .put_satellite_link(
                    &SatellitePutLinkRequestV1 {
                        expected_registry_revision: 3,
                        peer_id,
                        link: second_link,
                    },
                    root,
                )
                .unwrap(),
            4
        );
        peer.expected_installation_id = Some(installation_id);
        peer.read_enabled = true;
        assert!(
            store
                .put_satellite_peer(
                    &SatellitePutPeerRequestV1 {
                        expected_registry_revision: 2,
                        peer: peer.clone(),
                        repair_quarantine: false,
                    },
                    root,
                )
                .is_err()
        );
        assert_eq!(
            store
                .put_satellite_peer(
                    &SatellitePutPeerRequestV1 {
                        expected_registry_revision: 4,
                        peer: peer.clone(),
                        repair_quarantine: false,
                    },
                    root,
                )
                .unwrap(),
            5
        );
        store
            .record_satellite_snapshot(
                peer_id.0,
                &PeerSnapshot {
                    health: None,
                    installation_id: installation_id.0,
                    incarnation_id: Uuid::new_v4(),
                    sessions: vec![SatelliteSessionSummaryV1 {
                        session_id: SatelliteUuidV1(Uuid::new_v4()),
                        title: Some("remote build".into()),
                        provider: rsi_common::SessionProvider::Codex,
                        status: rsi_common::SessionStatus::Running,
                        working_dir: Some("/remote/worktree".into()),
                        created_at: Utc::now(),
                        updated_at: Utc::now(),
                    }],
                },
            )
            .unwrap();
        let live = store.satellite_registry_view().unwrap();
        assert_eq!(live.revision, 5);
        assert_eq!(live.peers.len(), 1);
        assert_eq!(live.peers[0].links.len(), 2);
        assert_eq!(live.peers[0].observation.as_ref().unwrap().state, "healthy");
        let page = store
            .satellite_cached_sessions_page(&SatelliteHubSessionsRequestV1 {
                peer_id,
                offset: 0,
                limit: 10,
            })
            .unwrap();
        assert_eq!(page.sessions.len(), 1);
        assert_eq!(page.sessions[0].key.peer_id, peer_id);
        assert_eq!(
            page.sessions[0].key.remote_session_id,
            page.sessions[0].summary.session_id
        );
        store.mark_satellite_observations_stale().unwrap();
        let restarted = store.satellite_registry_view().unwrap();
        assert!(restarted.peers[0].observation.as_ref().unwrap().stale);
        assert_eq!(
            restarted.peers[0]
                .observation
                .as_ref()
                .unwrap()
                .cached_session_count,
            1
        );
        peer.enabled = false;
        peer.read_enabled = false;
        store
            .put_satellite_peer(
                &SatellitePutPeerRequestV1 {
                    expected_registry_revision: 5,
                    peer,
                    repair_quarantine: false,
                },
                root,
            )
            .unwrap();
        let disabled = store
            .satellite_cached_sessions_page(&SatelliteHubSessionsRequestV1 {
                peer_id,
                offset: 0,
                limit: 10,
            })
            .unwrap();
        assert!(disabled.sessions.is_empty());
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn cached_remote_sessions_page_beyond_one_hundred_rows() {
        let store = Store::open_in_memory().unwrap();
        let root = Path::new("/tmp/satellites");
        let peer_id = SatelliteUuidV1(Uuid::new_v4());
        let installation_id = SatelliteUuidV1(Uuid::new_v4());
        store
            .put_satellite_peer(
                &SatellitePutPeerRequestV1 {
                    expected_registry_revision: 1,
                    peer: SatellitePeerConfigV1 {
                        peer_id,
                        label: "paged peer".into(),
                        expected_installation_id: Some(installation_id),
                        enabled: true,
                        read_enabled: true,
                        dispatch_enabled: false,
                    },
                    repair_quarantine: false,
                },
                root,
            )
            .unwrap();
        let now = Utc::now();
        let sessions: Vec<SatelliteSessionSummaryV1> = (0..123)
            .map(|index| SatelliteSessionSummaryV1 {
                session_id: SatelliteUuidV1(Uuid::new_v4()),
                title: Some(format!("remote {index}")),
                provider: rsi_common::SessionProvider::Codex,
                status: rsi_common::SessionStatus::Running,
                working_dir: None,
                created_at: now,
                updated_at: now,
            })
            .collect();
        store
            .record_satellite_snapshot(
                peer_id.0,
                &PeerSnapshot {
                    health: None,
                    installation_id: installation_id.0,
                    incarnation_id: Uuid::new_v4(),
                    sessions: sessions.clone(),
                },
            )
            .unwrap();
        let first = store
            .satellite_cached_sessions_page(&SatelliteHubSessionsRequestV1 {
                peer_id,
                offset: 0,
                limit: 100,
            })
            .unwrap();
        assert_eq!(first.sessions.len(), 100);
        assert_eq!(first.next_offset, Some(100));
        let second = store
            .satellite_cached_sessions_page(&SatelliteHubSessionsRequestV1 {
                peer_id,
                offset: first.next_offset.unwrap(),
                limit: 100,
            })
            .unwrap();
        assert_eq!(second.sessions.len(), 23);
        assert_eq!(second.next_offset, None);
        assert_eq!(
            first.sessions[0].key.remote_session_id,
            sessions[0].session_id
        );
        assert_eq!(
            second.sessions[0].key.remote_session_id,
            sessions[100].session_id
        );
        assert_eq!(
            second.sessions[22].key.remote_session_id,
            sessions[122].session_id
        );
        assert!(
            first
                .sessions
                .iter()
                .chain(&second.sessions)
                .all(|row| row.key.peer_id == peer_id)
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn identity_quarantine_survives_edits_and_requires_explicit_repair() {
        let store = Store::open_in_memory().unwrap();
        let root = Path::new("/tmp/satellites");
        let peer_id = SatelliteUuidV1(Uuid::new_v4());
        let installation_id = SatelliteUuidV1(Uuid::new_v4());
        let mut peer = SatellitePeerConfigV1 {
            peer_id,
            label: "work laptop".into(),
            expected_installation_id: Some(installation_id),
            enabled: true,
            read_enabled: true,
            dispatch_enabled: false,
        };
        assert_eq!(
            store
                .put_satellite_peer(
                    &SatellitePutPeerRequestV1 {
                        expected_registry_revision: 1,
                        peer: peer.clone(),
                        repair_quarantine: false,
                    },
                    root,
                )
                .unwrap(),
            2
        );
        let mut link = SatelliteLinkConfigV1 {
            link_id: SatelliteUuidV1(Uuid::new_v4()),
            direction: SatelliteLinkDirectionV1::DialHomeReverse,
            socket_path: "/tmp/satellites/quarantine.sock".into(),
            ssh_target: None,
            trust_reference: "ssh-config:work-laptop".into(),
            enabled: true,
            priority: 0,
        };
        let put_link = |revision, link: SatelliteLinkConfigV1| SatellitePutLinkRequestV1 {
            expected_registry_revision: revision,
            peer_id,
            link,
        };
        store
            .put_satellite_link(&put_link(2, link.clone()), root)
            .unwrap();
        store
            .record_satellite_failure(peer_id.0, SatelliteFailure::Insecure)
            .unwrap();
        let relay_peer = store.satellite_relay_peer(peer_id.0).unwrap().unwrap();
        assert!(relay_peer.quarantined);
        assert_eq!(relay_peer.expected_installation, Some(installation_id.0));
        assert_eq!(relay_peer.links, [link.clone()]);
        assert_eq!(relay_peer.revision, 3);

        peer.label = "renamed laptop".into();
        store
            .put_satellite_peer(
                &SatellitePutPeerRequestV1 {
                    expected_registry_revision: 3,
                    peer: peer.clone(),
                    repair_quarantine: false,
                },
                root,
            )
            .unwrap();
        link.priority = 1;
        store.put_satellite_link(&put_link(4, link), root).unwrap();
        store
            .record_satellite_failure(peer_id.0, SatelliteFailure::Offline)
            .unwrap();
        let snapshot = PeerSnapshot {
            health: None,
            installation_id: installation_id.0,
            incarnation_id: Uuid::new_v4(),
            sessions: vec![],
        };
        assert!(
            store
                .record_satellite_snapshot(peer_id.0, &snapshot)
                .is_err()
        );
        let observation = store
            .satellite_registry_view()
            .unwrap()
            .peers
            .remove(0)
            .observation
            .unwrap();
        assert_eq!(observation.state, "insecure");
        assert!(observation.stale);

        store
            .put_satellite_peer(
                &SatellitePutPeerRequestV1 {
                    expected_registry_revision: 5,
                    peer,
                    repair_quarantine: true,
                },
                root,
            )
            .unwrap();
        let repaired = store
            .satellite_registry_view()
            .unwrap()
            .peers
            .remove(0)
            .observation
            .unwrap();
        assert_eq!(repaired.state, "degraded");
        assert_eq!(
            repaired.last_error.as_deref(),
            Some("operator repair pending recheck")
        );
        store
            .record_satellite_snapshot(peer_id.0, &snapshot)
            .unwrap();
        let healthy = store
            .satellite_registry_view()
            .unwrap()
            .peers
            .remove(0)
            .observation
            .unwrap();
        assert_eq!(healthy.state, "healthy");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn provider_usage_rollup_splits_hour_and_day_by_provider_4008() {
        let store = Store::open_in_memory().unwrap();
        let now = Utc::now();
        let insert = |provider: Option<&str>, admission: &str, age: Duration, tokens: [i64; 5]| {
            store
                .conn
                .execute(
                    "INSERT INTO model_invocations (id,purpose,invocation_kind,foreground,paid_risk,
                         admission_status,status,trigger_source,provider,created_at,input_tokens,
                         output_tokens,cache_creation_tokens,cache_read_tokens,reasoning_tokens)
                     VALUES (?1,'session','cli','foreground','paid',?2,'completed','test',?3,?4,
                         ?5,?6,?7,?8,?9)",
                    params![
                        Uuid::new_v4().to_string(),
                        admission,
                        provider,
                        (now - age).to_rfc3339_opts(SecondsFormat::Nanos, true),
                        tokens[0],
                        tokens[1],
                        tokens[2],
                        tokens[3],
                        tokens[4],
                    ],
                )
                .unwrap();
        };
        insert(
            Some("Claude"),
            "admitted",
            Duration::minutes(10),
            [10, 20, 30, 40, 50],
        );
        insert(
            Some("Claude"),
            "admitted",
            Duration::minutes(50),
            [1, 2, 3, 4, 5],
        );
        insert(
            Some("Claude"),
            "admitted",
            Duration::hours(5),
            [100, 0, 0, 1000, 0],
        );
        insert(Some("Claude"), "admitted", Duration::hours(30), [9_999; 5]);
        insert(
            Some("Codex"),
            "admitted",
            Duration::minutes(5),
            [7, 8, 0, 0, 9],
        );
        insert(Some("Codex"), "denied", Duration::minutes(5), [5_000; 5]);
        insert(None, "admitted", Duration::hours(2), [0; 5]);
        let rows = store.provider_usage_rollup(now).unwrap();
        let find = |provider: &str, window: &str| {
            rows.iter()
                .find(|row| row.provider == provider && row.window == window)
                .cloned()
        };
        assert_eq!(
            find("Claude", "1h"),
            Some(ProviderUsageRollupV1 {
                provider: "Claude".into(),
                window: "1h".into(),
                invocations: 2,
                input_tokens: 11,
                output_tokens: 22,
                cache_creation_tokens: 33,
                cache_read_tokens: 44,
                reasoning_tokens: 55,
                ..Default::default()
            })
        );
        let day = find("Claude", "24h").unwrap();
        assert_eq!(
            (day.invocations, day.input_tokens, day.cache_read_tokens),
            (3, 111, 1044)
        );
        let codex = find("Codex", "24h").unwrap();
        assert_eq!(
            (
                codex.invocations,
                codex.input_tokens,
                codex.reasoning_tokens
            ),
            (1, 7, 9)
        );
        assert_eq!(find("Unknown", "1h"), None);
        assert_eq!(find("Unknown", "24h").unwrap().invocations, 1);
        assert_eq!(rows.len(), 5);
        assert!(rows.len() <= SATELLITE_MAX_USAGE_ROWS);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn provider_usage_rollup_is_keyed_by_model_and_effort_and_capped_4049() {
        let store = Store::open_in_memory().unwrap();
        let now = Utc::now();
        let insert = |provider: &str, model: Option<&str>, effort: Option<&str>, count: usize| {
            for _ in 0..count {
                store
                    .conn
                    .execute(
                        "INSERT INTO model_invocations (id,purpose,invocation_kind,foreground,
                             paid_risk,admission_status,status,trigger_source,provider,model,
                             effort,created_at,input_tokens)
                         VALUES (?1,'session','cli','foreground','paid','admitted','completed',
                             'test',?2,?3,?4,?5,10)",
                        params![
                            Uuid::new_v4().to_string(),
                            provider,
                            model,
                            effort,
                            (now - Duration::minutes(5))
                                .to_rfc3339_opts(SecondsFormat::Nanos, true),
                        ],
                    )
                    .unwrap();
            }
        };
        insert("Claude", Some("claude-opus-5"), Some("xhigh"), 3);
        insert("Claude", Some("claude-opus-5"), Some("high"), 2);
        insert("Claude", Some("claude-sonnet-5"), Some("high"), 1);
        // A label the health validator would refuse is reported as absent.
        insert("Codex", Some("has space"), None, 4);
        insert("Codex", None, None, 1);
        let rows = store.provider_usage_rollup(now).unwrap();
        let hour: Vec<_> = rows.iter().filter(|row| row.window == "1h").collect();
        let find = |provider: &str, model: Option<&str>, effort: Option<&str>| {
            hour.iter()
                .find(|row| {
                    row.provider == provider
                        && row.model.as_deref() == model
                        && row.effort.as_deref() == effort
                })
                .map(|row| row.invocations)
        };
        assert_eq!(
            find("Claude", Some("claude-opus-5"), Some("xhigh")),
            Some(3)
        );
        assert_eq!(find("Claude", Some("claude-opus-5"), Some("high")), Some(2));
        assert_eq!(
            find("Claude", Some("claude-sonnet-5"), Some("high")),
            Some(1)
        );
        assert_eq!(find("Codex", None, None), Some(5));
        assert_eq!(hour.len(), 4);
        assert_eq!(hour[0].invocations, 5, "largest bucket first");

        // Beyond the per-window cap the smallest buckets fold into one row and
        // the window's totals stay whole.
        for index in 0..30 {
            insert("Local", Some(&format!("model-{index:02}")), Some("low"), 1);
        }
        let rows = store.provider_usage_rollup(now).unwrap();
        assert!(rows.len() <= SATELLITE_MAX_USAGE_ROWS);
        let hour: Vec<_> = rows.iter().filter(|row| row.window == "1h").collect();
        assert_eq!(hour.len(), USAGE_ROWS_PER_WINDOW);
        let total: u64 = hour.iter().map(|row| row.invocations).sum();
        assert_eq!(total, 3 + 2 + 1 + 5 + 30);
        let overflow = hour
            .iter()
            .find(|row| row.provider == USAGE_OVERFLOW_PROVIDER)
            .unwrap();
        assert_eq!(
            (overflow.model.as_deref(), overflow.effort.as_deref()),
            (None, None)
        );
        assert!(overflow.invocations >= 2);
        assert_eq!(
            overflow.input_tokens,
            overflow.invocations * 10,
            "folded rows keep their tokens"
        );
    }
}
