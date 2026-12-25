//! Reservation provenance for new agent UUIDs before Session publication.
//! These witnesses remain internal and confer no spawn or baton authority.

use super::*;
use crate::model_control::ModelAdmissionRequest;
use crate::store::agent_coordination::AgentSpawnRequestRecord;
use crate::store::successor_reservations::AgentSuccessorReservation;
use rsi_common::agent_coordination::{AgentSpawnStateV1, AgentSuccessorStateV1};
use rsi_common::daemon_handoff::CoordinatorSeatV1;
use rsi_common::model_control::ModelInvocationPurpose;
use rsi_common::satellite_manager_policy::NO_LAUNCH_CHOICES_HINT;

#[derive(Clone)]
pub(super) enum LaunchReservation {
    Child(AgentSpawnRequestRecord),
    Successor(AgentSuccessorReservation),
    ManagerSuccessor(super::super::manager_successions::ManagerSuccessionClaim),
    /// #1314: a delegated appointment's reserved seat.
    Appointment,
}

impl Store {
    pub fn manager_v2_root_successor_origin(
        &self,
        claim: &super::super::manager_successions::ManagerSuccessionClaim,
    ) -> Result<ManagerResourceLaunchOrigin> {
        let root = self.manager_succession_effect_gate_on(claim)?;
        Ok(ManagerResourceLaunchOrigin {
            session_id: root.candidate_session_id,
            parent_id: None,
            project_id: Some(root.project_id),
            kind: SessionKind::Standard,
            scope: Some((root.manager_session_id, root.scope_version)),
            policy_required: true,
            reservation: Some(LaunchReservation::ManagerSuccessor(claim.clone())),
        })
    }

    /// #1314: the launch origin of a delegated appointment's reserved seat
    /// (`AgentManagerAppointChild`, `AgentGlobalAppointManager`). The seat
    /// is a root session, so no parent scope accounts for it: Model Control
    /// admission gates it as its grantor's creation and records the
    /// reservation in the grantor's ledger.
    pub fn manager_v2_appointment_origin(
        &self,
        session_id: Uuid,
        project_id: Option<Uuid>,
    ) -> Result<ManagerResourceLaunchOrigin> {
        let origin = ManagerResourceLaunchOrigin {
            session_id,
            parent_id: None,
            project_id,
            kind: SessionKind::Standard,
            scope: None,
            policy_required: false,
            reservation: Some(LaunchReservation::Appointment),
        };
        origin.validate_reservation(self, None)?;
        Ok(origin)
    }

    pub fn manager_v2_bind_child_origin(
        &self,
        mut origin: ManagerResourceLaunchOrigin,
        request_id: Uuid,
        owner: Uuid,
    ) -> Result<ManagerResourceLaunchOrigin> {
        let record = self
            .get_agent_spawn_request(request_id)?
            .ok_or_else(|| refused("manager_v2_spawn_reservation_missing"))?;
        if record.owner_session_id != owner {
            return Err(refused("manager_v2_spawn_owner_changed"));
        }
        origin.reservation = Some(LaunchReservation::Child(record));
        origin.validate_reservation(self, None)?;
        Ok(origin)
    }

    pub fn manager_v2_bind_successor_origin(
        &self,
        mut origin: ManagerResourceLaunchOrigin,
        reservation: &AgentSuccessorReservation,
    ) -> Result<ManagerResourceLaunchOrigin> {
        origin.reservation = Some(LaunchReservation::Successor(reservation.clone()));
        origin.validate_reservation(self, None)?;
        Ok(origin)
    }
}

impl ManagerResourceLaunchOrigin {
    pub(crate) fn manager_succession_claim(
        &self,
    ) -> Option<&super::super::manager_successions::ManagerSuccessionClaim> {
        match &self.reservation {
            Some(LaunchReservation::ManagerSuccessor(claim)) => Some(claim),
            _ => None,
        }
    }

    pub(crate) fn is_appointment(&self) -> bool {
        matches!(self.reservation, Some(LaunchReservation::Appointment))
    }

