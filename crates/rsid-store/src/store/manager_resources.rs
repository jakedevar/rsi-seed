//! One bounded accounting cohort for manager actions and Model Control admission.
//!
//! Creation/rotation receipts and spend checkpoints retain historical charges.
//! They are never live action authority: decisions resolve current legal scope
//! independently. All checkpoints are written inside Model Control's admission
//! transaction, before a new invocation can replace the session's cost estimate.

use std::collections::{BTreeMap, HashSet};

use chrono::{DateTime, Utc};
use rsi_common::bedrock_model::resource_provider;
use rsi_common::harness_manager::HarnessManagerConfigV1;
use rsi_common::harness_manager_v2::ManagerPolicyV2;
use rsi_common::manager_budget::BudgetNodeKindV1;
use rsi_common::types::{Session, SessionKind, SessionProvider, SessionStatus};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use super::Store;
use super::harness_manager_v2::refused;
use super::manager_coordinator::ManagerCohortMemberV2;
use crate::error::Result;

pub(crate) const COHORT_BUDGET: usize = 1024;
const SPEND_KIND: &str = "resource_spend";
pub(crate) const ORIGIN_KIND: &str = "resource_launch_origin";

/// The current members of one manager ledger's cohort (`manager_v2_cohort`).
const MANAGER_V2_COHORT_SQL: &str = "WITH RECURSIVE descendants(id,epic_id) AS (
        SELECT value,value FROM json_each(?1)
        UNION SELECT s.id,d.epic_id FROM sessions s
        JOIN descendants d ON s.parent_id=d.id
     ), seeds(id) AS (
        SELECT id FROM descendants
        UNION SELECT session_id FROM harness_manager_v2_entities
          WHERE project_id=?2 AND manager_session_id=?3 AND scope_version=?4
            AND kind NOT IN ('Epic','Group')
        UNION SELECT record_key FROM harness_manager_v2_records
          WHERE project_id=?2 AND manager_session_id=?3 AND scope_version=?4
            AND kind='resource_spend'
        UNION SELECT record_key FROM harness_manager_v2_records
          WHERE project_id=?2 AND kind='resource_launch_origin'
            AND epic_id IN (SELECT value FROM json_each(?1))
        UNION SELECT session_id FROM manager_root_resource_origins WHERE project_id=?2
     ), lineage(id,depth,path,cycle) AS (
        SELECT id,0,','||id||',',0 FROM seeds
        UNION ALL SELECT e.successor_session_id,l.depth+1,
          l.path||e.successor_session_id||',',
          instr(l.path,','||e.successor_session_id||',')>0
          FROM harness_manager_rotation_edges e JOIN lineage l ON e.predecessor_session_id=l.id
          WHERE l.cycle=0
     )
     SELECT l.id,
       (SELECT d.epic_id FROM descendants d WHERE d.id=l.id LIMIT 1),
       MAX(l.depth),
       MAX(l.cycle),
       MAX(EXISTS(SELECT 1 FROM harness_manager_rotation_edges e
           JOIN sessions p ON p.id=e.predecessor_session_id
           LEFT JOIN sessions next ON next.id=e.successor_session_id
           LEFT JOIN session_lineage_detachments det ON det.session_id=next.id
           WHERE e.predecessor_session_id=l.id AND
             (next.id IS NULL OR NOT ((p.project_id IS ?2 AND next.project_id IS ?2)
                OR (p.project_id IS ?5 AND next.project_id IS ?5))
              OR next.session_kind IS NOT p.session_kind
              OR next.rotation_depth IS NOT p.rotation_depth+1
              OR (next.continued_from IS NOT p.id AND NOT
                  (next.continued_from IS NULL AND COALESCE(det.detached_from_session_id=p.id,0))))))
     FROM lineage l LEFT JOIN sessions s ON s.id=l.id
     WHERE (s.id IS NOT NULL AND s.id NOT IN (SELECT ifnull(id,x'00') FROM sessions
            WHERE status IN ('Completed','Failed','Interrupted','Archived','Deleted')))
        OR l.id IN (SELECT ep.id FROM sessions ep
            WHERE ep.id IN (SELECT value FROM json_each(?1)) AND ep.session_kind='Epic')
        OR s.id IN (SELECT lead_session_id FROM sessions
                    WHERE id IN (SELECT value FROM json_each(?1)))
        OR EXISTS(SELECT 1 FROM model_invocations i WHERE i.session_id=l.id
            AND i.admission_status='admitted'
            AND i.status IN ('running','cancellation_requested'))
        OR l.cycle
        OR EXISTS(SELECT 1 FROM harness_manager_rotation_edges e
           JOIN sessions p ON p.id=e.predecessor_session_id
           LEFT JOIN sessions next ON next.id=e.successor_session_id
           LEFT JOIN session_lineage_detachments det ON det.session_id=next.id
           WHERE e.predecessor_session_id=l.id AND
             (next.id IS NULL OR NOT ((p.project_id IS ?2 AND next.project_id IS ?2)
                OR (p.project_id IS ?5 AND next.project_id IS ?5))
              OR next.session_kind IS NOT p.session_kind
              OR next.rotation_depth IS NOT p.rotation_depth+1
              OR (next.continued_from IS NOT p.id AND NOT
                  (next.continued_from IS NULL AND COALESCE(det.detached_from_session_id=p.id,0)))))
        OR (s.id IS NULL AND EXISTS(SELECT 1 FROM harness_manager_v2_records r
           WHERE r.record_key=l.id AND r.kind='resource_launch_origin'
             AND r.project_id=?2))
     GROUP BY l.id LIMIT 1025";

/// The selected launch-origin records still holding a slot
/// (`manager_v2_selected_launch_records`).
const SELECTED_LAUNCH_RECORDS_SQL: &str = "SELECT r.manager_session_id,r.scope_version,r.record_key
     FROM harness_manager_v2_records r LEFT JOIN sessions s ON s.id=r.record_key
     WHERE r.project_id=?1 AND r.kind='resource_launch_origin' AND
       ((r.manager_session_id=?2 AND r.scope_version=?3)
         OR r.epic_id IN (SELECT value FROM json_each(?4)))
       AND (s.id IS NULL
         OR s.id NOT IN (SELECT ifnull(id,x'00') FROM sessions
            WHERE status IN ('Completed','Failed','Interrupted','Archived','Deleted'))
         OR EXISTS(SELECT 1 FROM model_invocations i WHERE i.session_id=r.record_key
            AND i.admission_status='admitted'
            AND i.status IN ('running','cancellation_requested')))
     ORDER BY r.record_key LIMIT 1025";
pub use rsi_common::provider_resources::ProviderUsageWindowHold;
use rsi_common::provider_resources::{ACTIVE_BASIS, ResourceProviders, provider_counts};

pub(crate) mod charge;
mod dispatch_authority; // #4828, #4829
mod identity;
pub use identity::SessionLaunchFacts;
pub(crate) mod launch_origin;
mod resume_authority; // #4531
pub(crate) mod seat;

pub use dispatch_authority::{DISPATCH_STAMP_MISSING, DispatchFence, DispatchStamp};

/// Daemon-only witness for a new child, never deserialized from an RPC request.
/// The transaction revalidates the parent and current policy before reserving it.
#[derive(Clone)]
pub struct ManagerResourceLaunchOrigin {
    session_id: Uuid,
    pub(crate) parent_id: Option<Uuid>,
    project_id: Option<Uuid>,
    kind: SessionKind,
    scope: Option<(Uuid, i64)>,
    policy_required: bool,
    reservation: Option<launch_origin::LaunchReservation>,
}

#[derive(Clone, Serialize, Deserialize)]
struct SpendCheckpoint {
    /// A known lower bound, not an assertion that legacy and ledger costs add.
    known_floor_usd: f64,
    /// Only observed before any admitted invocation, with proven zero history.
    zero_origin: bool,
}

pub(crate) fn valid_cost(value: Option<f64>) -> Option<f64> {
    value.filter(|value| value.is_finite() && *value >= 0.0)
}

/// A scoped spend total as the spend cap reads it: `(known_spend_usd,
/// unknown_spend_observations)`.
fn spend_observation(known: f64, unknown: i64) -> (Option<f64>, u64) {
    (
        valid_cost(Some(known)),
        u64::try_from(unknown).unwrap_or(u64::MAX),
    )
}

