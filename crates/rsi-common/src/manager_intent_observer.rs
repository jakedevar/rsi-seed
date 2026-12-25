use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::harness_manager_v2::{
    DEFAULT_CREATED_SESSIONS_WINDOW_HOURS, HarnessManagerPolicyConfigV2,
};
use crate::provider_billing::BillingMode;
use crate::provider_resources::{ACTIVE_BASIS, ResourceProviders, provider_counts};
use crate::types::Project;

const SPEND_BUCKETS: usize = 256;

pub const IGNORED_TABLES: &[&str] = &[
    "agent_messages",
    "agent_successor_reservations",
    "approvals",
    "appserver_approval_publications",
    "epic_lead_generations",
    "master_no_idle_capacity_incidents",
    "projects",
    "rotation_events",
    "sandbox_custody_roots",
    "scheduled_jobs",
];

pub const FULL_REBUILD_TABLES: &[&str] = &[
    "global_manager_grants",
    "harness_manager_rotation_edges",
    "manager_portfolio_appointments",
    "manager_portfolio_coverage",
    "manager_portfolio_nodes",
    "session_lineage_detachments",
];

pub const IGNORED_RECORD_KINDS: &[&str] = &[
    "coordinator_error",
    "decision",
    "decision_delivery",
    "decision_target",
    "intent",
    "lifecycle_context",
    "lifecycle_hold",
    "manager_lead_pause",
    "manager_seat",
    "request_released",
    "resource",
];

pub const REQUEST_RECORD_KINDS: &[&str] = &[
    "request",
    "request_readdress",
    "request_rollover",
    "request_settle",
    "request_unsettled",
    "retrieval",
];

#[derive(Default)]
struct SpendBucket {
    entries: BTreeMap<Uuid, (f64, i64)>,
    known: f64,
    unknown: i64,
}

pub struct SpendAccumulator {
    buckets: Vec<SpendBucket>,
    known_total: f64,
    unknown_total: i64,
}

impl Default for SpendAccumulator {
    fn default() -> Self {
        Self::new()
    }
}

impl SpendAccumulator {
    #[must_use]
    pub fn new() -> Self {
        Self {
            buckets: (0..SPEND_BUCKETS).map(|_| SpendBucket::default()).collect(),
            known_total: 0.0,
            unknown_total: 0,
        }
    }

    pub fn set(&mut self, id: Uuid, known: f64, unknown: i64) {
        let bucket = &mut self.buckets[usize::from(id.as_bytes()[0])];
        let next = (known != 0.0 || unknown != 0).then_some((known, unknown));
        if bucket.entries.get(&id).copied() == next {
            return;
        }
        match next {
            Some(val) => {
                bucket.entries.insert(id, val);
            }
            None => {
                bucket.entries.remove(&id);
            }
        }
        bucket.known = bucket.entries.values().map(|v| v.0).sum();
        bucket.unknown = bucket.entries.values().map(|v| v.1).sum();
        self.known_total = self.buckets.iter().map(|b| b.known).sum();
        self.unknown_total = self.buckets.iter().map(|b| b.unknown).sum();
    }

    #[must_use]
    pub const fn known_total(&self) -> f64 {
        self.known_total
    }

    #[must_use]
    pub const fn unknown_total(&self) -> i64 {
        self.unknown_total
    }
}

#[derive(Default)]
pub struct CreatedWindowSeries {
    pub op_times: HashMap<String, (bool, String)>,
    pub other_times: Vec<(bool, String)>,
    settled_sorted: Vec<String>,
    in_flight_count: usize,
}

impl CreatedWindowSeries {
    pub fn rebuild(&mut self) {
        let mut settled = Vec::with_capacity(self.op_times.len() + self.other_times.len());
        let mut in_flight = 0usize;
        for (flight, at) in self.op_times.values().chain(&self.other_times) {
            if *flight {
                in_flight += 1;
            } else {
                settled.push(at.clone());
            }
        }
        settled.sort_unstable();
        self.settled_sorted = settled;
        self.in_flight_count = in_flight;
    }

    #[must_use]
    pub fn timestamps_for<'a>(&'a self, now: DateTime<Utc>) -> std::borrow::Cow<'a, [String]> {
        if self.in_flight_count == 0 {
            return std::borrow::Cow::Borrowed(&self.settled_sorted);
        }
        let mut all = Vec::with_capacity(self.settled_sorted.len() + self.in_flight_count);
        all.extend(self.settled_sorted.iter().cloned());
        all.resize(
            all.len() + self.in_flight_count,
            now.to_rfc3339_opts(SecondsFormat::Nanos, true),
        );
        all.sort_unstable();
        std::borrow::Cow::Owned(all)
    }
}

