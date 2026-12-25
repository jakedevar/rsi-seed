use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use chrono::{DateTime, Utc};
use rsi_common::harness_manager::HarnessManagerConfigV1;
use rsi_common::harness_manager_v2::HarnessManagerPolicyConfigV2;
use rsi_common::manager_intent_observer::{
    CreatedWindowSeries, FULL_REBUILD_TABLES, IGNORED_TABLES, LineageEntry, ObserverDirtySet,
    ResourceSnapshotInputs, SessionRowMeta, SpendAccumulator, apply_record_write,
    apply_session_write, assemble_resources_json, compute_session_spend, created_sessions_json,
    created_window_params, is_terminal_status_str, next_grant_expiry, next_provider_window_reset,
    next_request_deadline,
};
use rsi_common::provider_resources::ResourceProviders;
use rsi_common::types::{Project, SessionKind, SessionProvider, SessionStatus};
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::{Value, json};
use uuid::Uuid;

use super::ManagerIntentObservation;
use super::idle::{INTENT_INPUT_TABLES, IntentInputPin, PinDelta, RowWrite};
use crate::error::Result;
use crate::store::Store;
use crate::store::harness_manager_v2::refused;
use crate::store::manager_coordinator::ManagerCohortMemberV2;
use crate::store::manager_resources::{COHORT_BUDGET, seat::RESERVATION_PARENT_SQL, valid_cost};

const MAX_OBSERVED_PROJECTS: usize = 64;

const BILLING_SETTINGS_SQL: &str = "SELECT json_group_object(key,value) FROM daemon_settings \
     WHERE key IN ('claude_billing_mode','codex_billing_mode','codexappserver_billing_mode',\
                   'pioneer_billing_mode','antigravity_billing_mode',\
                   'billing_login.claude','billing_login.codex')";

struct ProjectObserverCache {
    project: Uuid,
    config: HarnessManagerConfigV1,
    pin: IntentInputPin,
    charge_is_plain: bool,
    foreign_nodes: Vec<Uuid>,
    foreign_scopes: HashSet<(Uuid, i64)>,
    foreign_ids: HashSet<Uuid>,
    lineage: HashMap<Uuid, LineageEntry>,
    epic_leads: HashSet<Uuid>,
    cohort: BTreeMap<Uuid, ManagerCohortMemberV2>,
    checkpoints: HashMap<Uuid, (bool, f64)>,
    root_origins_all: HashMap<Uuid, (String, bool, f64)>,
    root_origins_active: BTreeMap<Uuid, SessionProvider>,
    active_launch_origins: BTreeMap<Uuid, (SessionProvider, Option<Uuid>)>,
    running_rotate_child: HashMap<String, (Uuid, SessionProvider, Uuid)>,
    seat_lineage: BTreeSet<Uuid>,
    capacity_released_version: u64,
    active_counted: BTreeMap<Uuid, ResourceProviders>,
    active_seat: BTreeMap<Uuid, ResourceProviders>,
    spend: SpendAccumulator,
    starting_zero_sessions: HashSet<Uuid>,
    billing_settings_json: String,
    billing_settings_map: BTreeMap<String, String>,
    billing_modes: BTreeMap<String, String>,
    bench_enabled: bool,
    policy: Option<HarnessManagerPolicyConfigV2>,
    pending_op_ids: HashSet<String>,
    created_window: CreatedWindowSeries,
    provider_windows: Value,
    provider_windows_next_reset: Option<DateTime<Utc>>,
    provider_grants: Value,
    provider_grants_next_expiry: Option<DateTime<Utc>>,
    work: Vec<Value>,
    requests: Vec<Value>,
    requests_next_deadline: Option<DateTime<Utc>>,
    resources: Value,
}

#[derive(Default)]
pub(crate) struct ObserverCache {
    projects: Vec<ProjectObserverCache>,
    #[cfg(any(test, feature = "test-seam"))]
    pub(crate) incremental_passes: u64,
    #[cfg(any(test, feature = "test-seam"))]
    pub(crate) full_rebuilds: u64,
}

impl ObserverCache {
    fn take(&mut self, project: Uuid) -> Option<ProjectObserverCache> {
        let idx = self.projects.iter().position(|p| p.project == project)?;
        Some(self.projects.remove(idx))
    }

    fn put(&mut self, cache: ProjectObserverCache) {
        self.projects.retain(|p| p.project != cache.project);
        if self.projects.len() == MAX_OBSERVED_PROJECTS {
            self.projects.remove(0);
        }
        self.projects.push(cache);
    }
}

fn parse_uuid(value: &str) -> Result<Uuid> {
    Uuid::parse_str(value).map_err(|_| refused("manager_v2_invalid_stored_identity"))
}

fn parse_opt_uuid(value: Option<String>) -> Result<Option<Uuid>> {
    value.as_deref().map(parse_uuid).transpose()
}

fn build_resources_value(cache: &ProjectObserverCache, now: DateTime<Utc>) -> Value {
    let (limit, window_hours) = created_window_params(cache.policy.as_ref());
    let times = cache.created_window.timestamps_for(now);
    let usage = crate::store::manager_actions::window_usage(
        &times,
        window_hours,
        limit.unwrap_or(i64::MAX),
        now,
    );
    assemble_resources_json(ResourceSnapshotInputs {
        active_counted: &cache.active_counted,
        active_seat: &cache.active_seat,
        pending_operations: cache.pending_op_ids.len() as i64,
        created_sessions: created_sessions_json(
            usage.used,
            usage.lifetime,
            usage.next_free_at.as_deref(),
            limit,
            window_hours,
        ),
        known_spend_usd: valid_cost(Some(cache.spend.known_total())),
        unknown_spend_observations: cache.spend.unknown_total(),
        billing_modes: &cache.billing_modes,
        provider_windows: &cache.provider_windows,
        provider_grants: &cache.provider_grants,
        bench_enabled: cache.bench_enabled,
        policy: cache.policy.as_ref(),
        charge_is_plain: cache.charge_is_plain,
        cohort_budget: COHORT_BUDGET,
    })
}