impl Store {
    /// #976: whether automatic context rotation of a lead-dismissible child
    /// must stop here. A child is a session whose parent is an Epic it does
    /// not lead, or a leaf session. `successor` asks about spawning a rotation
    /// successor (always held for a child: the lead decides, told by its
    /// terminal watch); otherwise about the one handoff-writing turn, which
    /// is held only when the manager policy freezes the child's spend: the
    /// policy or the Epic is paused, or a non-empty launch allowlist leaves
    /// out the child's provider. Leads, managers and parentless sessions keep
    /// rotating.
    pub fn child_automatic_rotation_hold(
        &self,
        session_id: Uuid,
        successor: bool,
    ) -> Result<Option<&'static str>> {
        let Some(session) = self.get_session(session_id)? else {
            return Ok(None);
        };
        let Some(parent_id) = session.parent_id else {
            return Ok(None);
        };
        let Some(parent) = self.get_session(parent_id)? else {
            return Ok(None);
        };
        let child_of_lead = if parent.session_kind == SessionKind::Epic {
            parent.lead_session_id != Some(session_id)
        } else {
            rsi_common::is_leaf_kind(parent.session_kind)
        };
        if !child_of_lead {
            return Ok(None);
        }
        let epic_id = (parent.session_kind == SessionKind::Epic).then_some(parent_id);
        if let Some(project_id) = session.project_id.or(parent.project_id)
            && let Some(grant) = self.get_harness_manager_policy(project_id)?
            && !grant.revoked
        {
            let policy = &grant.policy;
            let provider_frozen = !policy.allowed_launches.is_empty()
                && !policy
                    .allowed_launches
                    .iter()
                    .any(|choice| choice.provider == session.provider);
            if policy.paused
                || epic_id.is_some_and(|epic| policy.paused_epic_ids.contains(&epic))
                || provider_frozen
            {
                return Ok(Some("child_rotation_spend_frozen"));
            }
        }
        Ok(successor.then_some("child_rotation_held_for_lead"))
    }

    pub(crate) fn manager_v2_root_origins(
        &self,
        project: Uuid,
    ) -> Result<BTreeMap<Uuid, super::manager_successions::ManagerRootResourceOrigin>> {
        let mut roots = BTreeMap::new();
        let mut stmt = self.conn.prepare(
            "SELECT r.session_id,r.project_id,r.manager_session_id,r.scope_version,
                    r.operation_id,r.predecessor_session_id,r.model_invocation_id,
                    r.provider,r.zero_origin,r.known_floor_usd
             FROM manager_root_resource_origins r LEFT JOIN sessions s ON s.id=r.session_id
             WHERE r.project_id=?1 AND (s.id IS NULL
               OR s.status NOT IN ('Completed','Failed','Interrupted','Archived','Deleted')
               OR EXISTS(SELECT 1 FROM model_invocations i WHERE i.session_id=r.session_id
                  AND i.admission_status='admitted'
                  AND i.status IN ('running','cancellation_requested')))
             ORDER BY r.session_id LIMIT 1025",
        )?;
        let rows = stmt
            .query_map([project.to_string()], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, Option<String>>(6)?,
                    r.get::<_, String>(7)?,
                    r.get::<_, bool>(8)?,
                    r.get::<_, f64>(9)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        if rows.len() > COHORT_BUDGET {
            return Err(refused("manager_v2_cohort_subdivision_required"));
        }
        for (id, p, m, scope, op, pred, inv, provider, zero, floor) in rows {
            let parse = |value: String| {
                Uuid::parse_str(&value).map_err(|_| refused("manager_v2_invalid_stored_identity"))
            };
            let origin = super::manager_successions::ManagerRootResourceOrigin {
                session_id: parse(id)?,
                project_id: parse(p)?,
                manager_session_id: parse(m)?,
                scope_version: scope,
                operation_id: op.map(&parse).transpose()?,
                predecessor_session_id: pred.map(&parse).transpose()?,
                model_invocation_id: inv.map(&parse).transpose()?,
                provider: serde_json::from_value(json!(provider))?,
                zero_origin: zero,
                known_floor_usd: floor,
            };
            roots.insert(origin.session_id, origin);
        }
        Ok(roots)
    }

    pub(crate) fn manager_succession_resource_gate(
        &self,
        claim: &super::manager_successions::ManagerSuccessionClaim,
        existing: Option<Uuid>,
    ) -> Result<HarnessManagerConfigV1> {
        let root = self.manager_succession_effect_gate_on(claim)?;
        let config = self
            .get_harness_manager(root.project_id)?
            .ok_or_else(|| refused("manager_succession_appointment_missing"))?;
        if existing.is_some_and(|id| id != root.candidate_session_id) {
            return Err(refused("manager_succession_resource_identity_changed"));
        }
        super::manager_resources::launch_origin::validate_root_choice(&root.frozen.launch)?;
        // #241: the candidate succeeds the seat, which fills no worker slot
        // (#235), so the concurrency and provider-count caps never refuse a
        // handover; the pause, spend and provider usage-window checks still do.
        self.manager_v2_resource_gate_scoped(
            &config,
            None,
            resource_provider(root.frozen.launch.provider, Some(&root.frozen.launch.model)),
            Some(&root.frozen.launch.model),
            existing,
            false,
        )?;
        Ok(config)
    }

    pub fn manager_v2_launch_origin(
        &self,
        session_id: Uuid,
        parent_id: Uuid,
        project_id: Option<Uuid>,
        kind: SessionKind,
    ) -> Result<ManagerResourceLaunchOrigin> {
        let scope = self.manager_v2_launch_parent_scope(parent_id, project_id, kind)?;
        let policy_required = match scope.as_ref() {
            Some((config, _)) => self
                .get_harness_manager_policy(config.project_id)?
                .is_some_and(|policy| !policy.revoked),
            None => false,
        };
        Ok(ManagerResourceLaunchOrigin {
            session_id,
            parent_id: Some(parent_id),
            project_id,
            kind,
            scope: scope.map(|(config, _)| (config.manager_session_id, config.row_version)),
            policy_required,
            reservation: None,
        })
    }

    fn manager_v2_launch_parent_scope(
        &self,
        parent: Uuid,
        project: Option<Uuid>,
        child_kind: SessionKind,
    ) -> Result<Option<(HarnessManagerConfigV1, Option<Uuid>)>> {
        let mut current = self
            .get_session(parent)?
            .ok_or_else(|| refused("manager_v2_launch_parent_missing"))?;
        if current.project_id != project
            || !rsi_common::legal_children(Some(current.session_kind)).contains(&child_kind)
        {
            return Err(refused("manager_v2_launch_parent_changed"));
        }
        let config = project
            .map(|project| self.get_harness_manager(project))
            .transpose()?
            .flatten();
        let mut seen = HashSet::new();
        for _ in 0..64 {
            if !seen.insert(current.id) {
                return Err(refused("manager_v2_cohort_cycle"));
            }
            if matches!(
                current.status,
                SessionStatus::Archived | SessionStatus::Deleted
            ) {
                return Err(refused("manager_v2_launch_parent_retired"));
            }
            if let Some(config) = config.as_ref() {
                if current.session_kind == SessionKind::Epic
                    && config.epic_ids.contains(&current.id)
                {
                    self.manager_epic(config.project_id, current.id)?;
                    return Ok(Some((config.clone(), Some(current.id))));
                }
            }
            let Some(parent) = current.parent_id else {
                return Ok(None);
            };
            let previous_kind = current.session_kind;
            current = self
                .get_session(parent)?
                .ok_or_else(|| refused("manager_v2_illegal_parent"))?;
            if current.project_id != project
                || !rsi_common::legal_children(Some(current.session_kind)).contains(&previous_kind)
            {
                return Err(refused("manager_v2_launch_parent_changed"));
            }
        }
        Err(refused("manager_v2_cohort_subdivision_required"))
    }

    /// Called inside the immediate Model Control transaction; a preflight is
    /// neither a slot reservation nor permission to ignore a newer policy.
    pub(crate) fn manager_v2_admit_launch_origin(
        &self,
        origin: &ManagerResourceLaunchOrigin,
        request: &crate::model_control::ModelAdmissionRequest,
        provider: SessionProvider,
    ) -> Result<Option<(HarnessManagerConfigV1, Option<Uuid>)>> {
        if request.owner.session_id != Some(origin.session_id)
            || request.owner.project_id != origin.project_id
            || self.get_session(origin.session_id)?.is_some()
            || self.manager_v2_ledger_spend(origin.session_id)?.0 != 0
        {
            return Err(refused("manager_v2_launch_identity_changed"));
        }
        self.manager_v2_check_launch_origin(origin, request, provider, None)
    }

    /// An exact unexecuted successor/closure replay can reuse a permit only
    /// after the same current checks. Existing accounting is credited once;
    /// a legacy unrecorded reservation is charged before returning authority.
    pub(crate) fn manager_v2_replay_launch_origin(
        &self,
        origin: &ManagerResourceLaunchOrigin,
        request: &crate::model_control::ModelAdmissionRequest,
        provider: SessionProvider,
        invocation: Uuid,
    ) -> Result<()> {
        if request.owner.session_id != Some(origin.session_id)
            || request.owner.project_id != origin.project_id
            || self.get_session(origin.session_id)?.is_some()
            || self.manager_v2_ledger_spend(origin.session_id)?.0 != 1
        {
            return Err(refused("manager_v2_launch_identity_changed"));
        }
        if let Some((config, epic)) =
            self.manager_v2_check_launch_origin(origin, request, provider, Some(origin.session_id))?
        {
            if let Some(record) = self
                .manager_v2_selected_launch_records(&config)?
                .into_iter()
                .find(|record| record.key == origin.session_id.to_string())
            {
                if record.epic_id != epic
                    || record.payload["parent_id"] != json!(origin.parent_id)
                    || record.payload["provider"] != json!(provider)
                    || record.payload["invocation_id"] != json!(invocation)
                {
                    return Err(refused("manager_v2_launch_reservation_changed"));
                }
            } else {
                self.manager_v2_record_launch_origin(origin, &config, epic, provider, invocation)?;
            }
        }
        Ok(())
    }

    fn manager_v2_check_launch_origin(
        &self,
        origin: &ManagerResourceLaunchOrigin,
        request: &crate::model_control::ModelAdmissionRequest,
        provider: SessionProvider,
        existing_session: Option<Uuid>,
    ) -> Result<Option<(HarnessManagerConfigV1, Option<Uuid>)>> {
        origin.validate_reservation(self, Some((request, provider)))?;
        let provider = self.manager_resource_provider(
            request.owner.session_id,
            provider,
            request.model.as_deref(),
        )?;
        if let Some(claim) = origin.manager_succession_claim() {
            return self
                .manager_succession_resource_gate(claim, existing_session)
                .map(|config| Some((config, None)));
        }
        if origin.is_appointment() {
            // #1314: the effect-time recheck of a delegated appointment, in
            // the admission transaction: the grantor (same epoch) and every
            // current cap. The reservation is recorded in its ledger.
            let appointment = self.launched_appointment_for_session(origin.session_id)?;
            return self
                .manager_v2_appointment_resource_gate(
                    appointment.grantor_node_id,
                    appointment.grantor_authority_epoch,
                    appointment.launch_project_id,
                    provider,
                    request.model.as_deref(),
                    existing_session,
                    appointment.charged,
                )
                .map(|config| Some((config, None)));
        }
        let scope = self.manager_v2_launch_parent_scope(
            origin
                .parent_id
                .ok_or_else(|| refused("manager_v2_launch_parent_missing"))?,
            origin.project_id,
            origin.kind,
        )?;
        if origin.scope.is_some()
            && origin.scope
                != scope
                    .as_ref()
                    .map(|(c, _)| (c.manager_session_id, c.row_version))
        {
            return Err(refused("manager_v2_launch_scope_changed"));
        }
        if let Some((config, epic)) = scope.as_ref() {
            if origin.policy_required
                && self
                    .get_harness_manager_policy(config.project_id)?
                    .is_none_or(|g| g.revoked)
            {
                return Err(refused("manager_v2_launch_scope_changed"));
            }
            let subject: Vec<Uuid> = std::iter::once(origin.session_id)
                .chain(origin.parent_id)
                .collect();
            self.manager_v2_resource_gate_for_launch(
                config,
                *epic,
                provider,
                request.model.as_deref(),
                existing_session,
                &subject,
            )?;
        } else if let Some(project) = origin.project_id {
            // #1274: no manager cohort accounts for this launch; every
            // portfolio node covering the project still caps it.
            self.manager_v2_portfolio_gate(
                project,
                existing_session,
                origin.parent_id,
                provider,
                request.model.as_deref(),
                true,
            )?;
        }
        Ok(scope)
    }

    pub(crate) fn manager_v2_record_launch_origin(
        &self,
        origin: &ManagerResourceLaunchOrigin,
        config: &HarnessManagerConfigV1,
        epic: Option<Uuid>,
        provider: SessionProvider,
        invocation: Uuid,
    ) -> Result<()> {
        if let Some(claim) = origin.manager_succession_claim() {
            self.record_manager_succession_admission_on(claim)?;
            return Ok(());
        }
        let key = origin.session_id.to_string();
        self.manager_v2_put_record(
            config,
            ORIGIN_KIND,
            &key,
            epic,
            0,
            &json!({"parent_id":origin.parent_id,"provider":provider,"invocation_id":invocation}),
        )?;
        // No prior session or admitted history existed at this admission. Keep
        // that proof after failed publication, settlement and reopen.
        self.manager_v2_put_record(
            config,
            SPEND_KIND,
            &key,
            epic,
            0,
            &serde_json::to_value(SpendCheckpoint {
                known_floor_usd: 0.0,
                zero_origin: true,
            })?,
        )?;
        Ok(())
    }

    /// Materialize only current members. Historical descendants and receipts
    /// are traversed in SQL so retired rows cannot exhaust the live budget.
    #[allow(clippy::too_many_lines)] // The recursive selection and row validation stay together.
    pub(crate) fn manager_v2_cohort(
        &self,
        config: &HarnessManagerConfigV1,
    ) -> Result<Vec<ManagerCohortMemberV2>> {
        #[cfg(any(test, feature = "test-seam"))]
        {
            self.manager_intent_idle.borrow_mut().cohort_reads += 1;
        }
        // #6543: the lineage holds every historical member (~6k on the live
        // hub, nearly all Archived). Reading `s.status` or `s.session_kind`
        // per member walks the row's overflow chain past the large `query`
        // column: ~21.7k cold pages per call, which is the whole sessions
        // table. Both predicates are answered without the row instead:
        // - `status` is NOT NULL and `id` is unique, so a matched row's status
        //   is outside the terminal set exactly when its id is not among the
        //   terminal ids, which the V119 partial index
        //   idx_sessions_terminal_reclaim_page_v119 lists without table reads
        //   (its WHERE is this IN list, in this order). `ifnull` keeps a NULL
        //   id out of the NOT IN set, and the `s.id IS NOT NULL` guard keeps
        //   an unmatched row false, as `NULL NOT IN (...)` never matched.
        // - `session_kind='Epic'` is read only for the configured Epic ids,
        //   once per statement; an unmatched row stays false as before.
        let mut stmt = self.conn.prepare(MANAGER_V2_COHORT_SQL)?;
        let raw = stmt
            .query_map(
                params![
                    serde_json::to_string(&config.epic_ids)?,
                    config.project_id.to_string(),
                    config.manager_session_id.to_string(),
                    config.row_version,
                    // Hub #3315: a home seat rotates within the home project.
                    rsi_common::types::Project::HOME_ID.to_string()
                ],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, usize>(2)?,
                        r.get::<_, bool>(3)?,
                        r.get::<_, bool>(4)?,
                    ))
                },
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        if raw.len() > COHORT_BUDGET {
            return Err(refused("manager_v2_cohort_subdivision_required"));
        }
        if raw.iter().any(|r| r.3) {
            return Err(refused("manager_v2_cohort_cycle"));
        }
        if raw.iter().any(|r| r.4) {
            return Err(refused("manager_v2_rotation_attribution_changed"));
        }
        let mut members = BTreeMap::new();
        for (id, epic, _, _, _) in raw {
            let id =
                Uuid::parse_str(&id).map_err(|_| refused("manager_v2_invalid_stored_identity"))?;
            let epic = epic
                .map(|value| {
                    Uuid::parse_str(&value)
                        .map_err(|_| refused("manager_v2_invalid_stored_identity"))
                })
                .transpose()?;
            let Some(session) = self.get_session(id)? else {
                continue; // An admitted but unpublished launch is a reservation.
            };
            // Hub #3315: a portfolio seat runs in the home project and is
            // charged to the admission project of the appointment that
            // launched its lineage; it is a member of that project's cohort.
            let attributed = session.project_id == Some(config.project_id)
                || (session
                    .project_id
                    .is_some_and(rsi_common::types::Project::is_home_id)
                    && self.appointment_admission_project_for_lineage(id)?
                        == Some(config.project_id));
            if !attributed {
                return Err(refused("manager_v2_cohort_project_mismatch"));
            }
            if epic == Some(id) {
                if session.session_kind != SessionKind::Epic {
                    return Err(refused("manager_v2_legal_epic_required"));
                }
            } else if epic.is_some() {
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
            members.insert(
                id,
                ManagerCohortMemberV2 {
                    session,
                    epic_id: epic,
                },
            );
        }
        Ok(members.into_values().collect())
    }

    /// Exact current selected Epic; historical accounting never grants this.
    pub(crate) fn manager_v2_live_epic_for_session(
        &self,
        config: &HarnessManagerConfigV1,
        id: Uuid,
    ) -> Result<Uuid> {
        let session = self
            .get_session(id)?
            .ok_or_else(|| refused("manager_v2_decision_target_changed"))?;
        let epic = session
            .parent_id
            .ok_or_else(|| refused("manager_v2_decision_target_changed"))?;
        if session.project_id != Some(config.project_id)
            || matches!(
                session.status,
                SessionStatus::Archived | SessionStatus::Deleted
            )
            || !rsi_common::legal_children(Some(SessionKind::Epic)).contains(&session.session_kind)
            || !config.epic_ids.contains(&epic)
        {
            return Err(refused("manager_v2_decision_target_changed"));
        }
        self.manager_epic(config.project_id, epic)?;
        Ok(epic)
    }

    fn manager_v2_ledger_spend(&self, id: Uuid) -> Result<(i64, f64, i64)> {
        let (count, known, unknown): (i64, f64, i64) = self.conn.query_row(
            // Own cost per invocation, not the session running total (#2593).
            concat!(
                "SELECT COUNT(*), COALESCE(SUM(CASE WHEN ci.cost_increment_usd>=0 THEN ci.cost_increment_usd ELSE 0 END),0),
                COALESCE(SUM(ci.cost_increment_usd IS NULL OR ci.cost_increment_usd<0),0)
             FROM model_invocations mi
             JOIN (",
                // #2939: only this session's invocations, never the whole table.
                crate::model_control::cost::cost_increment_for_session_sql!(),
                ") ci ON ci.invocation_id = mi.id
             WHERE mi.session_id=?1 AND mi.admission_status='admitted'"
            ),
            [id.to_string()], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        Ok((
            count,
            valid_cost(Some(known)).unwrap_or(0.0),
            unknown + i64::from(!known.is_finite()),
        ))
    }

    /// SQL keeps the historical identity set and per-session maxima inside
    /// `SQLite`. Only the two totals cross into the manager snapshot.
    fn manager_v2_historical_spend(&self, config: &HarnessManagerConfigV1) -> Result<(f64, i64)> {
        self.manager_v2_scoped_spend(
            config,
            &[(config.manager_session_id, config.row_version)],
            &[],
        )
    }

    fn scoped_spend_ctes(foreign_ctes: &str) -> String {
        format!(
            // sql-dynamic-ok: static foreign-origin CTE text (#1309, #9471).
            "WITH RECURSIVE {foreign_ctes}, descendants(id) AS (
                SELECT value FROM json_each(?1)
                UNION SELECT s.id FROM sessions s
                  JOIN descendants d ON s.parent_id=d.id
             ), seeds(id) AS (
                SELECT id FROM descendants
                UNION SELECT session_id FROM harness_manager_v2_entities
                  WHERE project_id=?2 AND (manager_session_id,scope_version) IN (SELECT json_extract(value,'$[0]'),json_extract(value,'$[1]') FROM json_each(?5))
                    AND kind NOT IN ('Epic','Group')
                UNION SELECT record_key FROM harness_manager_v2_records
                  WHERE project_id=?2 AND (manager_session_id,scope_version) IN (SELECT json_extract(value,'$[0]'),json_extract(value,'$[1]') FROM json_each(?5))
                    AND kind='resource_spend'
                UNION SELECT record_key FROM harness_manager_v2_records
                  WHERE project_id=?2 AND kind='resource_launch_origin'
                    AND epic_id IN (SELECT value FROM json_each(?1))
                UNION SELECT session_id FROM manager_root_resource_origins WHERE project_id=?2
             ), lineage(id) AS (
                SELECT id FROM seeds
                UNION SELECT e.successor_session_id
                  FROM harness_manager_rotation_edges e JOIN lineage l ON e.predecessor_session_id=l.id
             ), ids AS (
                SELECT DISTINCT id FROM lineage
             ), billed AS (
                SELECT ci.session_id,rsi_billed_usage(ci.provider,ci.model,ci.cost_increment_usd,
                    (SELECT json_group_object(key,value) FROM daemon_settings WHERE key IN ('claude_billing_mode','codex_billing_mode','codexappserver_billing_mode','pioneer_billing_mode','antigravity_billing_mode','billing_login.claude','billing_login.codex'))) usage
                FROM ({cost_increment}) ci WHERE ci.admission_status='admitted' GROUP BY ci.session_id
             ), ledger AS (
                SELECT session_id,json_extract(usage,'$[0]') count,json_extract(usage,'$[1]') cost,
                    json_extract(usage,'$[2]') missing,json_extract(usage,'$[3]') subscription_count
                FROM billed
             ), checkpoints AS (
                SELECT c.record_key,
                  json_extract(c.payload_json,'$.zero_origin') zero_origin,
                  json_extract(c.payload_json,'$.known_floor_usd') known_floor_usd,
                  ROW_NUMBER() OVER (PARTITION BY c.record_key ORDER BY
                    (c.manager_session_id=?3 AND c.scope_version=?4) DESC,
                    c.scope_version DESC) rank
                FROM harness_manager_v2_records c JOIN ids ON ids.id=c.record_key
                WHERE c.project_id=?2 AND c.kind='resource_spend'
                  AND ((c.manager_session_id,c.scope_version) IN
                      (SELECT json_extract(value,'$[0]'),json_extract(value,'$[1]') FROM json_each(?5))
                    OR (c.epic_id IN (SELECT value FROM json_each(?1))
                      AND EXISTS(SELECT 1 FROM harness_manager_v2_records o
                        WHERE o.project_id=c.project_id AND o.manager_session_id=c.manager_session_id
                          AND o.scope_version=c.scope_version AND o.record_key=c.record_key
                          AND o.kind='resource_launch_origin')))
             ), measured AS MATERIALIZED (
                SELECT ids.id,s.id session_id,s.status session_status,s.cost_usd session_cost,
                  COALESCE(l.count,0) count,COALESCE(l.cost,0) ledger,
                  COALESCE(l.missing,0) missing,COALESCE(l.subscription_count,0) subscription_count,
                  CASE WHEN s.cost_usd>=0 AND s.cost_usd<=1e308 THEN s.cost_usd
                    WHEN s.status='Starting' AND s.cost_usd IS NULL
                      AND NOT EXISTS(SELECT 1 FROM conversation_events ce WHERE ce.session_id=s.id)
                    THEN 0.0 ELSE NULL END legacy,
                  r.zero_origin root_zero,r.known_floor_usd root_floor,
                  c.zero_origin checkpoint_zero,c.known_floor_usd checkpoint_floor,
                  {billing_mode} billing_mode
                FROM ids LEFT JOIN sessions s ON s.id=ids.id
                  LEFT JOIN ledger l ON l.session_id=ids.id
                  LEFT JOIN manager_root_resource_origins r ON r.session_id=ids.id AND r.project_id=?2
                  LEFT JOIN checkpoints c ON c.record_key=ids.id AND c.rank=1
                WHERE (s.id IS NULL OR (s.project_id=?2 AND s.session_kind NOT IN ('Epic','Group')))
                  AND (json_array_length(?6)=0 OR ids.id NOT IN (SELECT id FROM foreign_ids))
             )",
            cost_increment = crate::model_control::cost::cost_increment_for_ids_sql!(),
            billing_mode = "rsi_billing_mode(COALESCE(s.provider,r.provider),s.model,(SELECT json_group_object(key,value) FROM daemon_settings WHERE key IN ('claude_billing_mode','codex_billing_mode','codexappserver_billing_mode','pioneer_billing_mode','antigravity_billing_mode','billing_login.claude','billing_login.codex')))",
        )
    }

    /// [`Store::manager_v2_historical_spend`] over the seeds of every ledger
    /// in `ledgers` (`config`'s own first), without any session a node of
    /// `foreign` originated (#1309, see `charge`).
    fn manager_v2_scoped_spend(
        &self,
        config: &HarnessManagerConfigV1,
        ledgers: &[(Uuid, i64)],
        foreign: &[Uuid],
    ) -> Result<(f64, i64)> {
        #[cfg(any(test, feature = "test-seam"))]
        {
            self.manager_intent_idle.borrow_mut().scoped_spend_reads += 1;
        }
        let ledgers = serde_json::to_string(
            &ledgers
                .iter()
                .map(|(manager, version)| json!([manager.to_string(), version]))
                .collect::<Vec<_>>(),
        )?;
        let ctes = Self::scoped_spend_ctes(&charge::foreign_ctes("?2", "?6"));
        let totals = self.conn.query_row(
            &format!(
                // sql-dynamic-ok: static scoped-spend CTE text (#1309, #9471).
                "{ctes}
                 SELECT COALESCE(SUM(CASE WHEN billing_mode='subscription' OR subscription_count>0 THEN ledger ELSE MAX(ledger,COALESCE(legacy,0),
                         COALESCE(root_floor,checkpoint_floor,0)) END),0),
                    COALESCE(SUM(CASE WHEN billing_mode='subscription' OR subscription_count>0 THEN missing WHEN session_id IS NULL THEN
                       missing + (COALESCE(root_zero,checkpoint_zero,0)=0)
                      WHEN count=0 THEN (legacy IS NULL OR (root_zero IS NOT NULL AND root_zero=0))
                      ELSE missing + (COALESCE(root_zero,checkpoint_zero,0)=0) END),0)
                 FROM measured"
            ),
            params![
                serde_json::to_string(&config.epic_ids)?,
                config.project_id.to_string(),
                config.manager_session_id.to_string(),
                config.row_version,
                ledgers,
                serde_json::to_string(foreign)?
            ],
            |row| Ok((row.get::<_, f64>(0)?, row.get::<_, i64>(1)?)),
        )?;
        Ok(totals)
    }

    pub(crate) fn manager_v2_scoped_spend_breakdown(
        &self,
        config: &HarnessManagerConfigV1,
        ledgers: &[(Uuid, i64)],
        foreign: &[Uuid],
    ) -> Result<Vec<(Uuid, f64, i64, bool)>> {
        #[cfg(any(test, feature = "test-seam"))]
        {
            self.manager_intent_idle.borrow_mut().scoped_spend_reads += 1;
        }
        let ledgers = serde_json::to_string(
            &ledgers
                .iter()
                .map(|(manager, version)| json!([manager.to_string(), version]))
                .collect::<Vec<_>>(),
        )?;
        let ctes = Self::scoped_spend_ctes(&charge::foreign_ctes("?2", "?6"));
        let sql = format!(
            // sql-dynamic-ok: static scoped-spend CTE text (#9471).
            "{ctes}
             SELECT id,
                    CASE WHEN billing_mode='subscription' OR subscription_count>0 THEN ledger ELSE MAX(ledger,COALESCE(legacy,0),
                         COALESCE(root_floor,checkpoint_floor,0)) END,
                    CASE WHEN billing_mode='subscription' OR subscription_count>0 THEN missing WHEN session_id IS NULL THEN
                       missing + (COALESCE(root_zero,checkpoint_zero,0)=0)
                      WHEN count=0 THEN (legacy IS NULL OR (root_zero IS NOT NULL AND root_zero=0))
                      ELSE missing + (COALESCE(root_zero,checkpoint_zero,0)=0) END,
                    COALESCE(session_id IS NOT NULL AND session_status='Starting' AND session_cost IS NULL AND legacy=0.0, 0)
             FROM measured"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let raw = stmt
            .query_map(
                params![
                    serde_json::to_string(&config.epic_ids)?,
                    config.project_id.to_string(),
                    config.manager_session_id.to_string(),
                    config.row_version,
                    ledgers,
                    serde_json::to_string(foreign)?
                ],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, f64>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, bool>(3)?,
                    ))
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        raw.into_iter()
            .map(|(id, known, unknown, starting_zero)| {
                Ok((
                    Uuid::parse_str(&id)
                        .map_err(|_| refused("manager_v2_invalid_stored_identity"))?,
                    known,
                    unknown,
                    starting_zero,
                ))
            })
            .collect()
    }

    pub(crate) fn manager_v2_session_billed_usage(
        &self,
        id: Uuid,
        billing_settings_json: &str,
    ) -> Result<(i64, f64, i64, i64)> {
        let usage: String = self
            .conn
            .prepare_cached(concat!(
                "SELECT rsi_billed_usage(ci.provider,ci.model,ci.cost_increment_usd,?2)
             FROM (",
                crate::model_control::cost::cost_increment_for_session_sql!(),
                ") ci WHERE ci.admission_status='admitted'"
            ))?
            .query_row(params![id.to_string(), billing_settings_json], |row| {
                row.get(0)
            })?;
        let parsed: (i64, f64, i64, i64) = serde_json::from_str(&usage)?;
        Ok(parsed)
    }

    pub(crate) fn manager_v2_legacy_spend(&self, session: &Session) -> Result<Option<f64>> {
        self.manager_v2_legacy_spend_for(session.id, session.status, session.cost_usd)
    }

    pub(crate) fn manager_v2_legacy_spend_for(
        &self,
        id: Uuid,
        status: SessionStatus,
        cost_usd: Option<f64>,
    ) -> Result<Option<f64>> {
        if let Some(cost) = valid_cost(cost_usd) {
            return Ok(Some(cost));
        }
        if status == SessionStatus::Starting && cost_usd.is_none() {
            let events: bool = self.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM conversation_events WHERE session_id=?1)",
                [id.to_string()],
                |r| r.get(0),
            )?;
            if !events {
                return Ok(Some(0.0));
            }
        }
        Ok(None)
    }

    /// Shared positive attribution predicate for both the unbounded attribution walk
    /// and its SQL prefilter. `session_id_expr` is an internal SQL expression.
    fn manager_v2_rotation_spend_attribution_predicate(session_id_expr: &str) -> String {
        format!(
            "EXISTS(SELECT 1 FROM manager_root_resource_origins
                   WHERE session_id={session_id_expr} AND project_id=?2)
             OR EXISTS(SELECT 1 FROM harness_manager_v2_entities
                       WHERE session_id={session_id_expr} AND project_id=?2
                         AND manager_session_id=?3 AND scope_version=?4
                         AND kind NOT IN ('Epic','Group'))
             OR EXISTS(SELECT 1 FROM harness_manager_v2_records
                       WHERE record_key={session_id_expr} AND project_id=?2
                         AND manager_session_id=?3 AND scope_version=?4
                         AND kind='resource_spend')
             OR EXISTS(SELECT 1 FROM sessions
                       WHERE id={session_id_expr}
                         AND parent_id IN (SELECT value FROM json_each(?5)))"
        )
    }

    /// Follow only exact rotation receipts back to a persisted spend origin.
    /// Each step uses indexed identity/edge lookups, so retired history never
    /// enters the live cohort or an unbounded Rust collection.
    fn manager_v2_rotation_spend_attributed(
        &self,
        config: &HarnessManagerConfigV1,
        session: &Session,
    ) -> Result<bool> {
        let mut current = session.clone();
        let mut seen = HashSet::new();
        // No hop bound (#6541, like #6514): the walk reaches the origin, and a
        // revisited session refuses `manager_v2_cohort_cycle`.
        loop {
            if !seen.insert(current.id) {
                return Err(refused("manager_v2_cohort_cycle"));
            }
            if seen.len() > 1 {
                let predicate = Self::manager_v2_rotation_spend_attribution_predicate("?1");
                let origin: bool = self.conn.query_row(
                    &format!("SELECT {predicate}"),
                    params![
                        current.id.to_string(),
                        config.project_id.to_string(),
                        config.manager_session_id.to_string(),
                        config.row_version,
                        serde_json::to_string(&config.epic_ids)?
                    ],
                    |row| row.get(0),
                )?;
                if origin {
                    return Ok(true);
                }
            }
            let predecessor_id = match current.continued_from {
                Some(id) => Some(id),
                None => self.lineage_detachment_predecessor(current.id)?,
            };
            let Some(predecessor_id) = predecessor_id else {
                return Ok(false);
            };
            let receipt: bool = self.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM harness_manager_rotation_edges
                 WHERE predecessor_session_id=?1 AND successor_session_id=?2)",
                params![predecessor_id.to_string(), current.id.to_string()],
                |row| row.get(0),
            )?;
            if !receipt {
                return Ok(false);
            }
            let predecessor = self
                .get_session(predecessor_id)?
                .ok_or_else(|| refused("manager_v2_rotation_attribution_changed"))?;
            if predecessor.project_id != Some(config.project_id)
                || current.project_id != Some(config.project_id)
                || predecessor.session_kind != current.session_kind
                || predecessor.rotation_depth.checked_add(1) != Some(current.rotation_depth)
            {
                return Err(refused("manager_v2_rotation_attribution_changed"));
            }
            current = predecessor;
        }
    }

    /// Avoid applying the spend walk to sessions whose exact rotation
    /// lineage has no manager attribution. This probe stays in `SQLite` and only
    /// follows receipted edges; the Rust walk above remains the source
    /// of validation and refusal behavior for attributed lineages.
    fn manager_v2_rotation_lineage_has_spend_attribution(
        &self,
        config: &HarnessManagerConfigV1,
        session: &Session,
    ) -> Result<bool> {
        let predicate = Self::manager_v2_rotation_spend_attribution_predicate("lineage.id");
        self.conn
            .query_row(
                &format!(
                    "WITH RECURSIVE lineage(id) AS (
                    SELECT ?1
                    UNION
                    SELECT predecessor.id
                    FROM lineage
                    JOIN sessions successor ON successor.id=lineage.id
                    JOIN sessions predecessor ON predecessor.id=CASE
                        WHEN successor.continued_from IS NOT NULL THEN successor.continued_from
                        ELSE (SELECT detached_from_session_id FROM session_lineage_detachments
                              WHERE session_id=successor.id)
                    END
                    JOIN harness_manager_rotation_edges edge
                      ON edge.predecessor_session_id=predecessor.id
                     AND edge.successor_session_id=successor.id
                )
                SELECT EXISTS(
                    SELECT 1 FROM lineage
                    WHERE {predicate}
                )"
                ),
                params![
                    session.id.to_string(),
                    config.project_id.to_string(),
                    config.manager_session_id.to_string(),
                    config.row_version,
                    serde_json::to_string(&config.epic_ids)?
                ],
                |row| row.get(0),
            )
            .map_err(Into::into)
    }

    /// Called only in the existing immediate Model Control admission transaction.
    /// A positive legacy amount and a later aggregate may overlap: preserve the
    /// known floor and declare coverage unknown instead of dropping or adding it.
    pub(crate) fn manager_v2_capture_resource_spend(&self, session_id: Uuid) -> Result<()> {
        let Some(session) = self.get_session(session_id)? else {
            return Ok(());
        };
        let Some(project) = session.project_id else {
            return Ok(());
        };
        let Some(config) = self.get_harness_manager(project)? else {
            return Ok(());
        };
        if self
            .get_harness_manager_policy(project)?
            .is_none_or(|g| g.revoked)
        {
            return Ok(());
        }
        // A finished session drops out of the live cohort. Its next admission
        // must still checkpoint the legacy floor before Model Control resets
        // the session estimate. Resolve this one identity without loading the
        // historical cohort into Rust.
        let root: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM manager_root_resource_origins
             WHERE session_id=?1 AND project_id=?2)",
            params![session_id.to_string(), project.to_string()],
            |row| row.get(0),
        )?;
        // Follow this session's persisted ancestry, including retired rows.
        // A direct-parent check misses descendants below an Epic child, while
        // loading the live cohort would discard this completed identity.
        let epic = self
            .conn
            .query_row(
                "WITH RECURSIVE ancestry(id,parent_id) AS (
                    SELECT id,parent_id FROM sessions WHERE id=?1 AND project_id=?2
                    UNION SELECT p.id,p.parent_id FROM sessions p
                    JOIN ancestry a ON p.id=a.parent_id
                    WHERE p.project_id=?2
                 )
                 SELECT id FROM ancestry WHERE id IN (SELECT value FROM json_each(?3)) LIMIT 1",
                params![
                    session_id.to_string(),
                    project.to_string(),
                    serde_json::to_string(&config.epic_ids)?
                ],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .map(|id| {
                Uuid::parse_str(&id).map_err(|_| refused("manager_v2_invalid_stored_identity"))
            })
            .transpose()?;
        let attributed: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM harness_manager_v2_entities
                 WHERE session_id=?1 AND project_id=?2 AND manager_session_id=?3
                   AND scope_version=?4 AND kind NOT IN ('Epic','Group'))
               OR EXISTS(SELECT 1 FROM harness_manager_v2_records
                 WHERE record_key=?1 AND project_id=?2 AND manager_session_id=?3
                   AND scope_version=?4 AND kind='resource_spend')",
            params![
                session_id.to_string(),
                project.to_string(),
                config.manager_session_id.to_string(),
                config.row_version
            ],
            |row| row.get(0),
        )?;
        if !root
            && epic.is_none()
            && !attributed
            && (!self.manager_v2_rotation_lineage_has_spend_attribution(&config, &session)?
                || !self.manager_v2_rotation_spend_attributed(&config, &session)?)
        {
            return Ok(());
        }
        if root {
            let (_, ledger, _) = self.manager_v2_ledger_spend(session_id)?;
            let legacy = self.manager_v2_legacy_spend(&session)?;
            self.record_manager_root_spend_floor(session_id, ledger.max(legacy.unwrap_or(0.0)))?;
            return Ok(());
        }
        let prior = self.manager_v2_record(&config, SPEND_KIND, &session_id.to_string())?;
        let prior_value = self.manager_v2_spend_checkpoint(&config, session_id)?;
        let (count, ledger, _) = self.manager_v2_ledger_spend(session_id)?;
        let legacy = self.manager_v2_legacy_spend(&session)?;
        let checkpoint = SpendCheckpoint {
            known_floor_usd: ledger
                .max(legacy.unwrap_or(0.0))
                .max(prior_value.as_ref().map_or(0.0, |p| p.known_floor_usd)),
            zero_origin: prior_value
                .as_ref()
                .map_or(count == 0 && legacy == Some(0.0), |p| {
                    // A denied attempt has not established ledger coverage.
                    // Recheck history until the first actual admission exists.
                    p.zero_origin && (count > 0 || legacy == Some(0.0))
                }),
        };
        let payload = serde_json::to_value(checkpoint)?;
        if prior.as_ref().is_none_or(|r| r.payload != payload) {
            self.manager_v2_put_record(
                &config,
                SPEND_KIND,
                &session_id.to_string(),
                prior.as_ref().and_then(|r| r.epic_id).or(epic),
                prior.as_ref().map_or(0, |r| r.row_version),
                &payload,
            )?;
        }
        Ok(())
    }

    /// A pending UUID remains part of a selected Epic across scope revisions
    /// or manager replacement. These are accounting records, not live grants.
    pub(crate) fn manager_v2_selected_launch_records(
        &self,
        config: &HarnessManagerConfigV1,
    ) -> Result<Vec<super::harness_manager_v2::ManagerRecordV2>> {
        // #6543: the terminal-status test reads no sessions row, as in
        // `manager_v2_cohort` (~6k launch records, ~21.7k cold pages per call
        // through the overflow chain). `s.id IS NULL` already holds for an
        // unmatched row.
        let mut stmt = self.conn.prepare(SELECTED_LAUNCH_RECORDS_SQL)?;
        let rows = stmt
            .query_map(
                params![
                    config.project_id.to_string(),
                    config.manager_session_id.to_string(),
                    config.row_version,
                    serde_json::to_string(&config.epic_ids)?
                ],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        if rows.len() > COHORT_BUDGET {
            return Err(refused("manager_v2_cohort_subdivision_required"));
        }
        rows.into_iter()
            .map(|(manager, scope, key)| {
                let mut historical = config.clone();
                historical.manager_session_id = Uuid::parse_str(&manager)
                    .map_err(|_| refused("manager_v2_invalid_stored_identity"))?;
                historical.row_version = scope;
                self.manager_v2_record(&historical, ORIGIN_KIND, &key)?
                    .ok_or_else(|| refused("manager_v2_launch_origin_missing"))
            })
            .collect()
    }

    fn manager_v2_spend_checkpoint(
        &self,
        config: &HarnessManagerConfigV1,
        id: Uuid,
    ) -> Result<Option<SpendCheckpoint>> {
        if let Some(record) = self.manager_v2_record(config, SPEND_KIND, &id.to_string())? {
            return Ok(Some(serde_json::from_value(record.payload)?));
        }
        // Only an exact daemon-authored fresh origin can carry its zero-history
        // proof into a later selected scope. Bare telemetry cannot do this.
        let json: Option<String> = self.conn.query_row(
            "SELECT s.payload_json FROM harness_manager_v2_records s
             JOIN harness_manager_v2_records o ON o.project_id=s.project_id AND o.manager_session_id=s.manager_session_id
               AND o.scope_version=s.scope_version AND o.record_key=s.record_key AND o.kind='resource_launch_origin'
             WHERE s.project_id=?1 AND s.kind='resource_spend' AND s.record_key=?2
               AND o.epic_id IN (SELECT value FROM json_each(?3))
             ORDER BY s.scope_version DESC LIMIT 1",
            params![config.project_id.to_string(),id.to_string(),serde_json::to_string(&config.epic_ids)?], |row| row.get(0),
        ).optional()?;
        json.map(|json| serde_json::from_str(&json).map_err(Into::into))
            .transpose()
    }

    /// Rotation admission precedes the successor row and committed custody edge.
    /// The durable invocation parent attributes that reservation, including a
    /// failed establishment, without granting the candidate any live authority.
    fn manager_v2_resource_reservations(
        &self,
        config: &HarnessManagerConfigV1,
        cohort: &[ManagerCohortMemberV2],
    ) -> Result<BTreeMap<Uuid, (SessionProvider, Option<Uuid>)>> {
        let ids = serde_json::to_string(&cohort.iter().map(|m| m.session.id).collect::<Vec<_>>())?;
        let mut stmt = self.conn.prepare(
            "SELECT DISTINCT child.session_id,child.provider,parent.session_id FROM model_invocations child
             JOIN model_invocations parent ON parent.id=child.parent_invocation_id
             WHERE child.admission_status='admitted' AND child.purpose='session.rotate.child'
               AND child.project_id=?1 AND parent.project_id=?1
               AND child.status IN ('running','cancellation_requested')
               AND (parent.session_id IN (SELECT value FROM json_each(?2))
                 OR parent.session_id IN (SELECT session_id FROM harness_manager_v2_entities
                    WHERE project_id=?1 AND manager_session_id=?3 AND scope_version=?4
                      AND kind NOT IN ('Epic','Group')))
               AND child.session_id NOT IN (SELECT value FROM json_each(?2))
             ORDER BY child.session_id LIMIT 1025",
        )?;
        let rows = stmt
            .query_map(
                params![
                    config.project_id.to_string(),
                    ids,
                    config.manager_session_id.to_string(),
                    config.row_version
                ],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                },
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        if rows.len() + cohort.len() > COHORT_BUDGET {
            return Err(refused("manager_v2_cohort_subdivision_required"));
        }
        let mut owners = BTreeMap::new();
        for (id, provider, parent) in rows {
            let id =
                Uuid::parse_str(&id).map_err(|_| refused("manager_v2_invalid_stored_identity"))?;
            let provider = super::row_mappers::str_to_session_provider(&provider)?;
            let parent = Uuid::parse_str(&parent)
                .map_err(|_| refused("manager_v2_invalid_stored_identity"))?;
            let epic = cohort
                .iter()
                .find(|m| m.session.id == parent)
                .and_then(|m| m.epic_id);
            if owners
                .insert(id, (provider, epic))
                .is_some_and(|previous| previous != (provider, epic))
            {
                return Err(refused("manager_v2_rotation_attribution_changed"));
            }
        }
        for record in self.manager_v2_selected_launch_records(config)? {
            let id = Uuid::parse_str(&record.key)
                .map_err(|_| refused("manager_v2_invalid_stored_identity"))?;
            if cohort.iter().any(|member| member.session.id == id) {
                continue;
            }
            let provider: SessionProvider =
                serde_json::from_value(record.payload["provider"].clone())?;
            owners.entry(id).or_insert((provider, record.epic_id));
            if owners.len() + cohort.len() > COHORT_BUDGET {
                return Err(refused("manager_v2_cohort_subdivision_required"));
            }
        }
        for origin in self.manager_v2_root_origins(config.project_id)?.values() {
            if !cohort.iter().any(|m| m.session.id == origin.session_id) {
                owners
                    .entry(origin.session_id)
                    .or_insert((origin.provider, None));
            }
        }
        if owners.len() + cohort.len() > COHORT_BUDGET {
            return Err(refused("manager_v2_cohort_subdivision_required"));
        }
        Ok(owners)
    }

    /// This internal request is authored by the lifecycle kernel, never an
    /// agent DTO. Resolve its parent from the ledger rather than trusting a
    /// candidate's supplied continued_from or widening live manager authority.
    pub(crate) fn manager_v2_resource_admission(
        &self,
        request: &crate::model_control::ModelAdmissionRequest,
        provider: SessionProvider,
    ) -> Result<()> {
        // #4531: a resumed, retried or rotated manager descendant's stored
        // tuple meets the live grant chain before any resource is reserved.
        self.manager_resume_admission_gate(request, provider)?;
        if request.purpose.is_background_helper() {
            // #6984: a helper dispatched to an explicit endpoint reaches that
            // host whatever its model is spelled, so it takes the endpoint's
            // bucket, as `HarnessDispatch` does for dispatch.
            let bucket = if request.explicit_endpoint {
                provider
            } else {
                resource_provider(provider, request.model.as_deref())
            };
            return self.manager_v2_resource_admission_for_provider(request, bucket);
        }
        let Some(session) = request.owner.session_id else {
            return Ok(());
        };
        for provider in self
            .session_resource_providers(session, provider, request.model.as_deref())?
            .iter()
        {
            self.manager_v2_resource_admission_for_provider(request, provider)?;
        }
        Ok(())
    }

    fn manager_v2_resource_admission_for_provider(
        &self,
        request: &crate::model_control::ModelAdmissionRequest,
        provider: SessionProvider,
    ) -> Result<()> {
        use rsi_common::model_control::ModelInvocationPurpose;
        let Some(session) = request.owner.session_id else {
            return Ok(());
        };
        // #940: a background helper call (title, memory extraction, ...) is not
        // a lead launch: it is neither counted against nor refused by the lead
        // concurrency cap, but the spend capture and the pause/spend gates
        // still apply to it.
        if request.purpose != ModelInvocationPurpose::SessionRotateChild {
            self.manager_v2_capture_resource_spend(session)?;
            return self.manager_v2_resource_gate_for_session_scoped(
                session,
                provider,
                !request.purpose.is_background_helper(),
            );
        }
        let Some(project) = request.owner.project_id else {
            return Ok(());
        };
        let Some(config) = self.get_harness_manager(project)? else {
            return Ok(());
        };
        if self
            .get_harness_manager_policy(project)?
            .is_none_or(|g| g.revoked)
        {
            return Ok(());
        }
        let parent: Option<String> = self.conn.query_row(
            "SELECT session_id FROM model_invocations WHERE id=?1 AND project_id=?2 AND admission_status='admitted'",
            params![request.parent_invocation_id.map(|id| id.to_string()), project.to_string()], |r| r.get(0)).optional()?.flatten();
        let parent = parent
            .and_then(|id| Uuid::parse_str(&id).ok())
            .ok_or_else(|| refused("manager_v2_rotation_origin_unknown"))?;
        let cohort = self.manager_v2_cohort(&config)?;
        if let Some(member) = cohort.iter().find(|m| m.session.id == parent) {
            self.manager_v2_capture_resource_spend(parent)?;
            self.manager_v2_resource_gate_scoped(
                &config,
                member.epic_id,
                provider,
                request.model.as_deref(),
                Some(parent),
                true,
            )?;
        } else if let Some(session) = self.get_session(parent)? {
            if let Some(parent_id) = session.parent_id
                && let Some((_, epic)) = self.manager_v2_launch_parent_scope(
                    parent_id,
                    session.project_id,
                    session.session_kind,
                )?
            {
                self.manager_v2_resource_gate_scoped(
                    &config,
                    epic,
                    provider,
                    request.model.as_deref(),
                    Some(parent),
                    true,
                )?;
            }
            let attributed: bool = self.conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM harness_manager_v2_entities
                 WHERE session_id=?1 AND project_id=?2 AND manager_session_id=?3
                   AND scope_version=?4 AND kind NOT IN ('Epic','Group'))",
                params![
                    parent.to_string(),
                    project.to_string(),
                    config.manager_session_id.to_string(),
                    config.row_version
                ],
                |row| row.get(0),
            )?;
            if attributed {
                self.manager_v2_resource_gate_scoped(
                    &config,
                    None,
                    provider,
                    request.model.as_deref(),
                    Some(parent),
                    true,
                )?;
            }
        }
        Ok(())
    }

    /// The active leaves and rotation reservations of one cohort, by id: a
    /// live status or a running, capacity-holding admitted invocation.
    pub(crate) fn manager_v2_active_members(
        &self,
        cohort: &[ManagerCohortMemberV2],
        rotation: &BTreeMap<Uuid, (SessionProvider, Option<Uuid>)>,
    ) -> Result<BTreeMap<Uuid, ResourceProviders>> {
        let candidates = rsi_common::provider_resources::resource_candidates(
            cohort.iter().map(|m| &m.session),
            rotation.iter().map(|(id, (provider, _))| (*id, *provider)),
        );
        let ids = serde_json::to_string(&candidates.keys().collect::<Vec<_>>())?;
        let helper_purposes =
            rsi_common::model_control::ModelInvocationPurpose::background_helper_json_array();
        let mut stmt = self.conn.prepare(
            "SELECT DISTINCT session_id FROM model_invocations WHERE admission_status='admitted'
             AND status IN ('running','cancellation_requested') AND session_id IN (SELECT value FROM json_each(?1))
             AND purpose NOT IN (SELECT value FROM json_each(?2))
             AND id NOT IN (SELECT value FROM json_each(?3))",
        )?;
        let released = crate::model_control::call_control::capacity_released_ids_json();
        let running = stmt
            .query_map(params![&ids, &helper_purposes, &released], |r| {
                r.get::<_, String>(0)
            })?
            .collect::<rusqlite::Result<HashSet<_>>>()?;
        candidates
            .into_iter()
            .filter(|(id, (_, _, live))| *live || running.contains(&id.to_string()))
            .map(|(id, (runtime, model, _))| {
                Ok((id, self.session_resource_providers(id, runtime, model)?))
            })
            .collect()
    }

    /// The resources `config`'s own policy is charged for, as the resource
    /// gate counts them (#1336): with a portfolio node covering the project
    /// the live sessions and spend come from the same charged-usage path as
    /// the gate (#1309: the node's own ledger plus the chain ledgers below
    /// it, minus every foreign origin); otherwise the plain cohort snapshot,
    /// which the plain gate reads directly.
    pub fn manager_v2_resource_snapshot(&self, config: &HarnessManagerConfigV1) -> Result<Value> {
        self.manager_v2_resource_snapshot_in(config, None)
    }

    /// [`Self::manager_v2_resource_snapshot`] over `config`'s cohort when the
    /// caller already read it in this pass (#2494).
    pub(crate) fn manager_v2_resource_snapshot_in(
        &self,
        config: &HarnessManagerConfigV1,
        cohort: Option<&[ManagerCohortMemberV2]>,
    ) -> Result<Value> {
        #[cfg(any(test, feature = "test-seam"))]
        {
            self.manager_intent_idle
                .borrow_mut()
                .snapshot_recomputations += 1;
        }
        let charge = self.manager_v2_own_charge(config)?;
        if charge.is_plain() {
            return self.manager_v2_plain_resource_snapshot(config, cohort);
        }
        let members = self.manager_v2_charged_members(config, &charge, false, cohort)?;
        let (known_spend, unknown_spend) =
            self.manager_v2_charged_spend(config, &charge, &members.ledgers)?;
        let mut snapshot = self.manager_v2_plain_resource_snapshot_from(
            config,
            &members.split,
            known_spend,
            unknown_spend,
        )?;
        snapshot["accounting"] = json!("charged");
        snapshot["charged_ledgers"] = json!(members.ledgers.len());
        snapshot["cohort_complete"] = json!(members.live() <= COHORT_BUDGET);
        Ok(snapshot)
    }

    /// The unattributed snapshot of `config`'s own cohort and ledger.
    fn manager_v2_plain_resource_snapshot(
        &self,
        config: &HarnessManagerConfigV1,
        cohort: Option<&[ManagerCohortMemberV2]>,
    ) -> Result<Value> {
        let read;
        let cohort = match cohort {
            Some(cohort) => cohort,
            None => {
                read = self.manager_v2_cohort(config)?;
                &read
            }
        };
        let split = self.manager_v2_plain_usage(config, cohort)?;
        let (known_spend, unknown_spend) = self.manager_v2_historical_spend(config)?;
        let mut snapshot = self.manager_v2_plain_resource_snapshot_from(
            config,
            &split,
            known_spend,
            unknown_spend,
        )?;
        snapshot["accounting"] = json!("plain");
        Ok(snapshot)
    }

    /// The unattributed live members of `config`'s own cohort: the one
    /// computation behind the plain snapshot and the plain gate, so a reader
    /// sees what the gate enforces. Its spend is
    /// [`Self::manager_v2_historical_spend`], which the gate reads only under
    /// a spend cap (#6581).
    fn manager_v2_plain_usage(
        &self,
        config: &HarnessManagerConfigV1,
        cohort: &[ManagerCohortMemberV2],
    ) -> Result<seat::SeatSplit> {
        let rotation = self.manager_v2_resource_reservations(config, cohort)?;
        let active = self.manager_v2_active_members(cohort, &rotation)?;
        self.manager_v2_split_seat(config, active, &rotation.keys().copied().collect())
    }

    fn manager_v2_plain_resource_snapshot_from(
        &self,
        config: &HarnessManagerConfigV1,
        split: &seat::SeatSplit,
        known: f64,
        unknown: i64,
    ) -> Result<Value> {
        let active = &split.counted;
        let by_provider = provider_counts(active);
        let pending: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM harness_manager_v2_operations WHERE project_id=?1
             AND manager_session_id=?2 AND scope_version=?3 AND state IN ('queued','running')",
            params![
                config.project_id.to_string(),
                config.manager_session_id.to_string(),
                config.row_version
            ],
            |r| r.get(0),
        )?;
        // #1283: the policy of the principal this config is, not the project
        // manager's: a global seat's caps are its grant's, an area node's its
        // node grant's.
        let policy = match self.manager_policy_for_config(config) {
            Ok(policy) => policy,
            // An unresolvable node authority has no caps to show, rather than
            // the project manager's.
            Err(crate::error::DaemonError::InvalidParam(_)) => None,
            Err(error) => return Err(error),
        };
        // #674 K15b / #3416: the creation count the admission gate charges
        // against `max_created_sessions`: the sessions created in the last
        // `created_sessions_window_hours` (reviewer launches and uncreated
        // refusals excluded by K15a), beside the informational lifetime total.
        let limit = policy
            .as_ref()
            .map(|p| i64::from(p.policy.max_created_sessions));
        let window_hours = policy.as_ref().map_or(
            rsi_common::harness_manager_v2::DEFAULT_CREATED_SESSIONS_WINDOW_HOURS,
            |p| p.policy.created_sessions_window_hours,
        );
        let window = self.manager_v2_created_window_usage_at(
            config,
            window_hours,
            limit.unwrap_or(i64::MAX),
            chrono::Utc::now(),
        )?;
        let used = window.used;
        // #3417: each operator provider grant with its live spend, beside the
        // `bench.enabled` setting its bench work needs.
        let provider_grants = match &policy {
            Some(grant) if !grant.policy.provider_grants.is_empty() => {
                serde_json::to_value(self.provider_grant_statuses(
                    config.project_id,
                    &grant.policy.provider_grants,
                    chrono::Utc::now(),
                )?)?
            }
            _ => json!([]),
        };
        let bench_enabled = self
            .get_daemon_setting("bench.enabled")?
            .is_some_and(|value| value == "true");
        let summary = limit.map(|limit| {
            rsi_common::manager_budget::creation_window_summary(
                used,
                limit,
                window_hours,
                window.next_free_at.as_deref(),
            )
        });
        Ok(
            json!({"type":"resources", "key":"cohort", "active_sessions":active.len(),
            "active_by_provider":by_provider,
            // #235: what `max_active_sessions` counts, and the live sessions
            // of this manager's own seat lineage it does not.
            "counted_session_ids":active.keys().collect::<Vec<_>>(),
            "excluded_manager_seat_ids":split.seat_active.keys().collect::<Vec<_>>(),
            "active_basis":ACTIVE_BASIS,
            "pending_operations":pending,
            "created_sessions":{"used":used,"limit":limit,
                "remaining":limit.map(|limit| (limit - used).max(0)),
                "window_hours":window_hours,
                "next_free_at":window.next_free_at,
                "lifetime_total":window.lifetime,
                "summary":summary},
            "known_spend_usd":valid_cost(Some(known)), "unknown_spend_observations":unknown,
            "spend_basis":"metered_and_cloud_only_with_preserved_historical_floor; subscription estimates excluded",
            "billing_modes":self.billing_modes()?,
            "provider_windows":self.load_provider_rate_limit_snapshots_at(chrono::Utc::now())?,
            "provider_grants":provider_grants,"bench_enabled":bench_enabled,
            "policy":policy,"cohort_complete":true}),
        )
    }

    pub fn manager_v2_resource_gate(
        &self,
        config: &HarnessManagerConfigV1,
        epic_id: Option<Uuid>,
        provider: SessionProvider,
        existing_session: Option<Uuid>,
    ) -> Result<()> {
        let session = existing_session
            .map(|id| self.get_session(id))
            .transpose()?
            .flatten();
        self.manager_v2_resource_gate_scoped(
            config,
            epic_id,
            provider,
            session
                .as_ref()
                .and_then(|session| session.model.as_deref()),
            existing_session,
            true,
        )
    }

    /// [`Store::manager_v2_resource_gate`] for a new launch whose origin
    /// (#1309) is that of `subject`: its pre-allocated session id and the
    /// parent that spawns it.
    fn manager_v2_resource_gate_for_launch(
        &self,
        config: &HarnessManagerConfigV1,
        epic_id: Option<Uuid>,
        provider: SessionProvider,
        model: Option<&str>,
        existing_session: Option<Uuid>,
        subject: &[Uuid],
    ) -> Result<()> {
        let own = self
            .manager_policy_for_config(config)?
            .filter(|grant| !grant.revoked);
        self.manager_v2_resource_gate_with(
            config,
            own.as_ref().map(|grant| &grant.policy),
            epic_id,
            provider,
            model,
            existing_session,
            true,
            subject,
        )
    }

    /// `enforce_concurrency=false` is for background helper calls (#940): they
    /// neither occupy nor are refused by the lead concurrency/provider-count
    /// caps, but the operator pause, spend and provider usage-limit checks
    /// still apply so a pause or spend cap stops helper spend too.
    ///
    /// #1274: the caps are the acting principal's own policy (the project
    /// manager's row, an area node's grant, or a portfolio seat's granted
    /// project policy) and every policy above it: each portfolio node covering
    /// the project, plus the project manager above an area node.
    pub(crate) fn manager_v2_resource_gate_scoped(
        &self,
        config: &HarnessManagerConfigV1,
        epic_id: Option<Uuid>,
        provider: SessionProvider,
        model: Option<&str>,
        existing_session: Option<Uuid>,
        enforce_concurrency: bool,
    ) -> Result<()> {
        self.manager_v2_resource_gate_scoped_in(
            config,
            epic_id,
            provider,
            model,
            existing_session,
            enforce_concurrency,
            None,
        )
    }

    /// [`Store::manager_v2_resource_gate_scoped`] over `config`'s cohort when
    /// the caller already read it in this transaction with no write since
    /// (#6543): the own policy check charges that cohort instead of reading
    /// it again, which is one full historical cohort read per model admission
    /// under the Store lock.
    fn manager_v2_resource_gate_scoped_in(
        &self,
        config: &HarnessManagerConfigV1,
        epic_id: Option<Uuid>,
        provider: SessionProvider,
        model: Option<&str>,
        existing_session: Option<Uuid>,
        enforce_concurrency: bool,
        own_cohort: Option<&[ManagerCohortMemberV2]>,
    ) -> Result<()> {
        let own = self
            .manager_policy_for_config(config)?
            .filter(|grant| !grant.revoked);
        self.manager_v2_resource_gate_with_in(
            config,
            own.as_ref().map(|grant| &grant.policy),
            epic_id,
            provider,
            model,
            existing_session,
            enforce_concurrency,
            existing_session.as_slice(),
            own_cohort,
        )
    }

    /// [`Store::manager_v2_resource_gate_scoped`] with the acting principal's
    /// already-resolved policy (`None` when it has no live policy).
    ///
    /// #1309, plan §2.3(d): each policy counts only the live sessions and
    /// spend charged to its principal (see `charge`), and a launch whose
    /// `subject` another node's lineage originated is not charged to it.
    #[allow(clippy::too_many_arguments)] // One gate; the arguments are its inputs.
    pub(crate) fn manager_v2_resource_gate_with(
        &self,
        config: &HarnessManagerConfigV1,
        own: Option<&ManagerPolicyV2>,
        epic_id: Option<Uuid>,
        provider: SessionProvider,
        model: Option<&str>,
        existing_session: Option<Uuid>,
        enforce_concurrency: bool,
        subject: &[Uuid],
    ) -> Result<()> {
        self.manager_v2_resource_gate_with_in(
            config,
            own,
            epic_id,
            provider,
            model,
            existing_session,
            enforce_concurrency,
            subject,
            None,
        )
    }

    /// [`Store::manager_v2_resource_gate_with`] over `config`'s cohort when the
    /// caller already read it in this transaction with no write since
    /// (#6543). Only the own policy check reads `config`'s cohort; the root
    /// and ancestor checks charge other ledgers and read their own.
    #[allow(clippy::too_many_arguments)] // One gate; the arguments are its inputs.
    fn manager_v2_resource_gate_with_in(
        &self,
        config: &HarnessManagerConfigV1,
        own: Option<&ManagerPolicyV2>,
        epic_id: Option<Uuid>,
        provider: SessionProvider,
        model: Option<&str>,
        existing_session: Option<Uuid>,
        enforce_concurrency: bool,
        subject: &[Uuid],
        own_cohort: Option<&[ManagerCohortMemberV2]>,
    ) -> Result<()> {
        let chain = self.portfolio_chain_heads(config.project_id)?;
        let position = chain.iter().position(|head| {
            config.manager_session_id == head.seat_root && config.row_version == head.epoch
        });
        let epics = if chain.is_empty() {
            Vec::new()
        } else {
            self.global_project_epics(config.project_id)?
        };
        let manager_charge = || -> Result<charge::ChargeScope> {
            if chain.is_empty() {
                Ok(charge::ChargeScope::plain())
            } else {
                self.manager_v2_manager_charge()
            }
        };
        // #1048: the spend refusals name the node whose cap refused, so the
        // Budget panel can point at the row. The project row is fetched once
        // here for both the classification below and the root check.
        let root = if position.is_none() {
            self.get_harness_manager(config.project_id)?
        } else {
            None
        };
        let check = |config: &HarnessManagerConfigV1,
                     policy: &ManagerPolicyV2,
                     charge: &charge::ChargeScope,
                     node: (BudgetNodeKindV1, Uuid),
                     cohort: Option<&[ManagerCohortMemberV2]>| {
            self.manager_v2_policy_limits(
                config,
                policy,
                charge,
                node,
                epic_id,
                provider,
                existing_session,
                enforce_concurrency,
                subject,
                cohort,
            )
        };
        let mut enforced = false;
        if let Some(policy) = own {
            let charge = match position {
                Some(index) => {
                    self.manager_v2_node_charge(config.project_id, &chain, index, &epics)?
                }
                None => manager_charge()?,
            };
            let node = match position {
                // Classified like `own_creation_raise`, so the panel agrees.
                Some(index) => (BudgetNodeKindV1::Portfolio, chain[index].node_id),
                None if root
                    .as_ref()
                    .is_some_and(|root| root.manager_session_id == config.manager_session_id) =>
                {
                    (BudgetNodeKindV1::Project, config.project_id)
                }
                None => (BudgetNodeKindV1::Delegate, config.manager_session_id),
            };
            check(config, policy, &charge, node, own_cohort)?;
            enforced = true;
        }
        // An area node sits below its project's manager: that policy and its
        // cohort count are an ancestor's caps too.
        if position.is_none()
            && let Some(root) = self.get_harness_manager(config.project_id)?
            && root.manager_session_id != config.manager_session_id
            && let Some(grant) = self
                .get_harness_manager_policy(config.project_id)?
                .filter(|grant| !grant.revoked)
        {
            check(
                &root,
                &grant.policy,
                &manager_charge()?,
                (BudgetNodeKindV1::Project, config.project_id),
                None,
            )?;
            enforced = true;
        }
        let ancestors = position.unwrap_or(chain.len());
        for (index, head) in chain[..ancestors].iter().enumerate() {
            check(
                &portfolio_coverage_config(config.project_id, head, &epics),
                &head.record.grant.project_policy,
                &self.manager_v2_node_charge(config.project_id, &chain, index, &epics)?,
                (BudgetNodeKindV1::Portfolio, head.node_id),
                None,
            )?;
            enforced = true;
        }
        if enforced {
            let account = match existing_session {
                Some(session) => self.session_rate_limit_account(provider, session)?,
                None => None,
            };
            self.manager_v2_provider_usage_gate_for_account(provider, account, model, Utc::now())?;
        }
        Ok(())
    }

    /// One policy's pause, concurrency, provider-count and spend caps over the
    /// usage `charge` pays for in the cohort `config` accounts for. A launch
    /// whose `subject` carries an origin `charge` does not pay for is not
    /// counted here (#1309); the pause still holds it.
    #[allow(clippy::too_many_arguments)] // One check; the arguments are its inputs.
    fn manager_v2_policy_limits(
        &self,
        config: &HarnessManagerConfigV1,
        policy: &ManagerPolicyV2,
        charge: &charge::ChargeScope,
        node: (BudgetNodeKindV1, Uuid),
        epic_id: Option<Uuid>,
        provider: SessionProvider,
        existing_session: Option<Uuid>,
        enforce_concurrency: bool,
        subject: &[Uuid],
        cohort: Option<&[ManagerCohortMemberV2]>,
    ) -> Result<()> {
        if policy.paused || epic_id.is_some_and(|e| policy.paused_epic_ids.contains(&e)) {
            return Err(refused("manager_v2_policy_paused"));
        }
        if charge.is_plain() {
            return self.manager_v2_plain_policy_limits(
                config,
                policy,
                node,
                provider,
                existing_session,
                enforce_concurrency,
                cohort,
            );
        }
        if self.manager_v2_charge_excludes(config.project_id, charge, subject)? {
            return Ok(());
        }
        let usage =
            self.manager_v2_charged_usage(config, charge, provider, existing_session, cohort)?;
        Self::manager_v2_check_usage(
            policy,
            node,
            provider,
            // #235: a call of this principal's own seat lineage holds no slot.
            enforce_concurrency && !usage.existing_holds_seat,
            usage.active,
            usage.provider_active,
            &|| {
                let (known, unknown) =
                    self.manager_v2_charged_spend(config, charge, &usage.ledgers)?;
                Ok(spend_observation(known, unknown))
            },
            &|| {
                seat::concurrency_refusal(
                    usage.active,
                    policy.max_active_sessions,
                    usage.counted.iter().copied(),
                    usage.seat_active.iter().copied(),
                )
            },
        )
    }

    /// The unattributed caps: no portfolio node exists to attribute against.
    fn manager_v2_plain_policy_limits(
        &self,
        config: &HarnessManagerConfigV1,
        policy: &ManagerPolicyV2,
        node: (BudgetNodeKindV1, Uuid),
        provider: SessionProvider,
        existing_session: Option<Uuid>,
        enforce_concurrency: bool,
        cohort: Option<&[ManagerCohortMemberV2]>,
    ) -> Result<()> {
        let read;
        let cohort = match cohort {
            Some(cohort) => cohort,
            None => {
                read = self.manager_v2_cohort(config)?;
                &read
            }
        };
        let split = &self.manager_v2_plain_usage(config, cohort)?;
        let (active, provider_active, replaced) = rsi_common::provider_resources::resource_counts(
            &split.counted,
            provider,
            existing_session,
        );
        // #235: a call of this manager's own seat lineage holds no worker
        // slot, so the concurrency caps never refuse it.
        let enforce_concurrency = enforce_concurrency && !split.holds_seat(existing_session);
        // A continuation replaces one live slot rather than consuming two.
        // Under the spawn guard this is only an admission estimate, never a
        // license to bypass the ordinary interruption/custody checks.
        // The counted map already applies the live-status and unreleased-call
        // predicates; credit that same snapshot, as the ancestor path does.
        Self::manager_v2_check_usage(
            policy,
            node,
            provider,
            enforce_concurrency,
            active,
            provider_active,
            &|| {
                let (known, unknown) = self.manager_v2_historical_spend(config)?;
                Ok(spend_observation(known, unknown))
            },
            &|| {
                seat::concurrency_refusal(
                    active,
                    policy.max_active_sessions,
                    split
                        .counted
                        .keys()
                        .copied()
                        .filter(|id| Some(*id) != replaced),
                    split.seat_active.keys().copied(),
                )
            },
        )
    }

    /// `capacity_refusal` builds the `manager_v2_concurrency_capacity`
    /// refusal, naming the sessions that filled the cap (#235).
    ///
    /// `spend` reads the charged spend as `(known_spend_usd,
    /// unknown_spend_observations)`. It runs only under a spend cap and after
    /// the concurrency caps passed (#6581): the scoped spend walk re-derives
    /// the whole ledger history, ~100-130 ms per call on the live hub under the
    /// Store lock, and without a cap its result decides nothing.
    #[allow(clippy::too_many_arguments)] // One check; the arguments are its inputs.
    fn manager_v2_check_usage(
        policy: &ManagerPolicyV2,
        node: (BudgetNodeKindV1, Uuid),
        provider: SessionProvider,
        enforce_concurrency: bool,
        active: u64,
        provider_active: u64,
        spend: &dyn Fn() -> Result<(Option<f64>, u64)>,
        capacity_refusal: &dyn Fn() -> crate::error::DaemonError,
    ) -> Result<()> {
        if enforce_concurrency && active >= u64::from(policy.max_active_sessions) {
            return Err(capacity_refusal());
        }
        if enforce_concurrency
            && policy
                .provider_limits
                .iter()
                .any(|p| p.provider == provider && provider_active >= u64::from(p.max_active))
        {
            return Err(refused("manager_v2_provider_capacity"));
        }
        if let Some(cap) = policy.max_spend_usd {
            let (known_spend_usd, unknown_spend_observations) = spend()?;
            if unknown_spend_observations != 0 || known_spend_usd.is_none() {
                // #1048: name the node whose cap refused (its Budget row) and
                // how much of its spend is unknown; `delegate:<session>`
                // follows `own_creation_raise`, and the code stays the stable
                // prefix (#235).
                return Err(refused(&format!(
                    "manager_v2_spend_unknown: node={}:{} unknown_observations={unknown_spend_observations}",
                    node.0.as_str(),
                    node.1
                )));
            }
            if known_spend_usd.is_none_or(|spent| spent >= cap) {
                return Err(refused("manager_v2_spend_exhausted"));
            }
        }
        Ok(())
    }

    pub fn manager_v2_provider_usage_gate(
        &self,
        provider: SessionProvider,
        model: Option<&str>,
    ) -> Result<()> {
        self.manager_v2_provider_usage_gate_for_account(provider, None, model, Utc::now())
    }

    fn manager_v2_provider_usage_gate_for_account(
        &self,
        provider: SessionProvider,
        account: Option<Uuid>,
        model: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<()> {
        if let Some(hold) =
            self.provider_usage_window_hold_for_model(provider, account, model, now)?
        {
            return Err(refused(&format!(
                "{}: {}",
                crate::provider_exhaustion::PROVIDER_USAGE_WINDOW_REFUSAL_CODE,
                hold.describe(provider)
            )));
        }
        if provider == SessionProvider::Claude
            && let Some(hold) = self.claude_model_failure_hold(account, model, now)?
        {
            return Err(refused(&format!(
                "{}: {} (recheck at {})",
                crate::provider_exhaustion::PROVIDER_USAGE_WINDOW_REFUSAL_CODE,
                hold.provider_text,
                hold.until
            )));
        }
        Ok(())
    }

    /// When the provider's exhausted plan window(s) reset, if any window of
    /// `provider` is at full utilization and has not reset by `now` (#3066).
    /// This is the one predicate behind the launch/continuation gate
    /// (`manager_v2_provider_usage_limit`) and the deadline a wake or node
    /// launch refused by it is held to. The latest reset wins (every
    /// exhausted window must clear); a window with no reset time holds for
    /// `RESET_LESS_WINDOW_HOLD` from its observation (#6881).
    pub fn provider_usage_window_hold_until(
        &self,
        provider: SessionProvider,
        now: DateTime<Utc>,
    ) -> Result<Option<DateTime<Utc>>> {
        Ok(self
            .provider_usage_window_hold(provider, now)?
            .map(|hold| hold.until))
    }

    /// The exhausted window that decides [`Self::provider_usage_window_hold_until`]
    /// (the one with the latest reset), with where its record came from so a
    /// refusal can tell a stale record from a real limit (#4023). Windows
    /// recorded before the provider's last account change are already excluded
    /// by the snapshot read (`provider_rate_limits.invalidated_at.*`).
    pub fn provider_usage_window_hold(
        &self,
        provider: SessionProvider,
        now: DateTime<Utc>,
    ) -> Result<Option<ProviderUsageWindowHold>> {
        self.provider_usage_window_hold_for_model(provider, None, None, now)
    }

    pub fn provider_usage_window_hold_for_model(
        &self,
        provider: SessionProvider,
        account: Option<Uuid>,
        model: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<Option<ProviderUsageWindowHold>> {
        use super::row_mappers::{session_provider_to_str, str_to_session_provider};
        let mut hold = crate::provider_exhaustion::persistence::provider_usage_window_hold(
            &self.conn,
            provider,
            session_provider_to_str(provider),
            account,
            model,
            str_to_session_provider,
            now,
        )?;
        if let Some(hold) = &mut hold {
            hold.account_identity_recorded =
                self.provider_rate_limit_account_recorded(provider, account)?;
        }
        Ok(hold)
    }

    /// #1274: the caps of every portfolio node covering `project`, for a
    /// launch no project-manager cohort accounts for (a project without a
    /// manager, or an Epic outside its selection). `session` is the launching
    /// session when it exists; otherwise `parent` is the new child's parent.
    /// A session outside every live Epic of the project is not charged.
    fn manager_v2_portfolio_gate(
        &self,
        project: Uuid,
        session: Option<Uuid>,
        parent: Option<Uuid>,
        provider: SessionProvider,
        model: Option<&str>,
        enforce_concurrency: bool,
    ) -> Result<()> {
        let heads = self.portfolio_chain_heads(project)?;
        if heads.is_empty() {
            return Ok(());
        }
        let epics = self.global_project_epics(project)?;
        let subject: Vec<Uuid> = session.into_iter().chain(parent).collect();
        let mut enforced = false;
        for (index, head) in heads.iter().enumerate() {
            let config = portfolio_coverage_config(project, head, &epics);
            let epic = if let Some(id) = session {
                let cohort = self.manager_v2_cohort(&config)?;
                if let Some(member) = cohort.iter().find(|m| m.session.id == id) {
                    Some(member.epic_id)
                } else if let Some((_, epic)) = self
                    .manager_v2_resource_reservations(&config, &cohort)?
                    .get(&id)
                {
                    Some(*epic)
                } else {
                    None
                }
            } else {
                None
            };
            let epic = match epic {
                Some(epic) => epic,
                None => match parent {
                    Some(parent) => {
                        let Some(epic) =
                            self.manager_v2_live_epic_above(parent, project, &epics)?
                        else {
                            continue;
                        };
                        Some(epic)
                    }
                    None => continue,
                },
            };
            self.manager_v2_policy_limits(
                &config,
                &head.record.grant.project_policy,
                &self.manager_v2_node_charge(project, &heads, index, &epics)?,
                (BudgetNodeKindV1::Portfolio, head.node_id),
                epic,
                provider,
                session,
                enforce_concurrency,
                &subject,
                None,
            )?;
            enforced = true;
        }
        if enforced {
            let account = match session {
                Some(session) => self.session_rate_limit_account(provider, session)?,
                None => None,
            };
            self.manager_v2_provider_usage_gate_for_account(provider, account, model, Utc::now())?;
        }
        Ok(())
    }

    /// #1314: a delegated appointment's launch (a PM or a portfolio seat)
    /// is a session its grantor node creates in `project`, so it passes the
    /// gates of that node's own `create_session`: the node's granted project
    /// policy and every ancestor's pause, concurrency, provider, spend and
    /// usage-window caps ([`Store::manager_v2_resource_gate_with`]), and the
    /// lifetime creation allowance of the node and each ancestor (#1301;
    /// `counted` when the appointment is already charged). A grantor that is
    /// no longer active under `epoch` is `global_manager_not_seat`. Returns
    /// the node's ledger config, which records the launch reservation.
    pub(crate) fn manager_v2_appointment_resource_gate(
        &self,
        node: Uuid,
        epoch: i64,
        project: Uuid,
        provider: SessionProvider,
        model: Option<&str>,
        existing_session: Option<Uuid>,
        counted: bool,
    ) -> Result<HarnessManagerConfigV1> {
        let head = self
            .portfolio_chain_heads(project)?
            .into_iter()
            .find(|head| head.node_id == node)
            .ok_or_else(|| refused(rsi_common::global_manager::GLOBAL_MANAGER_NOT_SEAT))?;
        if head.epoch != epoch {
            return Err(refused(
                rsi_common::portfolio_delegation::MANAGER_APPOINTMENT_EPOCH_STALE_DETAIL,
            ));
        }
        let config =
            portfolio_coverage_config(project, &head, &self.global_project_epics(project)?);
        self.manager_v2_resource_gate_with(
            &config,
            Some(&head.record.grant.project_policy),
            None,
            provider,
            model,
            existing_session,
            true,
            existing_session.as_slice(),
        )?;
        self.manager_ancestor_creation_allowance(&config, false, 1, i64::from(counted))?;
        Ok(config)
    }

    /// The nearest Epic of `epics` at or above `start` in `project`.
    fn manager_v2_live_epic_above(
        &self,
        start: Uuid,
        project: Uuid,
        epics: &[Uuid],
    ) -> Result<Option<Uuid>> {
        let mut cursor = Some(start);
        let mut seen = HashSet::new();
        for _ in 0..64 {
            let Some(id) = cursor else {
                return Ok(None);
            };
            if !seen.insert(id) {
                return Err(refused("manager_v2_cohort_cycle"));
            }
            let Some(row) = self.get_session(id)? else {
                return Ok(None);
            };
            if row.project_id != Some(project) {
                return Ok(None);
            }
            if row.session_kind == SessionKind::Epic && epics.contains(&id) {
                return Ok(Some(id));
            }
            cursor = row.parent_id;
        }
        Err(refused("manager_v2_cohort_subdivision_required"))
    }

    #[cfg(test)]
    pub(crate) fn manager_v2_resource_gate_for_session(
        &self,
        session_id: Uuid,
        provider: SessionProvider,
    ) -> Result<()> {
        self.manager_v2_resource_gate_for_session_scoped(session_id, provider, true)
    }

    pub(crate) fn manager_v2_resource_gate_for_session_scoped(
        &self,
        session_id: Uuid,
        provider: SessionProvider,
        enforce_concurrency: bool,
    ) -> Result<()> {
        let Some(session) = self.get_session(session_id)? else {
            return Ok(());
        };
        let Some(project) = session.project_id else {
            return Ok(());
        };
        let model = session.model.as_deref();
        let portfolio = || {
            self.manager_v2_portfolio_gate(
                project,
                Some(session_id),
                session.parent_id,
                provider,
                model,
                enforce_concurrency,
            )
        };
        let Some(config) = self.get_harness_manager(project)? else {
            return portfolio();
        };
        if self
            .get_harness_manager_policy(project)?
            .is_none_or(|g| g.revoked)
            && self.portfolio_chain_heads(project)?.is_empty()
        {
            return Ok(());
        }
        let cohort = self.manager_v2_cohort(&config)?;
        // #6543: nothing below writes before the own policy check, so it
        // charges this cohort rather than reading it a second time.
        if let Some(member) = cohort.iter().find(|m| m.session.id == session_id) {
            self.manager_v2_resource_gate_scoped_in(
                &config,
                member.epic_id,
                provider,
                model,
                Some(session_id),
                enforce_concurrency,
                Some(&cohort),
            )?;
        } else if let Some((_, epic)) = self
            .manager_v2_resource_reservations(&config, &cohort)?
            .get(&session_id)
        {
            self.manager_v2_resource_gate_scoped_in(
                &config,
                *epic,
                provider,
                model,
                Some(session_id),
                enforce_concurrency,
                Some(&cohort),
            )?;
        } else if let Some(parent) = session.parent_id
            && let Some((_, epic)) = self.manager_v2_launch_parent_scope(
                parent,
                session.project_id,
                session.session_kind,
            )?
        {
            self.manager_v2_resource_gate_scoped(
                &config,
                epic,
                provider,
                model,
                Some(session_id),
                enforce_concurrency,
            )?;
        } else {
            // Outside the manager's selection the portfolio still covers it.
            portfolio()?;
        }
        Ok(())
    }

    /// New ordinary child sessions do not have a persisted row at admission.
    /// Their validated parent gives the cohort scope under the launch guard.
    pub fn manager_v2_resource_gate_for_parent(
        &self,
        parent: Uuid,
        provider: SessionProvider,
        model: Option<&str>,
    ) -> Result<()> {
        let Some(mut current) = self.get_session(parent)? else {
            return Ok(());
        };
        let Some(project) = current.project_id else {
            return Ok(());
        };
        let Some(config) = self.get_harness_manager(project)? else {
            return self.manager_v2_portfolio_gate(
                project,
                None,
                Some(parent),
                provider,
                model,
                true,
            );
        };
        let mut seen = HashSet::new();
        for _ in 0..64 {
            if !seen.insert(current.id) {
                return Err(refused("manager_v2_cohort_cycle"));
            }
            if current.session_kind == SessionKind::Epic && config.epic_ids.contains(&current.id) {
                return self.manager_v2_resource_gate_for_launch(
                    &config,
                    Some(current.id),
                    provider,
                    model,
                    None,
                    &[parent],
                );
            }
            let Some(parent_id) = current.parent_id else {
                return self.manager_v2_portfolio_gate(
                    project,
                    None,
                    Some(parent),
                    provider,
                    model,
                    true,
                );
            };
            current = self
                .get_session(parent_id)?
                .ok_or_else(|| refused("manager_v2_illegal_parent"))?;
            if current.project_id != Some(project) {
                return Err(refused("manager_v2_cohort_project_mismatch"));
            }
        }
        Err(refused("manager_v2_cohort_subdivision_required"))
    }
}

/// #1274: the accounting config of one portfolio node in `project`. Its
/// coverage is the whole project, so its cohort is every live Epic's work
/// plus the node's own ledger (seat root, authority epoch).
pub fn portfolio_coverage_config(
    project: Uuid,
    head: &super::harness_manager_v2::PortfolioHead,
    epics: &[Uuid],
) -> HarnessManagerConfigV1 {
    HarnessManagerConfigV1 {
        project_id: project,
        manager_session_id: head.seat_root,
        current_session_id: None,
        epic_ids: epics.to_vec(),
        scope_mode: rsi_common::harness_manager::HarnessManagerScopeModeV1::Project,
        selected_epic_ids: Some(epics.to_vec()),
        group_ids: Vec::new(),
        row_version: head.epoch,
        updated_at: head.record.grant.updated_at,
    }
}

#[cfg(any(test, feature = "test-seam"))]
pub mod tests;