    pub(super) fn validate_reservation(
        &self,
        store: &Store,
        admission: Option<(&ModelAdmissionRequest, SessionProvider)>,
    ) -> Result<()> {
        match &self.reservation {
            Some(LaunchReservation::ManagerSuccessor(claim)) => {
                let root = store.manager_succession_effect_gate_on(claim)?;
                if root.candidate_session_id != self.session_id
                    || Some(root.project_id) != self.project_id
                    || self.parent_id.is_some()
                {
                    return Err(refused("manager_succession_invocation_changed"));
                }
                if let Some((request, provider)) = admission {
                    if request.owner.session_id != Some(root.candidate_session_id)
                        || request.owner.project_id != Some(root.project_id)
                        || request.purpose != ModelInvocationPurpose::SessionRotateChild
                        || request.trigger != "manager_self_succession"
                        || request.model.as_deref() != Some(root.frozen.launch.model.as_str())
                        || request.effort != root.frozen.launch.effort
                        || provider != root.frozen.launch.provider
                        || request.parent_invocation_id != root.frozen.predecessor_invocation_id
                        || request.retry_of_invocation_id.is_some()
                        || request.dedup_key.as_deref()
                            != Some(root.invocation_dedup_key().as_str())
                        || request.request_fingerprint.as_deref()
                            != Some(root.invocation_fingerprint()?.as_str())
                    {
                        return Err(refused("manager_succession_invocation_changed"));
                    }
                }
            }
            Some(LaunchReservation::Appointment) => {
                let appointment = store.launched_appointment_for_session(self.session_id)?;
                // Hub #3315: a portfolio seat runs in the home project; its
                // admission and charges stay on `launch_project_id`.
                let home_seat = appointment.portfolio_target
                    && self.project_id == Some(rsi_common::types::Project::HOME_ID);
                if (Some(appointment.launch_project_id) != self.project_id && !home_seat)
                    || self.parent_id.is_some()
                    || self.kind != SessionKind::Standard
                {
                    return Err(refused("manager_appointment_launch_changed"));
                }
                if let Some((request, _)) = admission {
                    let key = format!("global.appoint:{}", self.session_id);
                    if request.purpose != ModelInvocationPurpose::SessionLaunchFresh
                        || request.dedup_key.as_deref() != Some(key.as_str())
                    {
                        return Err(refused("manager_appointment_launch_changed"));
                    }
                }
            }
            None => {
                if admission.is_some_and(|(request, _)| {
                    matches!(
                        request.purpose,
                        ModelInvocationPurpose::AgentSpawnChild
                            | ModelInvocationPurpose::AgentReserveSuccessor
                    )
                }) {
                    return Err(refused("manager_v2_launch_reservation_required"));
                }
            }
            Some(LaunchReservation::Child(expected)) => {
                let current = store
                    .get_agent_spawn_request(expected.spawn_request_id)?
                    .ok_or_else(|| refused("manager_v2_spawn_reservation_missing"))?;
                let owner = store
                    .get_session(expected.owner_session_id)?
                    .ok_or_else(|| refused("manager_v2_spawn_owner_missing"))?;
                let epic = store
                    .get_session(expected.epic_id)?
                    .ok_or_else(|| refused("manager_v2_launch_parent_missing"))?;
                if &current != expected
                    || current.state != AgentSpawnStateV1::Launching
                    || current.child_session_id != self.session_id
                    || Some(current.epic_id) != self.parent_id
                    || current.kind != self.kind
                    || current.request.kind != self.kind
                    || epic.session_kind != SessionKind::Epic
                    || epic.lead_session_id != Some(owner.id)
                    || owner.parent_id != Some(epic.id)
                    || owner.project_id != self.project_id
                    || epic.project_id != self.project_id
                    || !rsi_common::is_leaf_kind(owner.session_kind)
                    || matches!(
                        owner.status,
                        SessionStatus::Archived | SessionStatus::Deleted
                    )
                {
                    return Err(refused("manager_v2_spawn_reservation_changed"));
                }
                if let Some((request, provider)) = admission {
                    if request.purpose != ModelInvocationPurpose::AgentSpawnChild
                        || request.dedup_key.as_deref()
                            != Some(
                                format!("agent.spawn_child:{}", current.spawn_request_id).as_str(),
                            )
                        || request.request_fingerprint.as_deref()
                            != Some(current.request_fingerprint.as_str())
                        || provider != current.request.provider.unwrap_or(owner.provider)
                    {
                        return Err(refused("manager_v2_spawn_launch_changed"));
                    }
                }
            }
            Some(LaunchReservation::Successor(expected)) => {
                let current = store
                    .get_agent_successor(expected.reservation_id)?
                    .ok_or_else(|| refused("manager_v2_successor_reservation_missing"))?;
                let frozen = current.inherited_launch()?;
                let predecessor = store
                    .get_session(current.predecessor_session_id)?
                    .ok_or_else(|| refused("manager_v2_successor_predecessor_missing"))?;
                let authority: bool = store.conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM sessions e JOIN epic_lead_generations g ON g.epic_id=e.id
                     WHERE e.id=?1 AND e.session_kind='Epic' AND e.lead_session_id=?2 AND g.generation=?3)",
                    params![current.epic_id.to_string(), current.predecessor_session_id.to_string(),
                        i64::try_from(current.expected_lead_generation).unwrap_or(-1)], |row| row.get(0),
                )?;
                if &current != expected
                    || !matches!(
                        current.state,
                        AgentSuccessorStateV1::Launching | AgentSuccessorStateV1::Uncertain
                    )
                    || current.candidate_session_id != self.session_id
                    || Some(current.epic_id) != self.parent_id
                    || current.candidate_kind != self.kind
                    || frozen.project_id != self.project_id
                    || current.model_invocation_id.is_none()
                    || current.launch_attempt_id.is_none()
                    || predecessor.project_id != self.project_id
                    || predecessor.parent_id != self.parent_id
                    || current.expected_lead_session_id != predecessor.id
                    || !authority
                {
                    return Err(refused("manager_v2_successor_reservation_changed"));
                }
                if let Some((request, provider)) = admission {
                    let key = format!(
                        "agent:reserve:successor:{}:{}",
                        current.reservation_id,
                        current.model_invocation_id.expect("checked above")
                    );
                    if request.purpose != ModelInvocationPurpose::AgentReserveSuccessor
                        || request.dedup_key.as_deref() != Some(key.as_str())
                        || request.request_fingerprint.as_deref()
                            != Some(current.request_fingerprint.as_str())
                        || provider != frozen.provider()?
                    {
                        return Err(refused("manager_v2_successor_launch_changed"));
                    }
                }
            }
        }
        Ok(())
    }
}

