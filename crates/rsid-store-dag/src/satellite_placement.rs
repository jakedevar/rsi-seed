use std::collections::{BTreeMap, BTreeSet, HashMap};

use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use rsi_common::dispatch_scope::DispatchScopeRequest;
use rsi_common::satellite_placement::{
    SATELLITE_PLACEMENT_MANAGER_ONLY, SATELLITE_PLACEMENT_OWN_PROJECT_ONLY,
    SATELLITE_PLACEMENT_PEERS_OPERATOR_ONLY, SATELLITE_PLACEMENT_UNKNOWN_PEER,
    SATELLITE_PLACEMENT_VETO_OPERATOR_ONLY, SATELLITE_PLACEMENT_VETOED, SatellitePeerPlacementV1,
    SatellitePlacedRunV1, SatellitePlacementCountsV1, SatellitePlacementSwitchV1,
};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::{Value, json};
use uuid::Uuid;

use super::Store;
use crate::error::{DaemonError, Result};

pub const PLACEMENT_READOUT_HOURS: i64 = 24;
pub const PLACEMENT_READOUT_MAX_RUNS: usize = 32;
const PEER_REGISTRY_MAX_RUNS: usize = 8;

const PEERS_SQL: &str = "SELECT id,label FROM satellite_peers ORDER BY label,id LIMIT 129";
const ENABLED_SWITCH_KEYS_SQL: &str = "SELECT key FROM daemon_settings \
     WHERE key>='satellite_placement:v1:' AND key<'satellite_placement:v1;' \
       AND CASE WHEN json_valid(value) THEN json_extract(value,'$.on') END=1 ORDER BY key";
const PLACED_EXECUTIONS_SQL: &str = "SELECT e.id,e.project_id,e.status,\
       json_extract(e.input_json,'$.issue.display_number'),e.updated_at,\
       json_extract(e.input_json,'$.issue.project_id') \
     FROM topology_executions e \
     WHERE (e.status IN ('accepted','running','cancelling') OR julianday(e.updated_at)>=julianday(?1)) \
       AND (?2 IS NULL OR e.project_id IN (SELECT value FROM json_each(?2))) \
       AND EXISTS(SELECT 1 FROM topology_events v WHERE v.execution_id=e.id AND v.kind='satellite_placement') \
     ORDER BY julianday(e.updated_at) DESC,e.id";
// #9114: hold the claim until a confirmed running start predates the offer's request or the attempt settles/moves off the peer.
const UNREFLECTED_CLAIMS_SQL: &str = "SELECT COUNT(*) FROM topology_executions e \
     WHERE e.status IN ('accepted','running','cancelling') \
       AND (SELECT json_extract(v.payload_json,'$.detail.peer') FROM topology_events v \
             WHERE v.execution_id=e.id AND v.kind='satellite_placement' \
             ORDER BY v.execution_seq DESC LIMIT 1)=?1 \
       AND (NOT EXISTS(SELECT 1 FROM topology_node_attempts a \
             WHERE a.execution_id=e.id AND a.node_kind='session') \
         OR EXISTS(SELECT 1 FROM topology_node_attempts a \
             WHERE a.execution_id=e.id AND a.node_kind='session' \
               AND (a.status IN ('reserved','launching') \
                 OR (a.status='running' AND (a.started_at IS NULL \
                   OR julianday(a.started_at)>=julianday(?2))))))";
const PLACED_EVENTS_SQL: &str = "SELECT attempt_id,kind,json_extract(payload_json,'$.detail'),created_at \
     FROM topology_events WHERE execution_id=?1 \
       AND kind IN ('satellite_placement','satellite_start_intent','satellite_outcome') \
     ORDER BY execution_seq";
const PLACED_ATTEMPTS_SQL: &str = "SELECT id,node_id,node_kind,status,base_commit,result_commit,integrate_action_id \
     FROM topology_node_attempts WHERE execution_id=?1 ORDER BY created_at,rowid";

fn switch_name(project: Uuid, peer: Uuid) -> String {
    format!("{project}:{peer}")
}

fn veto_name(peer: Uuid) -> String {
    format!("veto:{peer}")
}

fn invalid(code: &str) -> DaemonError {
    DaemonError::InvalidParam(code.into())
}

fn denied(code: &str) -> DaemonError {
    DaemonError::PolicyDenied(code.into())
}