#[must_use]
pub fn is_terminal_status_str(status: &str) -> bool {
    matches!(
        status,
        "Completed" | "Failed" | "Interrupted" | "Archived" | "Deleted"
    )
}

#[must_use]
pub fn next_request_deadline(now: DateTime<Utc>, requests: &[Value]) -> Option<DateTime<Utc>> {
    requests
        .iter()
        .filter(|r| {
            r["overdue"] != true
                && r["settlement"].is_null()
                && !matches!(
                    r["state"].as_str(),
                    Some("accepted" | "running" | "completed" | "blocked" | "failed" | "declined")
                )
        })
        .filter_map(|r| DateTime::parse_from_rfc3339(r["deadline"].as_str()?).ok())
        .map(|d| d.with_timezone(&Utc))
        .filter(|d| *d >= now)
        .min()
}

#[must_use]
pub fn next_provider_window_reset(now: DateTime<Utc>, windows: &Value) -> Option<DateTime<Utc>> {
    windows
        .as_array()?
        .iter()
        .filter_map(|p| p["windows"].as_array())
        .flatten()
        .filter_map(|w| DateTime::from_timestamp(w["resets_at_epoch"].as_i64()?, 0))
        .filter(|r| *r >= now)
        .min()
}

#[must_use]
pub fn next_grant_expiry(
    now: DateTime<Utc>,
    policy: Option<&HarnessManagerPolicyConfigV2>,
) -> Option<DateTime<Utc>> {
    policy?
        .policy
        .provider_grants
        .iter()
        .filter_map(|g| g.expires_at)
        .filter(|e| *e >= now)
        .min()
}

#[allow(clippy::too_many_arguments)]
#[must_use]
pub fn compute_session_spend(
    count: i64,
    ledger: f64,
    missing: i64,
    subscription_count: i64,
    legacy: Option<f64>,
    has_session: bool,
    billing_mode: BillingMode,
    root_origin: Option<(bool, f64)>,
    checkpoint: Option<(bool, f64)>,
) -> (f64, i64) {
    let (root_zero, root_floor) = root_origin.map_or((None, None), |(z, f)| (Some(z), Some(f)));
    let (cp_zero, cp_floor) = checkpoint.map_or((None, None), |(z, f)| (Some(z), Some(f)));
    let floor = root_floor.or(cp_floor).unwrap_or(0.0);
    let zero_flag = root_zero.or(cp_zero).unwrap_or(false);
    let is_sub = billing_mode == BillingMode::Subscription || subscription_count > 0;
    let known = if is_sub {
        ledger
    } else {
        ledger.max(legacy.unwrap_or(0.0)).max(floor)
    };
    let unknown = if is_sub {
        missing
    } else if !has_session {
        missing + i64::from(!zero_flag)
    } else if count == 0 {
        i64::from(legacy.is_none() || root_zero == Some(false))
    } else {
        missing + i64::from(!zero_flag)
    };
    (known, unknown)
}

#[must_use]
pub fn created_window_params(policy: Option<&HarnessManagerPolicyConfigV2>) -> (Option<i64>, u16) {
    let limit = policy.map(|p| i64::from(p.policy.max_created_sessions));
    let window_hours = policy.map_or(DEFAULT_CREATED_SESSIONS_WINDOW_HOURS, |p| {
        p.policy.created_sessions_window_hours
    });
    (limit, window_hours)
}

#[must_use]
pub fn created_sessions_json(
    used: i64,
    lifetime: i64,
    next_free_at: Option<&str>,
    limit: Option<i64>,
    window_hours: u16,
) -> Value {
    let summary = limit.map(|lim| {
        crate::manager_budget::creation_window_summary(used, lim, window_hours, next_free_at)
    });
    json!({
        "used": used,
        "limit": limit,
        "remaining": limit.map(|l| (l - used).max(0)),
        "window_hours": window_hours,
        "next_free_at": next_free_at,
        "lifetime_total": lifetime,
        "summary": summary
    })
}