/// Preserve provider-default None. Known model ladders and each provider's
/// supported effort vocabulary are checked without rewriting the requested tuple.
/// A Claude effort is judged by the CLI's live ladder the daemon installed
/// (#289), exactly as a launch judges it (#2768).
pub(crate) fn validate_root_choice(
    choice: &rsi_common::harness_manager_v2::ManagerLaunchChoiceV2,
) -> Result<()> {
    validate_root_choice_with(
        choice,
        crate::store_support::provider_defaults::live_claude_effort_ladder,
    )
}

/// Validate with an injected live ladder (also used by the store fixtures).
pub(super) fn validate_root_choice_with(
    choice: &rsi_common::harness_manager_v2::ManagerLaunchChoiceV2,
    claude_ladder: impl Fn(&str) -> Option<Vec<String>>,
) -> Result<()> {
    rsi_common::launch_choice::validate_root_choice_with(choice, claude_ladder).map_err(refused)
}

impl Store {
    /// #4059: a policy's `succession_launch` must pass the same launch-choice
    /// check a voluntary succession does (model shape, the provider's effort
    /// ladder). A policy without one passes.
    pub fn validate_succession_launch(&self, policy: &ManagerPolicyV2) -> Result<()> {
        match &policy.succession_launch {
            Some(choice) => validate_root_choice(choice),
            None => Ok(()),
        }
    }

    /// #4058, #4059, #4101: whether the daemon may still launch a cap-rotation
    /// successor on the live seat policy's `succession_launch`: it passes
    /// [`Self::validate_succession_launch`] and is within the seat's launches
    /// now (its own `allowed_launches` narrowed live by every ancestor node,
    /// the same gate a launch is judged by). An error names the refusal; the
    /// caller may try copying the predecessor, but must check that final
    /// tuple with `check_manager_succession_launch`. `Ok(None)` means no
    /// launch is configured.
    pub fn admitted_succession_launch(
        &self,
        project: Option<Uuid>,
        predecessor: Uuid,
        seat: &CoordinatorSeatV1,
    ) -> Result<Option<rsi_common::harness_manager_v2::ManagerLaunchChoiceV2>> {
        let (config, policy) = self.cap_succession_policy(project, predecessor, seat)?;
        let Some(choice) = &policy.succession_launch else {
            return Ok(None);
        };
        self.validate_succession_launch(&policy)?;
        self.cap_succession_launch_gate(&config, &policy, seat, choice)?;
        Ok(Some(choice.clone()))
    }

    /// #4073: fence the complete cap successor tuple against the seat's live
    /// policy and every ancestor, including when it copies the predecessor.
    pub fn check_manager_succession_launch(
        &self,
        project: Option<Uuid>,
        predecessor: Uuid,
        seat: &CoordinatorSeatV1,
        choice: &rsi_common::harness_manager_v2::ManagerLaunchChoiceV2,
    ) -> Result<()> {
        let (config, policy) = self.cap_succession_policy(project, predecessor, seat)?;
        validate_root_choice(choice)?;
        self.cap_succession_launch_gate(&config, &policy, seat, choice)
    }