fn manager_project(tx: &Transaction<'_>, caller: Uuid, target: Option<Uuid>) -> Result<Uuid> {
    let own = Store::coordinator_project_tx(tx, caller).map_err(|error| match error {
        DaemonError::PolicyDenied(_) => denied(SATELLITE_PLACEMENT_MANAGER_ONLY),
        other => other,
    })?;
    if target.is_some_and(|id| id != own) {
        return Err(invalid(SATELLITE_PLACEMENT_OWN_PROJECT_ONLY));
    }
    Ok(own)
}

pub(crate) struct PlacedRun {
    run: SatellitePlacedRunV1,
    placed_at: DateTime<Utc>,
    live: bool,
}

impl PlacedRun {
    fn ended_on_peer(&self) -> bool {
        matches!(
            self.run.state.as_str(),
            "failed" | "blocked" | "lost" | "cancelled" | "interrupted"
        )
    }

    fn running(&self) -> bool {
        self.live
            && self.run.outcome.is_none()
            && self.run.state != "moved_to_hub"
            && !self.ended_on_peer()
    }

    fn failed(&self) -> bool {
        match self.run.outcome.as_deref() {
            Some(outcome) => matches!(outcome, "refused" | "failed_without_sha" | "abandoned"),
            None => self.ended_on_peer(),
        }
    }
}

struct Attempt {
    id: String,
    node_id: String,
    node_kind: String,
    status: String,
    base_commit: Option<String>,
    result_commit: Option<String>,
    queue_entry_id: Option<String>,
}

fn parse_time(text: &str) -> Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(text)
        .map(|at| at.with_timezone(&Utc))
        .map_err(|_| DaemonError::Store("satellite_placement_time_unreadable".into()))
}

fn parse_uuid(text: &str) -> Result<Uuid> {
    Uuid::parse_str(text)
        .map_err(|_| DaemonError::Store("satellite_placement_id_unreadable".into()))
}

fn decision(on: bool, actor: &str) -> String {
    json!({"on":on,"actor":actor,"at":Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true)})
        .to_string()
}

#[rsid_store_ext::store_ext(SatellitePlacementStore)]
impl Store {
    fn placement_flag(&self, name: &str) -> Result<bool> {
        Ok(self
            .satellite_placement_setting(name)?
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .is_some_and(|value| value["on"] == true))
    }

    /// #8646: placement needs the manager's per-project switch and no operator veto.
    ///
    /// # Errors
    /// A store failure.
    pub fn satellite_placement_allowed(&self, project: Uuid, peer: Uuid) -> Result<bool> {
        Ok(self.placement_flag(&switch_name(project, peer))?
            && !self.placement_flag(&veto_name(peer))?)
    }

    /// # Errors
    /// A store failure.
    pub fn satellite_peer_labels(&self) -> Result<BTreeMap<Uuid, String>> {
        let mut statement = self.conn.prepare_cached(PEERS_SQL)?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter()
            .map(|(id, label)| Ok((parse_uuid(&id)?, label)))
            .collect()
    }

    /// # Errors
    /// A store failure.
    #[cfg(any(test, feature = "test-seam"))]
    pub fn enable_satellite_placement_for_test(&self, project: Uuid, peer: Uuid) -> Result<()> {
        self.set_satellite_placement_setting(&switch_name(project, peer), &decision(true, "test"))
    }

    /// #8646: live runs placed on `peer` that its offer observed at `observed_at` cannot count yet.
    ///
    /// # Errors
    /// A store failure.
    pub fn satellite_placement_claims(
        &self,
        peer: Uuid,
        observed_at: DateTime<Utc>,
    ) -> Result<u32> {
        Ok(self.conn.query_row(
            UNREFLECTED_CLAIMS_SQL,
            params![
                peer.to_string(),
                observed_at.to_rfc3339_opts(SecondsFormat::Nanos, true)
            ],
            |row| row.get(0),
        )?)
    }

    fn placement_switches(&self, project: Uuid) -> Result<Vec<SatellitePlacementSwitchV1>> {
        let mut labels: Vec<(Uuid, String)> = self.satellite_peer_labels()?.into_iter().collect();
        labels.sort_by(|left, right| (&left.1, left.0).cmp(&(&right.1, right.0)));
        labels
            .into_iter()
            .map(|(peer_id, peer_label)| {
                Ok(SatellitePlacementSwitchV1 {
                    peer_id,
                    peer_label,
                    enabled: self.placement_flag(&switch_name(project, peer_id))?,
                    vetoed: self.placement_flag(&veto_name(peer_id))?,
                })
            })
            .collect()
    }