pub struct ResourceSnapshotInputs<'a> {
    pub active_counted: &'a BTreeMap<Uuid, ResourceProviders>,
    pub active_seat: &'a BTreeMap<Uuid, ResourceProviders>,
    pub pending_operations: i64,
    pub created_sessions: Value,
    pub known_spend_usd: Option<f64>,
    pub unknown_spend_observations: i64,
    pub billing_modes: &'a BTreeMap<String, String>,
    pub provider_windows: &'a Value,
    pub provider_grants: &'a Value,
    pub bench_enabled: bool,
    pub policy: Option<&'a HarnessManagerPolicyConfigV2>,
    pub charge_is_plain: bool,
    pub cohort_budget: usize,
}

#[must_use]
pub fn assemble_resources_json(inputs: ResourceSnapshotInputs<'_>) -> Value {
    let mut snapshot = json!({
        "type": "resources",
        "key": "cohort",
        "active_sessions": inputs.active_counted.len(),
        "active_by_provider": provider_counts(inputs.active_counted),
        "counted_session_ids": inputs.active_counted.keys().collect::<Vec<_>>(),
        "excluded_manager_seat_ids": inputs.active_seat.keys().collect::<Vec<_>>(),
        "active_basis": ACTIVE_BASIS,
        "pending_operations": inputs.pending_operations,
        "created_sessions": inputs.created_sessions,
        "known_spend_usd": inputs.known_spend_usd,
        "unknown_spend_observations": inputs.unknown_spend_observations,
        "spend_basis": "metered_and_cloud_only_with_preserved_historical_floor; subscription estimates excluded",
        "billing_modes": inputs.billing_modes,
        "provider_windows": inputs.provider_windows,
        "provider_grants": inputs.provider_grants,
        "bench_enabled": inputs.bench_enabled,
        "policy": inputs.policy,
        "cohort_complete": true,
        "accounting": if inputs.charge_is_plain { "plain" } else { "charged" }
    });
    if !inputs.charge_is_plain {
        snapshot["charged_ledgers"] = json!(1usize);
        snapshot["cohort_complete"] =
            json!(inputs.active_counted.len() + inputs.active_seat.len() <= inputs.cohort_budget);
    }
    snapshot
}

#[derive(Clone, PartialEq, Eq)]
pub struct LineageEntry {
    pub epic_id: Option<Uuid>,
    pub parent_id: Option<Uuid>,
    pub project_id: Option<Uuid>,
    pub session_kind: Option<String>,
    pub continued_from: Option<Uuid>,
    pub rotation_depth: Option<i64>,
    pub lead_session_id: Option<Uuid>,
}

impl LineageEntry {
    #[must_use]
    pub fn matches_structure(
        &self,
        parent: Option<Uuid>,
        project: Option<Uuid>,
        kind: &str,
        continued_from: Option<Uuid>,
        rotation_depth: i64,
        lead_session_id: Option<Uuid>,
    ) -> bool {
        self.parent_id == parent
            && self.project_id == project
            && self.session_kind.as_deref() == Some(kind)
            && self.continued_from == continued_from
            && self.rotation_depth == Some(rotation_depth)
            && self.lead_session_id == lead_session_id
    }
}

#[derive(Default)]
pub struct ObserverDirtySet {
    pub full: bool,
    pub config: bool,
    pub work: bool,
    pub requests: bool,
    pub policy: bool,
    pub daemon_settings: bool,
    pub provider_windows: bool,
    pub provider_grants: bool,
    pub created_other: bool,
    pub foreign: bool,
    pub seat_lineage: bool,
    pub active: bool,
    pub all_spend: bool,
    pub rotate_child: bool,
    pub launch_origins: bool,
    pub cohort_sessions: HashSet<Uuid>,
    pub spend_sessions: HashSet<Uuid>,
    pub created_ops: HashSet<String>,
    pub checkpoint_ids: HashSet<Uuid>,
}

pub struct SessionRowMeta {
    pub id: Uuid,
    pub parent_id: Option<Uuid>,
    pub project_id: Option<Uuid>,
    pub session_kind: String,
    pub continued_from: Option<Uuid>,
    pub rotation_depth: i64,
    pub lead_session_id: Option<Uuid>,
}