    /// #4509: the cap successor tuple with an omitted effort pinned under the
    /// seat's live ceiling (its own "Max effort", every ancestor's, else the
    /// setting), for the rotation to launch before
    /// [`Self::check_manager_succession_launch`] fences it.
    pub fn pinned_manager_succession_launch(
        &self,
        project: Option<Uuid>,
        predecessor: Uuid,
        seat: &CoordinatorSeatV1,
        choice: &rsi_common::harness_manager_v2::ManagerLaunchChoiceV2,
    ) -> Result<rsi_common::harness_manager_v2::ManagerLaunchChoiceV2> {
        if choice.effort.is_some() {
            return Ok(choice.clone());
        }
        let (config, policy) = self.cap_succession_policy(project, predecessor, seat)?;
        self.manager_pinned_launch(&config, policy.max_effort.as_deref(), choice)
    }

    fn cap_succession_launch_gate(
        &self,
        config: &HarnessManagerConfigV1,
        policy: &ManagerPolicyV2,
        seat: &CoordinatorSeatV1,
        choice: &rsi_common::harness_manager_v2::ManagerLaunchChoiceV2,
    ) -> Result<()> {
        if matches!(seat, CoordinatorSeatV1::GlobalManager) {
            // #4125: coverage supplies the node's ancestry, never launch
            // authority from a covered project's provider spend grants. The
            // seat's successor can run in Home, outside that project.
            let allowed =
                self.manager_exact_effective_launches(config, &policy.allowed_launches)?;
            if !allowed.iter().any(|entry| entry.allows(choice)) {
                let hint =
                    if allowed.is_empty() && self.portfolio_ancestors_of(config)?.0.is_empty() {
                        format!("; {NO_LAUNCH_CHOICES_HINT}")
                    } else {
                        String::new()
                    };
                return Err(refused(&format!(
                    "manager_v2_launch_not_granted: allowed_launches={}{hint}",
                    serde_json::to_string(&allowed)?
                )));
            }
            self.manager_launch_ceiling_gate(
                config,
                &policy.allowed_launches,
                policy.max_effort.as_deref(),
                &allowed,
                choice,
            )?;
            self.manager_ancestor_launch_gate(config, policy.max_effort.as_deref(), choice)
        } else {
            self.manager_launch_policy_gate(
                config,
                &policy.allowed_launches,
                policy.max_effort.as_deref(),
                choice,
            )
        }
    }

    /// Resolve the exact rotating seat through its ordinary live authority.
    /// Portfolio seats may live in Home, outside their coverage: use a covered
    /// project only to resolve their ledger config and strict portfolio
    /// ancestors. Its provider grants must not widen seat succession.
    fn cap_succession_policy(
        &self,
        project: Option<Uuid>,
        predecessor: Uuid,
        seat: &CoordinatorSeatV1,
    ) -> Result<(HarnessManagerConfigV1, ManagerPolicyV2)> {
        match seat {
            CoordinatorSeatV1::GlobalManager => {
                let grant = self
                    .portfolio_seat_grant(predecessor)?
                    .ok_or_else(|| refused("manager_not_current_seat"))?;
                let covered = grant
                    .project_ids
                    .first()
                    .copied()
                    .ok_or_else(|| refused("manager_succession_project_missing"))?;
                let authority = self
                    .global_manager_authority_current(predecessor, covered)?
                    .ok_or_else(|| refused("manager_not_current_seat"))?;
                return Ok((authority.config, authority.grant.policy));
            }
            CoordinatorSeatV1::AreaManager { node_id } => {
                let authority = self
                    .manager_area_authority_current(predecessor)?
                    .ok_or_else(|| refused("manager_not_current_seat"))?;
                if authority.grant.manager_session_id != *node_id
                    || Some(authority.config.project_id) != project
                {
                    return Err(refused("manager_not_current_seat"));
                }
                return Ok((authority.config, authority.grant.policy));
            }
            CoordinatorSeatV1::ProjectManager => {}
            CoordinatorSeatV1::EpicLead { .. } => {
                return Err(refused("manager_not_current_seat"));
            }
        }
        let project = project.ok_or_else(|| refused("manager_succession_project_missing"))?;
        let config = self
            .get_harness_manager(project)?
            .ok_or_else(|| refused("manager_not_configured"))?;
        if config.current_session_id != Some(predecessor) || config.is_revoked() {
            return Err(refused("manager_not_current_seat"));
        }
        let grant = self
            .get_harness_manager_policy(project)?
            .ok_or_else(|| refused("manager_v2_policy_missing"))?;
        if grant.revoked {
            return Err(refused("manager_v2_policy_revoked"));
        }
        Ok((config, grant.policy))
    }
}