    fn placed_runs(
        &self,
        projects: Option<&BTreeSet<Uuid>>,
        since: DateTime<Utc>,
    ) -> Result<Vec<PlacedRun>> {
        let labels = self.satellite_peer_labels()?;
        let filter = projects.map(serde_json::to_string).transpose()?;
        let mut statement = self.conn.prepare_cached(PLACED_EXECUTIONS_SQL)?;
        let executions = statement
            .query_map(
                params![since.to_rfc3339_opts(SecondsFormat::Nanos, true), filter],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, Option<i64>>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, Option<String>>(5)?,
                    ))
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut runs = Vec::new();
        for (execution, project, status, issue_number, updated_at, issue_project) in executions {
            let Some(project) = project else { continue };
            // #8646: a snapshot naming another project's Issue names no Issue of this one.
            let issue_number =
                issue_number.filter(|_| issue_project.as_deref() == Some(project.as_str()));
            let mut events = self.conn.prepare_cached(PLACED_EVENTS_SQL)?;
            let events = events
                .query_map([&execution], |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, String>(3)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let (mut placed, mut placed_at, mut on_hub) = (None, None, false);
            let mut starts: Vec<(String, Uuid)> = Vec::new();
            let mut outcomes: HashMap<String, String> = HashMap::new();
            for (attempt, kind, detail, created_at) in events {
                let detail: Value = detail
                    .as_deref()
                    .map(serde_json::from_str)
                    .transpose()?
                    .unwrap_or(Value::Null);
                let peer = detail["peer"]
                    .as_str()
                    .and_then(|text| Uuid::parse_str(text).ok());
                match (kind.as_str(), attempt) {
                    ("satellite_placement", _) => {
                        on_hub = detail["host"] != "satellite";
                        if !on_hub {
                            placed = peer;
                            if placed_at.is_none() {
                                placed_at = Some(parse_time(&created_at)?);
                            }
                        }
                    }
                    ("satellite_start_intent", Some(attempt)) => {
                        if let Some(peer) = peer {
                            starts.push((attempt, peer));
                        }
                    }
                    ("satellite_outcome", Some(attempt)) => {
                        if let Some(outcome) = detail["outcome"].as_str() {
                            outcomes.insert(attempt, outcome.to_owned());
                        }
                    }
                    _ => {}
                }
            }
            let Some(peer_id) = starts.last().map(|(_, peer)| *peer).or(placed) else {
                continue;
            };
            let Some(placed_at) = placed_at else { continue };
            let mut attempts = self.conn.prepare_cached(PLACED_ATTEMPTS_SQL)?;
            let attempts = attempts
                .query_map([&execution], |row| {
                    Ok(Attempt {
                        id: row.get(0)?,
                        node_id: row.get(1)?,
                        node_kind: row.get(2)?,
                        status: row.get(3)?,
                        base_commit: row.get(4)?,
                        result_commit: row.get(5)?,
                        queue_entry_id: row.get(6)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let session = starts
                .last()
                .and_then(|(id, _)| attempts.iter().find(|attempt| attempt.id == *id));
            // #8646: only a land of the current attempt's result speaks for the run; a repair supersedes it.
            let land = session
                .and_then(|session| session.result_commit.as_deref())
                .and_then(|commit| {
                    attempts.iter().rev().find(|attempt| {
                        attempt.node_kind == "land"
                            && attempt.base_commit.as_deref() == Some(commit)
                    })
                });
            let primary = land.or(session);
            let state = match primary {
                Some(attempt) => attempt.status.clone(),
                None if on_hub => "moved_to_hub".to_owned(),
                None => "placed".to_owned(),
            };
            let source_commit = land
                .and_then(|land| land.base_commit.clone())
                .or_else(|| session.and_then(|session| session.result_commit.clone()));
            runs.push(PlacedRun {
                live: matches!(status.as_str(), "accepted" | "running" | "cancelling"),
                placed_at,
                run: SatellitePlacedRunV1 {
                    project_id: parse_uuid(&project)?,
                    issue_number,
                    execution_id: parse_uuid(&execution)?,
                    peer_id,
                    peer_label: labels
                        .get(&peer_id)
                        .cloned()
                        .unwrap_or_else(|| "unregistered".to_owned()),
                    node_id: primary.map(|attempt| attempt.node_id.clone()),
                    state,
                    source_commit,
                    queue_entry_id: land
                        .and_then(|land| land.queue_entry_id.as_deref())
                        .and_then(|id| Uuid::parse_str(id).ok()),
                    outcome: primary.and_then(|attempt| outcomes.get(&attempt.id).cloned()),
                    updated_at: parse_time(&updated_at)?,
                },
            });
        }
        Ok(runs)
    }

    /// #8646: counts over every run live or settled in 24 h, the newest of those runs, and whether cut.
    ///
    /// # Errors
    /// A store failure.
    pub fn satellite_placement_readout(
        &self,
        projects: Option<&BTreeSet<Uuid>>,
        now: DateTime<Utc>,
    ) -> Result<(
        Vec<SatellitePlacementCountsV1>,
        Vec<SatellitePlacedRunV1>,
        bool,
    )> {
        let since = now - TimeDelta::hours(PLACEMENT_READOUT_HOURS);
        let runs = self.placed_runs(projects, since)?;
        let mut counts: BTreeMap<(String, Uuid), SatellitePlacementCountsV1> = BTreeMap::new();
        for placed in &runs {
            let run = &placed.run;
            let entry = counts
                .entry((run.peer_label.clone(), run.peer_id))
                .or_insert_with(|| SatellitePlacementCountsV1 {
                    peer_id: run.peer_id,
                    peer_label: run.peer_label.clone(),
                    placed: 0,
                    running: 0,
                    landed: 0,
                    failed: 0,
                });
            let recent = run.updated_at >= since;
            entry.placed += u64::from(placed.placed_at >= since);
            entry.running += u64::from(placed.running());
            entry.landed += u64::from(recent && run.outcome.as_deref() == Some("published"));
            entry.failed += u64::from(recent && placed.failed());
        }
        let truncated = runs.len() > PLACEMENT_READOUT_MAX_RUNS;
        let runs = runs
            .into_iter()
            .take(PLACEMENT_READOUT_MAX_RUNS)
            .map(|placed| placed.run)
            .collect();
        Ok((counts.into_values().collect(), runs, truncated))
    }

    /// #8646: peers with no veto, switch or recent run are absent.
    ///
    /// # Errors
    /// A store failure.
    pub fn satellite_peer_placements(
        &self,
        now: DateTime<Utc>,
    ) -> Result<BTreeMap<Uuid, SatellitePeerPlacementV1>> {
        let mut peers: BTreeMap<Uuid, SatellitePeerPlacementV1> = BTreeMap::new();
        for peer in self.satellite_peer_labels()?.into_keys() {
            if self.placement_flag(&veto_name(peer))? {
                peers.entry(peer).or_default().vetoed = true;
            }
        }
        let mut statement = self.conn.prepare_cached(ENABLED_SWITCH_KEYS_SQL)?;
        let keys = statement
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for key in keys {
            let mut parts = key.rsplit(':');
            let peer = parts.next().and_then(|id| Uuid::parse_str(id).ok());
            let project = parts.next().and_then(|id| Uuid::parse_str(id).ok());
            if let (Some(peer), Some(project)) = (peer, project) {
                peers
                    .entry(peer)
                    .or_default()
                    .enabled_projects
                    .push(project);
            }
        }
        let since = now - TimeDelta::hours(PLACEMENT_READOUT_HOURS);
        for placed in self.placed_runs(None, since)? {
            let peer = peers.entry(placed.run.peer_id).or_default();
            if peer.runs.len() < PEER_REGISTRY_MAX_RUNS {
                peer.runs.push(placed.run);
            } else {
                peer.runs_truncated = true;
            }
        }
        Ok(peers)
    }

    /// #8646: `None` for a request that is not about placement.
    ///
    /// # Errors
    /// A named placement refusal or a store failure.
    pub fn satellite_placement_control(
        &self,
        caller: Option<Uuid>,
        request: &DispatchScopeRequest,
    ) -> Result<Option<Value>> {
        request.validate().map_err(invalid)?;
        let result = match request {
            DispatchScopeRequest::PlacementGet { project_id } => {
                self.satellite_placement_get(caller, *project_id)
            }
            DispatchScopeRequest::PlacementSet {
                project_id,
                peer_id,
                enabled,
                idempotency_key,
            } => self.satellite_placement_set(
                caller,
                *project_id,
                *peer_id,
                *enabled,
                idempotency_key,
            ),
            DispatchScopeRequest::PlacementVeto {
                peer_id,
                vetoed,
                idempotency_key,
            } => self.satellite_placement_veto(caller, *peer_id, *vetoed, idempotency_key),
            DispatchScopeRequest::PlacementPeers {} => self.satellite_placement_peers(caller),
            _ => return Ok(None),
        };
        result.map(Some)
    }

    fn satellite_placement_get(&self, caller: Option<Uuid>, target: Option<Uuid>) -> Result<Value> {
        let tx = self.conn.unchecked_transaction()?;
        let project = match caller {
            Some(session) => manager_project(&tx, session, target)?,
            None => target.ok_or_else(|| invalid("dispatch_scope_invalid_request"))?,
        };
        let (counts, runs, truncated) =
            self.satellite_placement_readout(Some(&BTreeSet::from([project])), Utc::now())?;
        Ok(json!({
            "project_id": project,
            "peers": self.placement_switches(project)?,
            "counts_24h": counts,
            "runs": runs,
            "runs_truncated": truncated,
        }))
    }

    // #8646: a separate operator read, so `ListSatellitePeers` keeps the shape deployed clients decode.
    fn satellite_placement_peers(&self, caller: Option<Uuid>) -> Result<Value> {
        if caller.is_some() {
            return Err(denied(SATELLITE_PLACEMENT_PEERS_OPERATOR_ONLY));
        }
        Ok(json!({ "peers": self.satellite_peer_placements(Utc::now())? }))
    }

    // #8646: one named peer for one project; every other peer is untouched.
    fn satellite_placement_set(
        &self,
        caller: Option<Uuid>,
        target: Option<Uuid>,
        peer: Uuid,
        enabled: bool,
        token: &str,
    ) -> Result<Value> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        // #8646: the switch is the appointed manager's decision; the operator's lever is the veto.
        let session = caller.ok_or_else(|| denied(SATELLITE_PLACEMENT_MANAGER_ONLY))?;
        let project = manager_project(&tx, session, target)?;
        let actor = session.to_string();
        let receipt = format!("receipt:{project}:{actor}:{token}");
        if let Some(saved) = self.satellite_placement_setting(&receipt)? {
            let mut result: Value = serde_json::from_str(&saved)?;
            if result["peer_id"] != json!(peer) || result["enabled"] != json!(enabled) {
                return Err(invalid("dispatch_scope_idempotency_conflict"));
            }
            result["deduplicated"] = json!(true);
            return Ok(result);
        }
        self.require_satellite_peer(&tx, peer)?;
        let vetoed = self.placement_flag(&veto_name(peer))?;
        if enabled && vetoed {
            return Err(denied(SATELLITE_PLACEMENT_VETOED));
        }
        let key = switch_name(project, peer);
        let changed = self.placement_flag(&key)? != enabled;
        if changed {
            self.set_satellite_placement_setting(&key, &decision(enabled, &actor))?;
        }
        let result = json!({"project_id":project,"peer_id":peer,"enabled":enabled,"vetoed":vetoed,"changed":changed,"deduplicated":false});
        self.set_satellite_placement_setting(&receipt, &result.to_string())?;
        tx.commit()?;
        Ok(result)
    }

    // #8646: the veto spans every project and no session may set or lift it.
    fn satellite_placement_veto(
        &self,
        caller: Option<Uuid>,
        peer: Uuid,
        vetoed: bool,
        token: &str,
    ) -> Result<Value> {
        if caller.is_some() {
            return Err(denied(SATELLITE_PLACEMENT_VETO_OPERATOR_ONLY));
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let receipt = format!("receipt:veto:{token}");
        if let Some(saved) = self.satellite_placement_setting(&receipt)? {
            let mut result: Value = serde_json::from_str(&saved)?;
            if result["peer_id"] != json!(peer) || result["vetoed"] != json!(vetoed) {
                return Err(invalid("dispatch_scope_idempotency_conflict"));
            }
            result["deduplicated"] = json!(true);
            return Ok(result);
        }
        self.require_satellite_peer(&tx, peer)?;
        let key = veto_name(peer);
        let changed = self.placement_flag(&key)? != vetoed;
        if changed {
            self.set_satellite_placement_setting(&key, &decision(vetoed, "operator"))?;
        }
        let result = json!({"peer_id":peer,"vetoed":vetoed,"changed":changed,"deduplicated":false});
        self.set_satellite_placement_setting(&receipt, &result.to_string())?;
        tx.commit()?;
        Ok(result)
    }

    fn require_satellite_peer(&self, tx: &Transaction<'_>, peer: Uuid) -> Result<()> {
        tx.query_row(
            "SELECT 1 FROM satellite_peers WHERE id=?1",
            [peer.to_string()],
            |_| Ok(()),
        )
        .optional()?
        .ok_or_else(|| invalid(SATELLITE_PLACEMENT_UNKNOWN_PEER))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsi_common::harness_manager::ConfigureHarnessManagerRequestV1;
    use rsi_common::harness_manager_v2::{
        ConfigureHarnessManagerPolicyRequestV2, ManagerCapabilityV2, ManagerOperatingModeV2,
        ManagerPolicyV2,
    };
    use rsi_common::satellite::{
        SatellitePeerConfigV1, SatellitePutPeerRequestV1, SatelliteUuidV1,
    };
    use rsi_common::types::{Project, SessionKind, SessionStatus};
    use rsid_store::test_support::test_session;
    use std::path::PathBuf;

    fn session(store: &Store, project: Uuid, parent: Option<Uuid>) -> Uuid {
        let mut row = test_session(Uuid::new_v4(), PathBuf::from("/tmp/satellite-placement"));
        row.project_id = Some(project);
        row.parent_id = parent;
        row.session_kind = SessionKind::Standard;
        row.status = SessionStatus::Running;
        store.insert_session(&row).unwrap();
        row.id
    }

    fn managed_project(store: &Store, name: &str) -> (Uuid, Uuid) {
        let project = Uuid::new_v4();
        let now = Utc::now();
        store
            .insert_project(&Project {
                id: project,
                name: name.into(),
                path: None,
                description: None,
                color: Project::DEFAULT_COLOR.into(),
                context_files: None,
                created_at: now,
                updated_at: now,
            })
            .unwrap();
        let seat = session(store, project, None);
        store
            .configure_harness_manager(&ConfigureHarnessManagerRequestV1 {
                project_id: project,
                session_id: seat,
                epic_ids: None,
                group_ids: vec![],
                expected_row_version: 0,
            })
            .unwrap();
        store
            .configure_harness_manager_policy(&ConfigureHarnessManagerPolicyRequestV2 {
                project_id: project,
                expected_scope_version: 1,
                expected_policy_version: 0,
                idempotency_key: name.into(),
                policy: ManagerPolicyV2 {
                    mode: ManagerOperatingModeV2::Execute,
                    capabilities: vec![ManagerCapabilityV2::IssueCoordinate],
                    ..Default::default()
                },
            })
            .unwrap();
        (project, seat)
    }

    fn register(store: &Store, root: &std::path::Path, label: &str) -> Uuid {
        let peer = Uuid::new_v4();
        store
            .put_satellite_peer(
                &SatellitePutPeerRequestV1 {
                    expected_registry_revision: store.satellite_registry_revision().unwrap(),
                    peer: SatellitePeerConfigV1 {
                        peer_id: SatelliteUuidV1(peer),
                        label: label.into(),
                        expected_installation_id: Some(SatelliteUuidV1(Uuid::new_v4())),
                        enabled: true,
                        read_enabled: true,
                        dispatch_enabled: true,
                    },
                    repair_quarantine: false,
                },
                root,
            )
            .unwrap();
        peer
    }

    fn placed_execution(store: &Store, project: Uuid, peer: Uuid, status: &str, at: DateTime<Utc>) {
        let id = Uuid::new_v4().to_string();
        let at = at.to_rfc3339_opts(SecondsFormat::Nanos, true);
        store
            .conn
            .execute(
                "INSERT INTO topology_executions
                     (id,topology_name_snapshot,workflow_id,definition_json,definition_digest,
                      project_id,requested_by_kind,repo_root,base_commit,custody_plan_json,
                      status,input_json,created_at,updated_at)
                 VALUES (?1,'issue-pipeline','w','{}','d',?2,'manager','/r','abc','{}',?3,'{}',?4,?4)",
                params![id, project.to_string(), status, at],
            )
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO topology_events
                     (execution_id,execution_seq,kind,actor_kind,payload_json,created_at)
                 VALUES (?1,1,'satellite_placement','auto_dispatch',?2,?3)",
                params![
                    id,
                    json!({"detail":{"host":"satellite","peer":peer}}).to_string(),
                    at
                ],
            )
            .unwrap();
    }

    #[test]
    fn counts_cover_every_placed_run_and_only_the_detail_is_cut_8646() {
        let store = Store::open_in_memory().unwrap();
        let project = Uuid::new_v4();
        let root = tempfile::tempdir().unwrap();
        let laptop = register(&store, root.path(), "laptop");
        let mac = register(&store, root.path(), "mac");
        let now = Utc::now();
        placed_execution(
            &store,
            project,
            laptop,
            "running",
            now - TimeDelta::hours(30),
        );
        for _ in 0..513 {
            placed_execution(&store, project, mac, "succeeded", now);
        }

        let (counts, runs, truncated) = store
            .satellite_placement_readout(Some(&BTreeSet::from([project])), now)
            .unwrap();
        let counts: Vec<_> = counts
            .iter()
            .map(|count| (count.peer_id, count.placed, count.running))
            .collect();
        assert_eq!(counts, [(laptop, 0, 1), (mac, 513, 0)]);
        assert_eq!((runs.len(), truncated), (PLACEMENT_READOUT_MAX_RUNS, true));
        let peers = store.satellite_peer_placements(now).unwrap();
        assert_eq!(
            (peers[&mac].runs.len(), peers[&mac].runs_truncated),
            (PEER_REGISTRY_MAX_RUNS, true)
        );
        assert_eq!(
            (peers[&laptop].runs.len(), peers[&laptop].runs_truncated),
            (1, false)
        );
    }

    #[test]
    fn only_the_appointed_manager_switches_one_peer_and_the_operator_veto_wins_8646() {
        let store = Store::open_in_memory().unwrap();
        let (project, pm) = managed_project(&store, "placement");
        let (other_project, other) = managed_project(&store, "another");
        let lead = session(&store, project, Some(pm));
        let worker = session(&store, project, Some(lead));
        let root = tempfile::tempdir().unwrap();
        let (mac, laptop) = (
            register(&store, root.path(), "mac"),
            register(&store, root.path(), "laptop"),
        );
        let control = |caller: Option<Uuid>, request: DispatchScopeRequest| {
            store.satellite_placement_control(caller, &request)
        };
        let set = |caller: Option<Uuid>, target: Option<Uuid>, peer: Uuid, key: &str| {
            control(
                caller,
                DispatchScopeRequest::PlacementSet {
                    project_id: target,
                    peer_id: peer,
                    enabled: true,
                    idempotency_key: key.into(),
                },
            )
        };
        let veto = |caller: Option<Uuid>, key: &str| {
            control(
                caller,
                DispatchScopeRequest::PlacementVeto {
                    peer_id: laptop,
                    vetoed: true,
                    idempotency_key: key.into(),
                },
            )
        };
        let refused = |result: Result<Option<Value>>, code: &str| {
            let error = result.unwrap_err().to_string();
            assert!(error.contains(code), "{code}: {error}");
        };
        let allowed =
            |project: Uuid, peer: Uuid| store.satellite_placement_allowed(project, peer).unwrap();

        for caller in [worker, lead] {
            refused(
                set(Some(caller), None, laptop, "not-manager"),
                SATELLITE_PLACEMENT_MANAGER_ONLY,
            );
        }
        refused(
            set(Some(other), Some(project), laptop, "foreign"),
            SATELLITE_PLACEMENT_OWN_PROJECT_ONLY,
        );
        refused(
            set(None, Some(project), laptop, "operator"),
            SATELLITE_PLACEMENT_MANAGER_ONLY,
        );
        assert!(!allowed(project, laptop) && !allowed(project, mac));

        assert_eq!(
            set(Some(pm), None, laptop, "canary").unwrap().unwrap()["changed"],
            true
        );
        assert!(allowed(project, laptop));
        assert!(!allowed(project, mac), "the other peer stays unplaced");
        assert!(!allowed(other_project, laptop));
        refused(
            set(Some(pm), None, Uuid::new_v4(), "unknown"),
            SATELLITE_PLACEMENT_UNKNOWN_PEER,
        );

        refused(
            veto(Some(pm), "manager-veto"),
            SATELLITE_PLACEMENT_VETO_OPERATOR_ONLY,
        );
        veto(None, "operator-veto").unwrap();
        assert!(!allowed(project, laptop));
        refused(
            set(Some(pm), None, laptop, "after-veto"),
            SATELLITE_PLACEMENT_VETOED,
        );
        let read = control(
            Some(pm),
            DispatchScopeRequest::PlacementGet { project_id: None },
        )
        .unwrap()
        .unwrap();
        assert_eq!(read["peers"][0]["peer_id"], json!(laptop));
        assert_eq!(read["peers"][0]["enabled"], true);
        assert_eq!(read["peers"][0]["vetoed"], true);
        assert_eq!(read["peers"][1]["peer_id"], json!(mac));
        assert_eq!(read["peers"][1]["enabled"], false);
        refused(
            control(Some(pm), DispatchScopeRequest::PlacementPeers {}),
            SATELLITE_PLACEMENT_PEERS_OPERATOR_ONLY,
        );
        let listed = control(None, DispatchScopeRequest::PlacementPeers {})
            .unwrap()
            .unwrap();
        let peer = &listed["peers"][laptop.to_string()];
        assert_eq!(
            (&peer["vetoed"], &peer["enabled_projects"]),
            (&json!(true), &json!([project]))
        );
    }

    #[test]
    fn placement_claim_holds_until_confirmed_start_predates_health_request_9114() {
        let store = Store::open_in_memory().unwrap();
        let project = Uuid::new_v4();
        let peer = Uuid::new_v4();
        let base = Utc::now();
        let execution = Uuid::new_v4();
        let attempt = Uuid::new_v4();
        let at_text = |at: DateTime<Utc>| at.to_rfc3339_opts(SecondsFormat::Nanos, true);

        store
            .conn
            .execute(
                "INSERT INTO topology_executions
                     (id,topology_name_snapshot,workflow_id,definition_json,definition_digest,
                      project_id,requested_by_kind,repo_root,base_commit,custody_plan_json,
                      status,input_json,created_at,updated_at)
                 VALUES (?1,'issue-pipeline','w','{}','d',?2,'manager','/r','abc','{}','accepted','{}',?3,?3)",
                params![execution.to_string(), project.to_string(), at_text(base)],
            )
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO topology_events
                     (execution_id,execution_seq,kind,actor_kind,payload_json,created_at)
                 VALUES (?1,1,'satellite_placement','auto_dispatch',?2,?3)",
                params![
                    execution.to_string(),
                    json!({"detail":{"host":"satellite","peer":peer}}).to_string(),
                    at_text(base)
                ],
            )
            .unwrap();
        assert_eq!(
            store
                .satellite_placement_claims(peer, base + TimeDelta::seconds(10))
                .unwrap(),
            1
        );

        let intent_at = base + TimeDelta::seconds(2);
        store
            .conn
            .execute(
                "INSERT INTO topology_node_attempts
                     (id,execution_id,node_id,iteration,attempt_no,node_kind,status,dedup_key,session_id,input_json,created_at,updated_at)
                 VALUES (?1,?2,'implement',0,1,'session','launching',?3,?4,'{}',?5,?5)",
                params![
                    attempt.to_string(),
                    execution.to_string(),
                    format!("dedup-{attempt}"),
                    Uuid::new_v4().to_string(),
                    at_text(intent_at)
                ],
            )
            .unwrap();
        store
            .conn
            .execute(
                "INSERT INTO topology_events
                     (execution_id,execution_seq,attempt_id,kind,actor_kind,payload_json,created_at)
                 VALUES (?1,2,?2,'satellite_start_intent','executor',?3,?4)",
                params![
                    execution.to_string(),
                    attempt.to_string(),
                    json!({"detail":{"peer":peer}}).to_string(),
                    at_text(intent_at)
                ],
            )
            .unwrap();
        assert_eq!(
            store
                .satellite_placement_claims(peer, intent_at + TimeDelta::seconds(5))
                .unwrap(),
            1
        );

        let confirmed_at = base + TimeDelta::seconds(6);
        store
            .conn
            .execute(
                "UPDATE topology_node_attempts SET status='running',started_at=?2,updated_at=?2 WHERE id=?1",
                params![attempt.to_string(), at_text(confirmed_at)],
            )
            .unwrap();
        assert_eq!(
            store
                .satellite_placement_claims(peer, confirmed_at - TimeDelta::seconds(1))
                .unwrap(),
            1
        );
        assert_eq!(
            store
                .satellite_placement_claims(peer, confirmed_at)
                .unwrap(),
            1
        );
        assert_eq!(
            store
                .satellite_placement_claims(peer, confirmed_at + TimeDelta::seconds(1))
                .unwrap(),
            0
        );

        store
            .conn
            .execute(
                "UPDATE topology_node_attempts SET status='succeeded',updated_at=?2 WHERE id=?1",
                params![
                    attempt.to_string(),
                    at_text(confirmed_at + TimeDelta::seconds(2))
                ],
            )
            .unwrap();
        assert_eq!(
            store
                .satellite_placement_claims(peer, confirmed_at - TimeDelta::seconds(5))
                .unwrap(),
            0
        );
    }
}