#[allow(clippy::too_many_arguments)]
pub fn apply_session_write(
    project: Uuid,
    row: SessionRowMeta,
    lineage: &mut HashMap<Uuid, LineageEntry>,
    foreign_ids: &mut HashSet<Uuid>,
    epic_leads: &HashSet<Uuid>,
    has_requests: bool,
    has_active_launch_origin: bool,
    has_root_origin: bool,
    seat_lineage: &std::collections::BTreeSet<Uuid>,
    d: &mut ObserverDirtySet,
) -> bool {
    let id = row.id;
    if let Some(prev) = lineage.get(&id) {
        if !prev.matches_structure(
            row.parent_id,
            row.project_id,
            &row.session_kind,
            row.continued_from,
            row.rotation_depth,
            row.lead_session_id,
        ) {
            // #9471: structural session changes can alter descendants, epics, leads, or rotation validity.
            d.full = true;
            return false;
        }
        if matches!(row.session_kind.as_str(), "Epic" | "Group") {
            d.config = true;
        }
        d.cohort_sessions.insert(id);
        d.spend_sessions.insert(id);
        if epic_leads.contains(&id) && has_requests {
            d.requests = true;
        }
        if has_active_launch_origin {
            d.launch_origins = true;
            d.active = true;
        }
        if has_root_origin {
            d.active = true;
        }
    } else if row.project_id == Some(project) {
        if matches!(row.session_kind.as_str(), "Epic" | "Group") {
            d.config = true;
        }
        if let Some(pid) = row.parent_id
            && let Some(pe) = lineage.get(&pid).cloned()
            && pe.epic_id.is_some()
        {
            lineage.insert(
                id,
                LineageEntry {
                    epic_id: pe.epic_id,
                    parent_id: row.parent_id,
                    project_id: row.project_id,
                    session_kind: Some(row.session_kind),
                    continued_from: row.continued_from,
                    rotation_depth: Some(row.rotation_depth),
                    lead_session_id: row.lead_session_id,
                },
            );
            if !foreign_ids.is_empty()
                && (row.continued_from.is_some_and(|c| foreign_ids.contains(&c))
                    || (foreign_ids.contains(&pid)
                        && !matches!(pe.session_kind.as_deref(), Some("Group" | "Epic"))))
            {
                foreign_ids.insert(id);
            }
            d.cohort_sessions.insert(id);
            d.spend_sessions.insert(id);
            d.active = true;
        } else if row
            .continued_from
            .is_some_and(|c| seat_lineage.contains(&c))
        {
            d.seat_lineage = true;
            d.active = true;
        }
        if has_active_launch_origin {
            d.launch_origins = true;
            d.active = true;
        }
        if has_root_origin {
            d.active = true;
        }
    } else if row.project_id == Some(Project::HOME_ID)
        && row
            .continued_from
            .is_some_and(|c| lineage.contains_key(&c) || seat_lineage.contains(&c))
    {
        d.full = true;
        return false;
    }
    true
}