impl Store {
    pub(super) fn observe_manager_intent_incremental(
        &self,
        project: Uuid,
        pin: IntentInputPin,
    ) -> Result<Option<ManagerIntentObservation>> {
        let existing = self.manager_intent_idle.borrow_mut().observer.take(project);
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)?;
        let now = Utc::now();
        let outcome = match existing {
            Some(cache) => self.update_observer_cache(cache, pin, now)?,
            None => self.build_observer_cache(project, pin, now)?,
        };
        tx.commit()?;
        if let Some((obs, cache)) = outcome {
            if let Some(cache) = cache {
                self.manager_intent_idle.borrow_mut().observer.put(cache);
            }
            return Ok(Some(obs));
        }
        Ok(None)
    }

    fn finish_cache(
        mut cache: ProjectObserverCache,
        now: DateTime<Utc>,
    ) -> Result<Option<(ManagerIntentObservation, Option<ProjectObserverCache>)>> {
        cache.resources = build_resources_value(&cache, now);
        let obs = ManagerIntentObservation {
            project: cache.project,
            manager_session_id: cache.config.manager_session_id,
            scope_version: cache.config.row_version,
            pin: cache.pin.clone(),
            cohort: cache.cohort.values().cloned().collect(),
            work: cache.work.clone(),
            requests: cache.requests.clone(),
            resources: cache.resources.clone(),
        };
        Ok(Some((obs, Some(cache))))
    }

    fn reload_all_spend(
        &self,
        config: &HarnessManagerConfigV1,
        foreign: &[Uuid],
    ) -> Result<(SpendAccumulator, HashSet<Uuid>)> {
        let ledgers = [(config.manager_session_id, config.row_version)];
        let mut spend = SpendAccumulator::new();
        let mut starting = HashSet::new();
        for (id, known, unknown, sz) in
            self.manager_v2_scoped_spend_breakdown(config, &ledgers, foreign)?
        {
            spend.set(id, known, unknown);
            if sz {
                starting.insert(id);
            }
        }
        Ok((spend, starting))
    }

    fn load_billing_settings(&self) -> Result<(String, BTreeMap<String, String>)> {
        let json: String = self
            .conn
            .prepare_cached(BILLING_SETTINGS_SQL)?
            .query_row([], |r| r.get(0))?;
        Ok((json.clone(), serde_json::from_str(&json)?))
    }

    fn load_observer_policy(
        &self,
        config: &HarnessManagerConfigV1,
    ) -> Result<Option<HarnessManagerPolicyConfigV2>> {
        match self.manager_policy_for_config(config) {
            Ok(policy) => Ok(policy),
            Err(crate::error::DaemonError::InvalidParam(_)) => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn load_observer_provider_grants(
        &self,
        project: Uuid,
        policy: Option<&HarnessManagerPolicyConfigV2>,
        now: DateTime<Utc>,
    ) -> Result<Value> {
        match policy {
            Some(g) if !g.policy.provider_grants.is_empty() => Ok(serde_json::to_value(
                self.provider_grant_statuses(project, &g.policy.provider_grants, now)?,
            )?),
            _ => Ok(json!([])),
        }
    }

    fn build_observer_cache(
        &self,
        project: Uuid,
        pin: IntentInputPin,
        now: DateTime<Utc>,
    ) -> Result<Option<(ManagerIntentObservation, Option<ProjectObserverCache>)>> {
        let Some(config) = self.get_harness_manager(project)? else {
            return Ok(None);
        };
        #[cfg(any(test, feature = "test-seam"))]
        {
            self.manager_intent_idle.borrow_mut().observer.full_rebuilds += 1;
        }
        let cohort_vec = self.manager_v2_cohort(&config)?;
        let work = self.manager_v2_work_rows(&config, None)?;
        let requests = self.manager_v2_request_rows(&config, None, "", 129, true)?;
        let charge = self.manager_v2_own_charge(&config)?;
        if !charge.below.is_empty() {
            let resources = self.manager_v2_resource_snapshot_in(&config, Some(&cohort_vec))?;
            return Ok(Some((
                ManagerIntentObservation {
                    project,
                    manager_session_id: config.manager_session_id,
                    scope_version: config.row_version,
                    pin,
                    cohort: cohort_vec,
                    work,
                    requests,
                    resources,
                },
                None,
            )));
        }
        #[cfg(any(test, feature = "test-seam"))]
        {
            self.manager_intent_idle
                .borrow_mut()
                .snapshot_recomputations += 1;
        }
        let (foreign_scopes, foreign_ids) = if charge.foreign.is_empty() {
            (HashSet::new(), HashSet::new())
        } else {
            self.load_foreign_state(project, &charge.foreign)?
        };
        let cohort_ids: Vec<Uuid> = cohort_vec.iter().map(|m| m.session.id).collect();
        let (billing_settings_json, billing_settings_map) = self.load_billing_settings()?;
        let policy = self.load_observer_policy(&config)?;
        let provider_windows =
            serde_json::to_value(self.load_provider_rate_limit_snapshots_at(now)?)?;
        let (spend, starting_zero_sessions) = self.reload_all_spend(&config, &charge.foreign)?;
        let epic_leads = self
            .conn
            .prepare_cached("SELECT lead_session_id FROM sessions WHERE id IN (SELECT value FROM json_each(?1)) AND lead_session_id IS NOT NULL")?
            .query_map([serde_json::to_string(&config.epic_ids)?], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .iter()
            .map(|id| parse_uuid(id))
            .collect::<Result<HashSet<_>>>()?;
        let root_origins_all = self
            .conn
            .prepare_cached("SELECT session_id,provider,zero_origin,known_floor_usd FROM manager_root_resource_origins WHERE project_id=?1")?
            .query_map([project.to_string()], |r| {
                Ok((r.get::<_, String>(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .map(|(id, p, z, f)| Ok((parse_uuid(&id)?, (p, z, f))))
            .collect::<Result<HashMap<_, _>>>()?;
        let pending_op_ids = self
            .conn
            .prepare_cached("SELECT id FROM harness_manager_v2_operations WHERE project_id=?1 AND manager_session_id=?2 AND scope_version=?3 AND state IN ('queued','running')")?
            .query_map(
                params![project.to_string(), config.manager_session_id.to_string(), config.row_version],
                |r| r.get(0),
            )?
            .collect::<rusqlite::Result<HashSet<_>>>()?;
        let mut created_window = CreatedWindowSeries::default();
        created_window.op_times = self.manager_v2_created_operation_times(&config, None)?;
        created_window.other_times = self.manager_v2_created_other_times(&config)?;
        created_window.rebuild();
        let mut cache = ProjectObserverCache {
            project,
            pin,
            charge_is_plain: charge.is_plain(),
            foreign_nodes: charge.foreign,
            foreign_scopes,
            foreign_ids,
            lineage: self.load_observer_lineage(&config)?,
            epic_leads,
            checkpoints: self.load_observer_checkpoints(&config, None)?,
            root_origins_all,
            root_origins_active: self
                .manager_v2_root_origins(project)?
                .into_iter()
                .map(|(id, o)| (id, o.provider))
                .collect(),
            active_launch_origins: self.load_active_launch_origins(&config)?,
            running_rotate_child: self.load_running_rotate_child(&config, &cohort_ids)?,
            cohort: cohort_vec.into_iter().map(|m| (m.session.id, m)).collect(),
            seat_lineage: self.manager_v2_seat_lineage(&config, std::iter::empty())?,
            capacity_released_version:
                crate::model_control::call_control::capacity_released_version(),
            active_counted: BTreeMap::new(),
            active_seat: BTreeMap::new(),
            spend,
            starting_zero_sessions,
            billing_settings_json,
            billing_settings_map,
            billing_modes: self.billing_modes()?,
            bench_enabled: self
                .get_daemon_setting("bench.enabled")?
                .is_some_and(|v| v == "true"),
            pending_op_ids,
            created_window,
            provider_windows_next_reset: next_provider_window_reset(now, &provider_windows),
            provider_windows,
            provider_grants: self.load_observer_provider_grants(project, policy.as_ref(), now)?,
            provider_grants_next_expiry: next_grant_expiry(now, policy.as_ref()),
            policy,
            work,
            requests_next_deadline: next_request_deadline(now, &requests),
            requests,
            config,
            resources: Value::Null,
        };
        self.recompute_observer_active_split(&mut cache)?;
        Self::finish_cache(cache, now)
    }

    fn classify_writes(
        &self,
        cache: &mut ProjectObserverCache,
        writes: Vec<RowWrite>,
    ) -> Result<ObserverDirtySet> {
        let mut d = ObserverDirtySet::default();
        let mut seen = HashSet::with_capacity(writes.len());
        for w in writes {
            if !seen.insert((w.table_idx, w.delete, w.rowid)) {
                continue;
            }
            let table = INTENT_INPUT_TABLES[usize::from(w.table_idx)];
            if IGNORED_TABLES.contains(&table) {
                continue;
            }
            if FULL_REBUILD_TABLES.contains(&table) {
                d.full = true;
                break;
            }
            match table {
                "daemon_settings" => d.daemon_settings = true,
                "provider_rate_limit_windows" => d.provider_windows = true,
                "manager_review_findings" => d.work = true,
                "harness_manager_scopes"
                | "manager_root_resource_origins"
                | "harness_manager_v2_entities"
                | "harness_manager_v2_policies"
                | "harness_manager_v2_work_facts"
                | "manager_review_receipts"
                | "harness_manager_messages"
                | "harness_manager_v2_events"
                | "manager_root_successions"
                | "topology_executions"
                | "topology_node_attempts" => {
                    if w.delete || self.rowid_matches_project(table, w.rowid, cache.project)? {
                        match table {
                            "harness_manager_v2_policies" => {
                                d.policy = true;
                                d.requests = true;
                            }
                            "harness_manager_v2_work_facts" | "manager_review_receipts" => {
                                d.work = true;
                            }
                            "harness_manager_messages" | "harness_manager_v2_events" => {
                                d.requests = true;
                            }
                            "manager_root_successions" => d.created_other = true,
                            "topology_executions" | "topology_node_attempts" => {
                                d.created_other = true;
                                if !cache.foreign_scopes.is_empty() {
                                    d.foreign = true;
                                }
                            }
                            _ => {
                                d.full = true;
                                break;
                            }
                        }
                    }
                }
                "manager_review_assignments" => {
                    if w.delete {
                        d.full = true;
                        break;
                    }
                    let row: Option<(String, Option<String>)> = self
                        .conn
                        .prepare_cached("SELECT project_id,action_operation_id FROM manager_review_assignments WHERE rowid=?1")?
                        .query_row([w.rowid], |r| Ok((r.get(0)?, r.get(1)?)))
                        .optional()?;
                    if let Some((p, op)) = row
                        && parse_uuid(&p)? == cache.project
                    {
                        d.work = true;
                        if let Some(op) = op {
                            d.created_ops.insert(op);
                        }
                    }
                }
                "session_summaries" | "session_tags" => {
                    if w.delete {
                        d.cohort_sessions.extend(cache.cohort.keys().copied());
                    } else {
                        let sql = if table == "session_summaries" {
                            "SELECT session_id FROM session_summaries WHERE rowid=?1"
                        } else {
                            "SELECT session_id FROM session_tags WHERE rowid=?1"
                        };
                        let sid: Option<String> = self
                            .conn
                            .prepare_cached(sql)?
                            .query_row([w.rowid], |r| r.get(0))
                            .optional()?;
                        if let Some(sid) = parse_opt_uuid(sid)?
                            && cache.cohort.contains_key(&sid)
                        {
                            d.cohort_sessions.insert(sid);
                        }
                    }
                }
                "harness_manager_v2_operations" if !w.delete => {
                    let row: Option<(String, String, String, i64, String, String)> = self
                        .conn
                        .prepare_cached("SELECT id,project_id,manager_session_id,scope_version,state,kind FROM harness_manager_v2_operations WHERE rowid=?1")?
                        .query_row([w.rowid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))
                        .optional()?;
                    if let Some((id, p, m, sv, state, kind)) = row
                        && parse_uuid(&p)? == cache.project
                    {
                        let mgr = parse_uuid(&m)?;
                        if mgr == cache.config.manager_session_id && sv == cache.config.row_version
                        {
                            if matches!(state.as_str(), "queued" | "running") {
                                cache.pending_op_ids.insert(id.clone());
                            } else {
                                cache.pending_op_ids.remove(&id);
                            }
                            if kind == "lifecycle_action" {
                                d.created_ops.insert(id);
                            }
                        }
                        if kind == "lifecycle_action" && cache.foreign_scopes.contains(&(mgr, sv)) {
                            d.foreign = true;
                        }
                    }
                }
                "harness_manager_v2_records" if !w.delete => {
                    if !self.classify_record_write(cache, w.rowid, &mut d)? {
                        break;
                    }
                }
                "sessions" if !w.delete => {
                    if !self.classify_session_write(cache, w.rowid, &mut d)? {
                        break;
                    }
                }
                "model_invocations" if !w.delete => {
                    let row: Option<(String, Option<String>, Option<String>, String)> = self
                        .conn
                        .prepare_cached("SELECT id,session_id,project_id,purpose FROM model_invocations WHERE rowid=?1")?
                        .query_row([w.rowid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                        .optional()?;
                    if let Some((id, sid, pid, purpose)) = row {
                        let sid = parse_opt_uuid(sid)?;
                        let in_project = parse_opt_uuid(pid)? == Some(cache.project);
                        if cache
                            .policy
                            .as_ref()
                            .is_some_and(|p| !p.policy.provider_grants.is_empty())
                        {
                            d.provider_grants = true;
                        }
                        let in_lineage = sid.is_some_and(|s| cache.lineage.contains_key(&s));
                        if let Some(sid) = sid.filter(|_| in_lineage) {
                            d.cohort_sessions.insert(sid);
                            d.spend_sessions.insert(sid);
                            d.active = true;
                            if cache.active_launch_origins.contains_key(&sid) {
                                d.launch_origins = true;
                            }
                        }
                        if (in_project || in_lineage)
                            && (purpose == "session.rotate.child"
                                || cache.running_rotate_child.contains_key(&id))
                        {
                            d.rotate_child = true;
                            d.active = true;
                        }
                    }
                }
                _ => {
                    d.full = true;
                    break;
                }
            }
        }
        Ok(d)
    }

    fn classify_record_write(
        &self,
        cache: &ProjectObserverCache,
        rowid: i64,
        d: &mut ObserverDirtySet,
    ) -> Result<bool> {
        let row: Option<(String, String, i64, String, String, Option<String>)> = self
            .conn
            .prepare_cached("SELECT project_id,manager_session_id,scope_version,kind,record_key,epic_id FROM harness_manager_v2_records WHERE rowid=?1")?
            .query_row([rowid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))
            .optional()?;
        let Some((p, m, sv, kind, key, epic)) = row else {
            return Ok(true);
        };
        if parse_uuid(&p)? != cache.project {
            return Ok(true);
        }
        Ok(apply_record_write(
            &kind,
            &key,
            parse_uuid(&m)?,
            sv,
            parse_opt_uuid(epic)?,
            cache.config.manager_session_id,
            cache.config.row_version,
            &cache.config.epic_ids,
            &cache.foreign_scopes,
            &cache.lineage,
            d,
        ))
    }

    fn classify_session_write(
        &self,
        cache: &mut ProjectObserverCache,
        rowid: i64,
        d: &mut ObserverDirtySet,
    ) -> Result<bool> {
        type Row = (
            String,
            Option<String>,
            Option<String>,
            String,
            Option<String>,
            i64,
            Option<String>,
        );
        let row: Option<Row> = self
            .conn
            .prepare_cached("SELECT id,parent_id,project_id,session_kind,continued_from,rotation_depth,lead_session_id FROM sessions WHERE rowid=?1")?
            .query_row([rowid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)))
            .optional()?;
        let Some((id, parent, project, kind, cont, depth, lead)) = row else {
            return Ok(true);
        };
        let id = parse_uuid(&id)?;
        let has_launch = cache.active_launch_origins.contains_key(&id);
        let has_root = cache.root_origins_all.contains_key(&id);
        Ok(apply_session_write(
            cache.project,
            SessionRowMeta {
                id,
                parent_id: parse_opt_uuid(parent)?,
                project_id: parse_opt_uuid(project)?,
                session_kind: kind,
                continued_from: parse_opt_uuid(cont)?,
                rotation_depth: depth,
                lead_session_id: parse_opt_uuid(lead)?,
            },
            &mut cache.lineage,
            &mut cache.foreign_ids,
            &cache.epic_leads,
            !cache.requests.is_empty(),
            has_launch,
            has_root,
            &cache.seat_lineage,
            d,
        ))
    }

    fn update_observer_cache(
        &self,
        mut cache: ProjectObserverCache,
        pin: IntentInputPin,
        now: DateTime<Utc>,
    ) -> Result<Option<(ManagerIntentObservation, Option<ProjectObserverCache>)>> {
        let writes = match pin.delta_since(&cache.pin) {
            PinDelta::FullRefresh => return self.build_observer_cache(cache.project, pin, now),
            PinDelta::Writes(writes) => writes,
        };
        let mut d = self.classify_writes(&mut cache, writes)?;
        if d.full {
            return self.build_observer_cache(cache.project, pin, now);
        }
        if d.config {
            let Some(nc) = self.get_harness_manager(cache.project)? else {
                return Ok(None);
            };
            if nc.manager_session_id != cache.config.manager_session_id
                || nc.row_version != cache.config.row_version
                || nc.epic_ids != cache.config.epic_ids
                || nc.scope_mode != cache.config.scope_mode
                || nc.group_ids != cache.config.group_ids
                || nc.current_session_id != cache.config.current_session_id
                || nc.updated_at != cache.config.updated_at
            {
                return self.build_observer_cache(cache.project, pin, now);
            }
        }
        if d.foreign {
            let (scopes, foreign) = self.load_foreign_state(cache.project, &cache.foreign_nodes)?;
            if foreign != cache.foreign_ids {
                for id in cache.foreign_ids.symmetric_difference(&foreign) {
                    if cache.lineage.contains_key(id) {
                        d.spend_sessions.insert(*id);
                    }
                }
                cache.foreign_ids = foreign;
                d.active = true;
            }
            cache.foreign_scopes = scopes;
        }
        if !cache.starting_zero_sessions.is_empty() && pin.event_inserts_changed(&cache.pin) {
            d.spend_sessions
                .extend(cache.starting_zero_sessions.iter().copied());
        }
        if d.daemon_settings {
            let (new_json, new_map) = self.load_billing_settings()?;
            if new_json != cache.billing_settings_json {
                cache.billing_settings_json = new_json;
                cache.billing_settings_map = new_map;
                d.all_spend = true;
            }
            cache.billing_modes = self.billing_modes()?;
            cache.bench_enabled = self
                .get_daemon_setting("bench.enabled")?
                .is_some_and(|v| v == "true");
            d.provider_windows = true;
        }
        if d.policy {
            cache.policy = self.load_observer_policy(&cache.config)?;
            d.provider_grants = true;
        }
        if d.provider_windows
            || cache
                .provider_windows_next_reset
                .is_some_and(|reset| now >= reset)
        {
            cache.provider_windows =
                serde_json::to_value(self.load_provider_rate_limit_snapshots_at(now)?)?;
            cache.provider_windows_next_reset =
                next_provider_window_reset(now, &cache.provider_windows);
        }
        if d.provider_grants
            || cache
                .provider_grants_next_expiry
                .is_some_and(|exp| now >= exp)
        {
            cache.provider_grants =
                self.load_observer_provider_grants(cache.project, cache.policy.as_ref(), now)?;
            cache.provider_grants_next_expiry = next_grant_expiry(now, cache.policy.as_ref());
        }
        for id in d.checkpoint_ids {
            if let Some(cp) = self
                .load_observer_checkpoints(&cache.config, Some(id))?
                .remove(&id)
            {
                cache.checkpoints.insert(id, cp);
            } else {
                cache.checkpoints.remove(&id);
            }
        }
        if d.launch_origins {
            cache.active_launch_origins = self.load_active_launch_origins(&cache.config)?;
        }
        if !d.cohort_sessions.is_empty() {
            for id in d.cohort_sessions {
                self.refresh_single_cohort_member(&mut cache, id)?;
                if cache.cohort.len() > COHORT_BUDGET {
                    return self.build_observer_cache(cache.project, pin, now);
                }
            }
            if !cache.running_rotate_child.is_empty() {
                d.rotate_child = true;
            }
            d.active = true;
        }
        if d.rotate_child {
            let cohort_ids: Vec<Uuid> = cache.cohort.keys().copied().collect();
            cache.running_rotate_child =
                self.load_running_rotate_child(&cache.config, &cohort_ids)?;
        }
        if d.seat_lineage {
            cache.seat_lineage = self.manager_v2_seat_lineage(&cache.config, std::iter::empty())?;
            d.active = true;
        }
        let cap_ver = crate::model_control::call_control::capacity_released_version();
        if cap_ver != cache.capacity_released_version {
            cache.capacity_released_version = cap_ver;
            d.active = true;
        }
        if d.active {
            if !cache.root_origins_all.is_empty() {
                cache.root_origins_active = self
                    .manager_v2_root_origins(cache.project)?
                    .into_iter()
                    .map(|(id, o)| (id, o.provider))
                    .collect();
            }
            self.recompute_observer_active_split(&mut cache)?;
        }
        if d.all_spend {
            let (spend, starting) = self.reload_all_spend(&cache.config, &cache.foreign_nodes)?;
            cache.spend = spend;
            cache.starting_zero_sessions = starting;
        } else {
            for id in d.spend_sessions {
                self.refresh_single_session_spend(&mut cache, id)?;
            }
        }
        let mut dirty_created = d.created_other;
        for op_id in d.created_ops {
            if let Some(entry) = self
                .manager_v2_created_operation_times(&cache.config, Some(&op_id))?
                .remove(&op_id)
            {
                cache.created_window.op_times.insert(op_id, entry);
            } else {
                cache.created_window.op_times.remove(&op_id);
            }
            dirty_created = true;
        }
        if d.created_other {
            cache.created_window.other_times =
                self.manager_v2_created_other_times(&cache.config)?;
        }
        if dirty_created {
            cache.created_window.rebuild();
        }
        if d.work {
            cache.work = self.manager_v2_work_rows(&cache.config, None)?;
        }
        if d.requests
            || cache
                .requests_next_deadline
                .is_some_and(|deadline| now >= deadline)
        {
            cache.requests = self.manager_v2_request_rows(&cache.config, None, "", 129, true)?;
            cache.requests_next_deadline = next_request_deadline(now, &cache.requests);
        }
        cache.pin = pin;
        #[cfg(any(test, feature = "test-seam"))]
        {
            self.manager_intent_idle
                .borrow_mut()
                .observer
                .incremental_passes += 1;
        }
        Self::finish_cache(cache, now)
    }

    fn refresh_single_cohort_member(
        &self,
        cache: &mut ProjectObserverCache,
        id: Uuid,
    ) -> Result<()> {
        let Some(entry) = cache.lineage.get(&id).cloned() else {
            cache.cohort.remove(&id);
            return Ok(());
        };
        let status_row: Option<(String, String)> = self
            .conn
            .prepare_cached("SELECT status,session_kind FROM sessions WHERE id=?1")?
            .query_row([id.to_string()], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        let Some((status, kind)) = status_row else {
            cache.cohort.remove(&id);
            return Ok(());
        };
        let is_live = !is_terminal_status_str(&status)
            || (cache.config.epic_ids.contains(&id) && kind == "Epic")
            || cache.epic_leads.contains(&id)
            || self
                .conn
                .prepare_cached("SELECT EXISTS(SELECT 1 FROM model_invocations WHERE session_id=?1 AND admission_status='admitted' AND status IN ('running','cancellation_requested'))")?
                .query_row([id.to_string()], |r| r.get::<_, bool>(0))?;
        if !is_live {
            cache.cohort.remove(&id);
            return Ok(());
        }
        let Some(session) = self.get_session(id)? else {
            cache.cohort.remove(&id);
            return Ok(());
        };
        let attributed = session.project_id == Some(cache.config.project_id)
            || (session.project_id.is_some_and(Project::is_home_id)
                && self.appointment_admission_project_for_lineage(id)?
                    == Some(cache.config.project_id));
        if !attributed {
            return Err(refused("manager_v2_cohort_project_mismatch"));
        }
        if entry.epic_id == Some(id) {
            if session.session_kind != SessionKind::Epic {
                return Err(refused("manager_v2_legal_epic_required"));
            }
        } else if entry.epic_id.is_some() {
            let parent = self
                .get_session(
                    session
                        .parent_id
                        .ok_or_else(|| refused("manager_v2_illegal_parent"))?,
                )?
                .ok_or_else(|| refused("manager_v2_illegal_parent"))?;
            if !rsi_common::legal_children(Some(parent.session_kind))
                .contains(&session.session_kind)
            {
                return Err(refused("manager_v2_illegal_parent"));
            }
        }
        cache.cohort.insert(
            id,
            ManagerCohortMemberV2 {
                session,
                epic_id: entry.epic_id,
            },
        );
        Ok(())
    }

    fn refresh_single_session_spend(
        &self,
        cache: &mut ProjectObserverCache,
        id: Uuid,
    ) -> Result<()> {
        if !cache.lineage.contains_key(&id) || cache.foreign_ids.contains(&id) {
            cache.spend.set(id, 0.0, 0);
            cache.starting_zero_sessions.remove(&id);
            return Ok(());
        }
        type Meta = (
            Option<String>,
            String,
            String,
            Option<f64>,
            String,
            Option<String>,
        );
        let meta: Option<Meta> = self
            .conn
            .prepare_cached("SELECT project_id,session_kind,status,cost_usd,provider,model FROM sessions WHERE id=?1")?
            .query_row([id.to_string()], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))
            .optional()?;
        if let Some((ref pid, ref kind, ..)) = meta
            && (parse_opt_uuid(pid.clone())? != Some(cache.project)
                || matches!(kind.as_str(), "Epic" | "Group"))
        {
            cache.spend.set(id, 0.0, 0);
            cache.starting_zero_sessions.remove(&id);
            return Ok(());
        }
        let (count, ledger, missing, sub_count) =
            self.manager_v2_session_billed_usage(id, &cache.billing_settings_json)?;
        let (legacy, is_starting_zero) = match &meta {
            Some((_, _, _, Some(cost), _, _)) if (0.0..=1e308).contains(cost) => {
                (Some(*cost), false)
            }
            Some((_, _, status, None, _, _)) if status == "Starting" => {
                let l = self.manager_v2_legacy_spend_for(id, SessionStatus::Starting, None)?;
                (l, l == Some(0.0))
            }
            _ => (None, false),
        };
        let root = cache.root_origins_all.get(&id);
        let provider = meta
            .as_ref()
            .map(|m| m.4.as_str())
            .or_else(|| root.map(|r| r.0.as_str()))
            .unwrap_or("Unknown");
        let billing_mode = crate::store::provider_billing::resolve_settings(
            provider,
            meta.as_ref().and_then(|m| m.5.as_deref()),
            &cache.billing_settings_map,
        );
        let (known, unknown) = compute_session_spend(
            count,
            ledger,
            missing,
            sub_count,
            legacy,
            meta.is_some(),
            billing_mode,
            root.map(|r| (r.1, r.2)),
            cache.checkpoints.get(&id).copied(),
        );
        cache.spend.set(id, known, unknown);
        if is_starting_zero {
            cache.starting_zero_sessions.insert(id);
        } else {
            cache.starting_zero_sessions.remove(&id);
        }
        Ok(())
    }

    fn recompute_observer_active_split(&self, cache: &mut ProjectObserverCache) -> Result<()> {
        let cohort_vec: Vec<ManagerCohortMemberV2> = cache.cohort.values().cloned().collect();
        let mut owners: BTreeMap<Uuid, (SessionProvider, Option<Uuid>)> = BTreeMap::new();
        for (child_id, provider, parent_id) in cache.running_rotate_child.values() {
            if cache.cohort.contains_key(child_id) {
                continue;
            }
            let epic = cache.cohort.get(parent_id).and_then(|m| m.epic_id);
            if owners
                .insert(*child_id, (*provider, epic))
                .is_some_and(|prev| prev != (*provider, epic))
            {
                return Err(refused("manager_v2_rotation_attribution_changed"));
            }
        }
        for (id, (provider, epic)) in &cache.active_launch_origins {
            if !cache.cohort.contains_key(id) {
                owners.entry(*id).or_insert((*provider, *epic));
            }
        }
        for (id, provider) in &cache.root_origins_active {
            if !cache.cohort.contains_key(id) {
                owners.entry(*id).or_insert((*provider, None));
            }
        }
        if owners.len() + cohort_vec.len() > COHORT_BUDGET {
            return Err(refused("manager_v2_cohort_subdivision_required"));
        }
        let mut active = self.manager_v2_active_members(&cohort_vec, &owners)?;
        if !cache.foreign_ids.is_empty() {
            active.retain(|id, _| !cache.foreign_ids.contains(id));
        }
        let mut extra_seat = BTreeSet::new();
        for id in active
            .keys()
            .filter(|id| owners.contains_key(id) && !cache.seat_lineage.contains(id))
        {
            let parent: Option<String> = self
                .conn
                .prepare_cached(RESERVATION_PARENT_SQL)?
                .query_row([id.to_string()], |r| r.get(0))
                .optional()?;
            if parent
                .as_deref()
                .and_then(|p| Uuid::parse_str(p).ok())
                .is_some_and(|p| cache.seat_lineage.contains(&p))
            {
                extra_seat.insert(*id);
            }
        }
        let (seat_active, counted) = active
            .into_iter()
            .partition(|(id, _)| cache.seat_lineage.contains(id) || extra_seat.contains(id));
        cache.active_counted = counted;
        cache.active_seat = seat_active;
        Ok(())
    }

    fn load_observer_lineage(
        &self,
        config: &HarnessManagerConfigV1,
    ) -> Result<HashMap<Uuid, LineageEntry>> {
        let mut stmt = self.conn.prepare(
            "WITH RECURSIVE descendants(id,epic_id) AS (SELECT value,value FROM json_each(?1) \
             UNION SELECT s.id,d.epic_id FROM sessions s JOIN descendants d ON s.parent_id=d.id), \
             seeds(id) AS (SELECT id FROM descendants \
             UNION SELECT session_id FROM harness_manager_v2_entities WHERE project_id=?2 AND manager_session_id=?3 AND scope_version=?4 AND kind NOT IN ('Epic','Group') \
             UNION SELECT record_key FROM harness_manager_v2_records WHERE project_id=?2 AND manager_session_id=?3 AND scope_version=?4 AND kind='resource_spend' \
             UNION SELECT record_key FROM harness_manager_v2_records WHERE project_id=?2 AND kind='resource_launch_origin' AND epic_id IN (SELECT value FROM json_each(?1)) \
             UNION SELECT session_id FROM manager_root_resource_origins WHERE project_id=?2), \
             lineage(id) AS (SELECT id FROM seeds UNION SELECT e.successor_session_id FROM harness_manager_rotation_edges e JOIN lineage l ON e.predecessor_session_id=l.id) \
             SELECT DISTINCT l.id,(SELECT d.epic_id FROM descendants d WHERE d.id=l.id LIMIT 1),s.parent_id,s.project_id,s.session_kind,s.continued_from,s.rotation_depth,s.lead_session_id \
             FROM lineage l LEFT JOIN sessions s ON s.id=l.id",
        )?;
        let rows = stmt
            .query_map(
                params![
                    serde_json::to_string(&config.epic_ids)?,
                    config.project_id.to_string(),
                    config.manager_session_id.to_string(),
                    config.row_version
                ],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, Option<String>>(3)?,
                        r.get::<_, Option<String>>(4)?,
                        r.get::<_, Option<String>>(5)?,
                        r.get::<_, Option<i64>>(6)?,
                        r.get::<_, Option<String>>(7)?,
                    ))
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter()
            .map(|(id, epic, parent, project, kind, cont, depth, lead)| {
                Ok((
                    parse_uuid(&id)?,
                    LineageEntry {
                        epic_id: parse_opt_uuid(epic)?,
                        parent_id: parse_opt_uuid(parent)?,
                        project_id: parse_opt_uuid(project)?,
                        session_kind: kind,
                        continued_from: parse_opt_uuid(cont)?,
                        rotation_depth: depth,
                        lead_session_id: parse_opt_uuid(lead)?,
                    },
                ))
            })
            .collect()
    }

    fn load_foreign_state(
        &self,
        project: Uuid,
        foreign: &[Uuid],
    ) -> Result<(HashSet<(Uuid, i64)>, HashSet<Uuid>)> {
        let nodes = serde_json::to_string(foreign)?;
        let raw_scopes: Vec<(String, i64)> = self
            .conn
            .prepare_cached(
                "SELECT DISTINCT g.seat_session_id,g0.grant_version FROM global_manager_grants g0 \
                 JOIN global_manager_grants g ON g.node_id IS g0.node_id AND g.grant_version>=g0.grant_version \
                 WHERE g0.node_id IN (SELECT value FROM json_each(?1))",
            )?
            .query_map([&nodes], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let scopes = raw_scopes
            .into_iter()
            .map(|(s, v)| Ok((parse_uuid(&s)?, v)))
            .collect::<Result<HashSet<_>>>()?;
        let ctes = crate::store::manager_resources::charge::foreign_ctes("?1", "?2");
        let raw_ids: Vec<String> = self
            .conn
            .prepare(&format!(
                // sql-dynamic-ok: static foreign-origin CTE text (#9471).
                "WITH RECURSIVE {ctes} SELECT id FROM foreign_ids"
            ))?
            .query_map(params![project.to_string(), &nodes], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let ids = raw_ids
            .iter()
            .map(|id| parse_uuid(id))
            .collect::<Result<HashSet<_>>>()?;
        Ok((scopes, ids))
    }

    fn load_observer_checkpoints(
        &self,
        config: &HarnessManagerConfigV1,
        single: Option<Uuid>,
    ) -> Result<HashMap<Uuid, (bool, f64)>> {
        let rows: Vec<(String, bool, f64)> = self
            .conn
            .prepare_cached(
                "WITH ranked AS (SELECT c.record_key,COALESCE(json_extract(c.payload_json,'$.zero_origin'),0) z,\
                 COALESCE(json_extract(c.payload_json,'$.known_floor_usd'),0.0) f,\
                 ROW_NUMBER() OVER (PARTITION BY c.record_key ORDER BY (c.manager_session_id=?3 AND c.scope_version=?4) DESC,c.scope_version DESC) r \
                 FROM harness_manager_v2_records c WHERE c.project_id=?2 AND c.kind='resource_spend' AND (?5 IS NULL OR c.record_key=?5) \
                 AND ((c.manager_session_id=?3 AND c.scope_version=?4) OR (c.epic_id IN (SELECT value FROM json_each(?1)) \
                 AND EXISTS(SELECT 1 FROM harness_manager_v2_records o WHERE o.project_id=c.project_id AND o.manager_session_id=c.manager_session_id \
                 AND o.scope_version=c.scope_version AND o.record_key=c.record_key AND o.kind='resource_launch_origin')))) \
                 SELECT record_key,z,f FROM ranked WHERE r=1",
            )?
            .query_map(
                params![
                    serde_json::to_string(&config.epic_ids)?,
                    config.project_id.to_string(),
                    config.manager_session_id.to_string(),
                    config.row_version,
                    single.map(|id| id.to_string())
                ],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?
            .collect::<rusqlite::Result<_>>()?;
        Ok(rows
            .into_iter()
            .filter_map(|(k, z, f)| Some((parse_uuid(&k).ok()?, (z, f))))
            .collect())
    }

    fn load_active_launch_origins(
        &self,
        config: &HarnessManagerConfigV1,
    ) -> Result<BTreeMap<Uuid, (SessionProvider, Option<Uuid>)>> {
        let mut map = BTreeMap::new();
        for record in self.manager_v2_selected_launch_records(config)? {
            map.entry(parse_uuid(&record.key)?).or_insert((
                serde_json::from_value(record.payload["provider"].clone())?,
                record.epic_id,
            ));
        }
        Ok(map)
    }

    fn load_running_rotate_child(
        &self,
        config: &HarnessManagerConfigV1,
        cohort_ids: &[Uuid],
    ) -> Result<HashMap<String, (Uuid, SessionProvider, Uuid)>> {
        let rows: Vec<(String, String, String, String)> = self
            .conn
            .prepare_cached(
                "SELECT child.id,child.session_id,child.provider,parent.session_id FROM model_invocations child \
                 JOIN model_invocations parent ON parent.id=child.parent_invocation_id \
                 WHERE child.admission_status='admitted' AND child.purpose='session.rotate.child' AND child.project_id=?1 AND parent.project_id=?1 \
                 AND child.status IN ('running','cancellation_requested') \
                 AND (parent.session_id IN (SELECT value FROM json_each(?2)) OR parent.session_id IN (SELECT session_id FROM harness_manager_v2_entities WHERE project_id=?1 AND manager_session_id=?3 AND scope_version=?4 AND kind NOT IN ('Epic','Group'))) LIMIT 1025",
            )?
            .query_map(
                params![
                    config.project_id.to_string(),
                    serde_json::to_string(cohort_ids)?,
                    config.manager_session_id.to_string(),
                    config.row_version
                ],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )?
            .collect::<rusqlite::Result<_>>()?;
        rows.into_iter()
            .map(|(inv, child, provider, parent)| {
                Ok((
                    inv,
                    (
                        parse_uuid(&child)?,
                        crate::store::row_mappers::str_to_session_provider(&provider)?,
                        parse_uuid(&parent)?,
                    ),
                ))
            })
            .collect()
    }

    fn rowid_matches_project(&self, table: &str, rowid: i64, project: Uuid) -> Result<bool> {
        let sql = match table {
            "topology_node_attempts" => {
                "SELECT e.project_id FROM topology_node_attempts a JOIN topology_executions e ON e.id=a.execution_id WHERE a.rowid=?1"
            }
            "harness_manager_scopes" => {
                "SELECT project_id FROM harness_manager_scopes WHERE rowid=?1"
            }
            "manager_root_resource_origins" => {
                "SELECT project_id FROM manager_root_resource_origins WHERE rowid=?1"
            }
            "harness_manager_v2_entities" => {
                "SELECT project_id FROM harness_manager_v2_entities WHERE rowid=?1"
            }
            "harness_manager_v2_events" => {
                "SELECT project_id FROM harness_manager_v2_events WHERE rowid=?1"
            }
            "harness_manager_v2_policies" => {
                "SELECT project_id FROM harness_manager_v2_policies WHERE rowid=?1"
            }
            "harness_manager_v2_work_facts" => {
                "SELECT project_id FROM harness_manager_v2_work_facts WHERE rowid=?1"
            }
            "harness_manager_messages" => {
                "SELECT project_id FROM harness_manager_messages WHERE rowid=?1"
            }
            "manager_review_receipts" => {
                "SELECT project_id FROM manager_review_receipts WHERE rowid=?1"
            }
            "manager_root_successions" => {
                "SELECT project_id FROM manager_root_successions WHERE rowid=?1"
            }
            "topology_executions" => "SELECT project_id FROM topology_executions WHERE rowid=?1",
            _ => return Ok(true),
        };
        Ok(self
            .conn
            .prepare_cached(sql)?
            .query_row([rowid], |r| r.get::<_, String>(0))
            .optional()?
            .as_deref()
            == Some(project.to_string().as_str()))
    }
}

#[cfg(test)]
mod tests;