#[allow(clippy::too_many_arguments)]
pub fn apply_record_write(
    kind: &str,
    key: &str,
    mgr: Uuid,
    scope_version: i64,
    epic: Option<Uuid>,
    config_manager: Uuid,
    config_scope: i64,
    config_epics: &[Uuid],
    foreign_scopes: &HashSet<(Uuid, i64)>,
    lineage: &HashMap<Uuid, LineageEntry>,
    d: &mut ObserverDirtySet,
) -> bool {
    if IGNORED_RECORD_KINDS.contains(&kind) {
        return true;
    }
    if kind == "integration_refusal" {
        d.work = true;
    } else if REQUEST_RECORD_KINDS.contains(&kind) {
        d.requests = true;
    } else if kind == "resource_spend" {
        if let Ok(id) = Uuid::parse_str(key) {
            if mgr == config_manager && scope_version == config_scope && !lineage.contains_key(&id)
            {
                d.full = true;
                return false;
            }
            d.checkpoint_ids.insert(id);
            if lineage.contains_key(&id) {
                d.spend_sessions.insert(id);
            }
        }
    } else if kind == "resource_launch_origin" {
        if foreign_scopes.contains(&(mgr, scope_version))
            || (mgr == config_manager && scope_version == config_scope)
            || epic.is_some_and(|e| config_epics.contains(&e))
        {
            d.full = true;
            return false;
        }
    } else {
        d.full = true;
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn spend_accumulator_updates_deterministically_and_clears_zero_entries_9471() {
        let mut acc = SpendAccumulator::new();
        let a = Uuid::from_u128(0x0100);
        let b = Uuid::from_u128(0x0200);
        acc.set(a, 1.5, 1);
        acc.set(b, 2.25, 2);
        assert_eq!((acc.known_total(), acc.unknown_total()), (3.75, 3));
        acc.set(a, 0.5, 0);
        assert_eq!((acc.known_total(), acc.unknown_total()), (2.75, 2));
        acc.set(b, 0.0, 0);
        assert_eq!((acc.known_total(), acc.unknown_total()), (0.5, 0));
    }

    #[test]
    fn compute_session_spend_covers_metered_subscription_and_unknown_cases_9471() {
        assert_eq!(
            compute_session_spend(
                1,
                2.0,
                0,
                0,
                Some(3.5),
                true,
                BillingMode::MeteredApi,
                None,
                Some((true, 1.0)),
            ),
            (3.5, 0)
        );
        assert_eq!(
            compute_session_spend(
                0,
                0.0,
                0,
                0,
                None,
                true,
                BillingMode::MeteredApi,
                None,
                None,
            ),
            (0.0, 1)
        );
        assert_eq!(
            compute_session_spend(
                2,
                0.0,
                0,
                2,
                Some(10.0),
                true,
                BillingMode::Subscription,
                Some((false, 5.0)),
                None,
            ),
            (0.0, 0)
        );
    }

    #[test]
    fn created_window_series_handles_settled_and_in_flight_timestamps_9471() {
        let mut series = CreatedWindowSeries::default();
        series.op_times.insert(
            "op1".into(),
            (false, "2026-12-23T10:00:00.000000000Z".into()),
        );
        series.op_times.insert(
            "op2".into(),
            (true, "9999-12-31T23:59:59.000000000Z".into()),
        );
        series
            .other_times
            .push((false, "2026-12-23T09:00:00.000000000Z".into()));
        series.rebuild();
        let now = DateTime::parse_from_rfc3339("2026-12-23T11:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let stamps = series.timestamps_for(now);
        assert_eq!(stamps.len(), 3);
        assert_eq!(stamps[0], "2026-12-23T09:00:00.000000000Z");
        assert_eq!(stamps[1], "2026-12-23T10:00:00.000000000Z");
        assert!(stamps[2].starts_with("2026-12-23T11:00:00"));
    }

    #[test]
    fn deadlines_and_write_classification_cover_structural_and_record_rules_9471() {
        let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let reqs = [
            json!({"overdue": false, "settlement": null, "state": "queued", "deadline": (now + chrono::Duration::seconds(30)).to_rfc3339()}),
            json!({"overdue": false, "settlement": null, "state": "completed", "deadline": (now + chrono::Duration::seconds(5)).to_rfc3339()}),
        ];
        assert_eq!(
            next_request_deadline(now, &reqs),
            Some(now + chrono::Duration::seconds(30))
        );
        let windows = json!([{"windows": [{"resets_at_epoch": now.timestamp() + 15}]}]);
        assert_eq!(
            next_provider_window_reset(now, &windows),
            Some(now + chrono::Duration::seconds(15))
        );

        let project = Uuid::new_v4();
        let epic = Uuid::new_v4();
        let parent = Uuid::new_v4();
        let child = Uuid::new_v4();
        let mut lineage = HashMap::new();
        lineage.insert(
            parent,
            LineageEntry {
                epic_id: Some(epic),
                parent_id: Some(epic),
                project_id: Some(project),
                session_kind: Some("Feature".into()),
                continued_from: None,
                rotation_depth: Some(0),
                lead_session_id: None,
            },
        );
        let mut foreign = HashSet::from([parent]);
        let mut d = ObserverDirtySet::default();
        assert!(apply_session_write(
            project,
            SessionRowMeta {
                id: child,
                parent_id: Some(parent),
                project_id: Some(project),
                session_kind: "Feature".into(),
                continued_from: None,
                rotation_depth: 0,
                lead_session_id: None,
            },
            &mut lineage,
            &mut foreign,
            &HashSet::new(),
            false,
            false,
            false,
            &BTreeSet::new(),
            &mut d,
        ));
        assert!(foreign.contains(&child));
        assert!(d.cohort_sessions.contains(&child));
        assert!(!d.full);

        assert!(!apply_session_write(
            project,
            SessionRowMeta {
                id: parent,
                parent_id: None,
                project_id: Some(project),
                session_kind: "Feature".into(),
                continued_from: None,
                rotation_depth: 0,
                lead_session_id: None,
            },
            &mut lineage,
            &mut foreign,
            &HashSet::new(),
            false,
            false,
            false,
            &BTreeSet::new(),
            &mut d,
        ));
        assert!(d.full);

        let mut rd = ObserverDirtySet::default();
        assert!(apply_record_write(
            "resource",
            "cohort",
            parent,
            1,
            None,
            parent,
            1,
            &[epic],
            &HashSet::new(),
            &lineage,
            &mut rd,
        ));
        assert!(!rd.full && !rd.work && !rd.requests);
    }
}
