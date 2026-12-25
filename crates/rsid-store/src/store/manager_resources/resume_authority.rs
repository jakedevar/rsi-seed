//! #4531: a continued, retried or rotated manager descendant re-checks its
//! exact launch tuple (provider, model, effort) against the live grant chain
//! before any provider effect, the way its first launch was checked:
//!
//! - a session a manager launched (a `harness_manager_v2_entities` leaf, and
//!   every rotation successor of one) against its project manager's resolved
//!   launch list, its own "Max effort" and every live ancestor grant and
//!   ceiling (`manager_launch_policy_gate`, the manager-action launch gate);
//!   a leaf a portfolio seat launched under its grant meets that node's live
//!   grant instead, the policy that admitted it, never the project manager's
//!   own narrower list (#7301);
//! - a seat a portfolio node appointed by delegation (a project PM or a child
//!   node seat, and every rotation successor of one) against the grantor's
//!   live grant and its chain's ceiling (the appointment's launch gate).
//!
//! Decision: refuse with the launch gate's typed code
//! (`manager_v2_launch_not_granted`, `global_launch_not_allowed`,
//! `manager_v2_launch_effort_above_ceiling`,
//! `manager_v2_launch_effort_unpinnable`); never re-pin. A resumed provider
//! conversation keeps the tuple it was launched with and every resume path
//! (manual, scheduled, capacity, daemon restart, retry, rotation) reaches the
//! one Model Control admission transaction that runs this gate, so the
//! refusal is recorded on the ledger in the same IMMEDIATE transaction that
//! would have admitted the invocation; the manager relaunches at an admitted
//! effort. An exact ancestor pin stays grandfathered
//! ([`crate::store::harness_manager_v2::LaunchEffortCeiling::admitted_by`]).
//!
//! A session with no such provenance (operator or agent launched) and a
//! manager with no grant at all (an empty resolved list and no portfolio
//! ancestor, which could not have launched it) are not governed here.

use std::collections::HashSet;

use rsi_common::harness_manager_v2::ManagerLaunchChoiceV2;
use rsi_common::model_control::ModelInvocationPurpose;
use rsi_common::types::SessionProvider;
use rusqlite::{OptionalExtension, params};
use uuid::Uuid;

use crate::error::Result;
use crate::store::harness_manager_v2::refused;
use crate::store::{Store, portfolio_nodes};

/// One hop of the `continued_from` walk: the predecessor, the project and
/// the V2 ledger principal (manager session and scope version) of a
/// manager-launched leaf, and the grantor node of a delegated seat.
const LINEAGE_HOP_SQL: &str = "SELECT s.continued_from, e.project_id, e.manager_session_id,
    e.scope_version,
    (SELECT a.grantor_node_id FROM manager_portfolio_appointments a
      WHERE a.session_id=s.id AND a.state='appointed' ORDER BY a.updated_at DESC LIMIT 1)
  FROM sessions s LEFT JOIN harness_manager_v2_entities e
    ON e.session_id=s.id AND e.kind NOT IN ('Epic','Group')
  WHERE s.id=?1";

/// The grantor node of a seat whose own delegated appointment is published.
const APPOINTED_SEAT_SQL: &str = "SELECT grantor_node_id FROM manager_portfolio_appointments
  WHERE session_id=?1 AND state='appointed' ORDER BY updated_at DESC LIMIT 1";

const ROTATED_PARENT_SQL: &str =
    "SELECT session_id FROM model_invocations WHERE id=?1 AND admission_status='admitted'";

/// What governs a session's launch tuple.
enum ResumeGovernor {
    /// A leaf a manager launched in `project`: the project's manager, or a
    /// portfolio seat acting there under its grant (#7301). `principal` and
    /// `scope_version` are the ledger principal that admitted the launch.
    ManagerLaunched {
        project: Uuid,
        principal: Uuid,
        scope_version: i64,
    },
    /// A seat this portfolio node appointed by delegation.
    DelegatedSeat(Uuid),
}

/// Whether `purpose` starts a new provider invocation of an existing
/// session's stored tuple: a continuation (manual, scheduled, capacity or
/// daemon restart), an automatic retry or a rotation successor.
#[must_use]
pub(crate) const fn relaunches_stored_tuple(purpose: ModelInvocationPurpose) -> bool {
    matches!(
        purpose,
        ModelInvocationPurpose::SessionContinueResume
            | ModelInvocationPurpose::SessionRetryAuto
            | ModelInvocationPurpose::SessionRotateChild
    )
}

/// #8738: a fresh relaunch of an agent child can carry an effort lowered from the stored one, so it meets the live grant like a continuation.
#[must_use]
pub(crate) fn relaunch_meets_launch_grant(purpose: ModelInvocationPurpose, trigger: &str) -> bool {
    relaunches_stored_tuple(purpose)
        || (purpose == ModelInvocationPurpose::SessionLaunchFresh
            && trigger == rsi_common::model_control::AGENT_CHILD_RELAUNCH_TRIGGER)
}

fn parse(id: &str) -> Result<Uuid> {
    Uuid::parse_str(id).map_err(|_| refused("manager_v2_invalid_stored_identity"))
}

impl Store {
    /// The Model Control hook, inside its IMMEDIATE admission transaction.
    /// A rotation's subject is the parent the ledger names, never a
    /// candidate's supplied `continued_from`.
    pub(crate) fn manager_resume_admission_gate(
        &self,
        request: &crate::model_control::ModelAdmissionRequest,
        provider: SessionProvider,
    ) -> Result<()> {
        if !relaunch_meets_launch_grant(request.purpose, &request.trigger) {
            return Ok(());
        }
        let Some(subject) = self.resume_gate_subject(
            request.purpose,
            request.owner.session_id,
            request.parent_invocation_id,
        )?
        else {
            return Ok(());
        };
        let launch = ManagerLaunchChoiceV2 {
            provider,
            model: request.model.clone().unwrap_or_default(),
            effort: request.effort.clone(),
        };
        self.manager_resume_launch_gate(subject, &launch)
    }

    /// The session whose provenance governs a relaunch: a rotation's parent
    /// as the ledger names it, else the invocation's own session.
    fn resume_gate_subject(
        &self,
        purpose: ModelInvocationPurpose,
        owner_session: Option<Uuid>,
        parent_invocation: Option<Uuid>,
    ) -> Result<Option<Uuid>> {
        if purpose != ModelInvocationPurpose::SessionRotateChild {
            return Ok(owner_session);
        }
        let Some(parent) = parent_invocation else {
            return Ok(None);
        };
        self.conn
            .query_row(ROTATED_PARENT_SQL, [parent.to_string()], |row| {
                row.get::<_, Option<String>>(0)
            })
            .optional()?
            .flatten()
            .map(|id| parse(&id))
            .transpose()
    }

    /// #4828, #4829: the dispatch-time gate of a manager-family launch.
    /// Admission checked the tuple against the live grant chain, then
    /// released the store lock for context, tokens and gates; a grant or
    /// ceiling edit can commit in that window. The provider dispatch runs
    /// this through [`Store::check_dispatch_authority`] in one short critical
    /// section before the provider starts, and again through
    /// [`Store::revalidate_dispatch_authority`] at every later checkpoint
    /// (#4925: always, time and spend move without a write), with `launch`
    /// the tuple handed to
    /// the provider:
    ///
    /// - a relaunch of a stored tuple (continuation, retry, rotation) runs
    ///   the admission's own gate again, for the same subject the admission
    ///   derived from the ledger;
    /// - any other launch of a seat whose delegated appointment is already
    ///   published (a portfolio seat publishes before context work; a PM seat
    ///   publishes after its launch and keeps its own fence) runs the
    ///   appointment's live gate: the grantor's grant and its chain's ceiling.
    ///
    /// Every other launch is not governed here, exactly as at admission.
    /// Returns whether the gate governs the launch.
    ///
    /// # Errors
    /// The gate's refusal (`dispatch_invocation_missing` when the admitted
    /// invocation is not on the ledger), or a persistence error.
    pub(crate) fn manager_dispatch_authority_gate(
        &self,
        invocation_id: Uuid,
        launch: &ManagerLaunchChoiceV2,
    ) -> Result<bool> {
        let Some(governor) = self.dispatch_governor(invocation_id)? else {
            return Err(refused(&format!(
                "dispatch_invocation_missing: admitted invocation {invocation_id} is not on the ledger"
            )));
        };
        let checked = match governor {
            None => return Ok(false),
            Some(ResumeGovernor::ManagerLaunched {
                project,
                principal,
                scope_version,
            }) => self.manager_launched_resume_gate(project, principal, scope_version, launch),
            Some(ResumeGovernor::DelegatedSeat(grantor)) => {
                self.delegated_seat_resume_gate(grantor, launch)
            }
        };
        checked.map(|()| true)
    }

    /// #4923: whether the dispatch gate governs `invocation_id`'s launch. An
    /// invocation missing from the ledger names no governor.
    pub(crate) fn dispatch_governed(&self, invocation_id: Uuid) -> Result<bool> {
        Ok(matches!(
            self.dispatch_governor(invocation_id)?,
            Some(Some(_))
        ))
    }

    /// The governor of an admitted invocation's launch; `None` when the
    /// invocation is not on the ledger.
    fn dispatch_governor(&self, invocation_id: Uuid) -> Result<Option<Option<ResumeGovernor>>> {
        let Some(record) = self.load_model_invocation_record(invocation_id)? else {
            return Ok(None);
        };
        let governor = if relaunch_meets_launch_grant(record.purpose, &record.trigger) {
            match self.resume_gate_subject(
                record.purpose,
                record.owner.session_id,
                record.parent_invocation_id,
            )? {
                Some(subject) => self.resume_governor(subject)?,
                None => None,
            }
        } else {
            match record.owner.session_id {
                Some(session) => self
                    .conn
                    .query_row(APPOINTED_SEAT_SQL, [session.to_string()], |row| {
                        row.get::<_, String>(0)
                    })
                    .optional()?
                    .map(|grantor| parse(&grantor).map(ResumeGovernor::DelegatedSeat))
                    .transpose()?,
                None => None,
            }
        };
        Ok(Some(governor))
    }

    /// #4531: refuse `launch`, a new invocation of `session`'s stored tuple,
    /// when the live grant chain that admitted the session's launch no longer
    /// admits it. See the module documentation.
    pub(crate) fn manager_resume_launch_gate(
        &self,
        session: Uuid,
        launch: &ManagerLaunchChoiceV2,
    ) -> Result<()> {
        match self.resume_governor(session)? {
            None => Ok(()),
            Some(ResumeGovernor::ManagerLaunched {
                project,
                principal,
                scope_version,
            }) => self.manager_launched_resume_gate(project, principal, scope_version, launch),
            Some(ResumeGovernor::DelegatedSeat(grantor)) => {
                self.delegated_seat_resume_gate(grantor, launch)
            }
        }
    }

    /// The nearest provenance on `session`'s rotation lineage. The walk has
    /// no hop bound: a manager seat rotates as often as it needs to, and a
    /// fixed budget refused a valid long lineage (#6514, like #6418). A
    /// lineage that revisits a session is corrupt and refuses
    /// `manager_v2_cohort_cycle`.
    fn resume_governor(&self, session: Uuid) -> Result<Option<ResumeGovernor>> {
        let mut statement = self.conn.prepare_cached(LINEAGE_HOP_SQL)?;
        let mut cursor = Some(session);
        let mut seen = HashSet::new();
        loop {
            let Some(id) = cursor else {
                return Ok(None);
            };
            if !seen.insert(id) {
                return Err(refused("manager_v2_cohort_cycle"));
            }
            type Hop = (
                Option<String>,
                Option<String>,
                Option<String>,
                Option<i64>,
                Option<String>,
            );
            let hop: Option<Hop> = statement
                .query_row(params![id.to_string()], |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                })
                .optional()?;
            let Some((previous, project, principal, scope_version, grantor)) = hop else {
                return Ok(None);
            };
            if let Some(project) = project {
                let (Some(principal), Some(scope_version)) = (principal, scope_version) else {
                    return Err(refused("manager_v2_invalid_stored_identity"));
                };
                return Ok(Some(ResumeGovernor::ManagerLaunched {
                    project: parse(&project)?,
                    principal: parse(&principal)?,
                    scope_version,
                }));
            }
            if let Some(grantor) = grantor {
                return Ok(Some(ResumeGovernor::DelegatedSeat(parse(&grantor)?)));
            }
            cursor = previous.map(|id| parse(&id)).transpose()?;
        }
    }

    /// The manager-action launch gate, live, for the principal that admitted
    /// the launch (#7301). A leaf a portfolio seat launched under its grant
    /// meets that node's live grant (its own effective list and "Max effort",
    /// then every strict ancestor), exactly as its `create_session` admission
    /// did; the project manager's own narrower list never strands it, and a
    /// grant narrowed since, revoked or no longer covering the project
    /// refuses it (#7372). Every other leaf meets the project's manager: its
    /// resolved launch list and "Max effort", every ancestor grant.
    fn manager_launched_resume_gate(
        &self,
        project: Uuid,
        principal: Uuid,
        scope_version: i64,
        launch: &ManagerLaunchChoiceV2,
    ) -> Result<()> {
        if let Some((config, own, own_max_effort)) =
            self.portfolio_launch_authority(project, principal, scope_version)?
        {
            return self.manager_launch_policy_gate(
                &config,
                &own,
                own_max_effort.as_deref(),
                launch,
            );
        }
        let Some(config) = self.get_harness_manager(project)? else {
            return Ok(());
        };
        let (own, own_max_effort) = self
            .get_harness_manager_policy(project)?
            .filter(|grant| !grant.revoked)
            .map_or((Vec::new(), None), |grant| {
                (grant.policy.allowed_launches, grant.policy.max_effort)
            });
        // #4925: a spent or expired provider grant resolves to no launch, but
        // the manager it bounded still governs: its leaf is refused, not
        // left ungoverned.
        // #7605: the seat's own list is read directly (with no ancestor and
        // no grant it is the whole resolved list). A satellite seat's
        // inherited host providers are no restriction, so they never turn an
        // ungoverned resume into a governed one.
        if self.portfolio_ancestors_of(&config)?.0.is_empty()
            && own.is_empty()
            && self.project_provider_grants(project)?.is_empty()
        {
            return Ok(());
        }
        self.manager_launch_policy_gate(&config, &own, own_max_effort.as_deref(), launch)
    }

    /// The appointment's launch gate, live: the grantor node's grant allows
    /// the seat's tuple and every grant of its chain admits it under the
    /// chain's lowest ceiling. A grantor whose grant is gone has no live
    /// chain to tighten; its revocation is fenced elsewhere.
    fn delegated_seat_resume_gate(
        &self,
        grantor: Uuid,
        launch: &ManagerLaunchChoiceV2,
    ) -> Result<()> {
        let Some(record) = portfolio_nodes::node_grant_on(&self.conn, grantor)? else {
            return Ok(());
        };
        Self::global_launch_allowed(&record.grant, launch)?;
        self.global_launch_ceiling_gate(&record.grant, record.parent_node_id, launch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::manager_resources::tests::{attribute, fixture};
    use rsi_common::harness_manager_v2::ManagerPolicyV2;

    /// #6514: a manager-launched leaf rotated 150 times (the old wall was 64
    /// hops) still resolves to its manager's project, so its relaunch is
    /// checked against the live grant chain instead of refused
    /// `manager_v2_cohort_subdivision_required`; a corrupt cycle refuses
    /// `manager_v2_cohort_cycle` instead of looping or truncating.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn a_leaf_rotated_past_the_old_budget_resolves_its_governor_6514() {
        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, ManagerPolicyV2::default());
        let mut root = lead.clone();
        root.id = Uuid::new_v4();
        root.continued_from = None;
        store.insert_session(&root).unwrap();
        attribute(&store, &config, &root);
        let mut chain = vec![root.id];
        for _ in 0..150 {
            let mut next = root.clone();
            next.id = Uuid::new_v4();
            next.continued_from = chain.last().copied();
            store.insert_session(&next).unwrap();
            chain.push(next.id);
        }
        let tip = *chain.last().unwrap();
        assert!(matches!(
            store.resume_governor(tip).unwrap(),
            Some(ResumeGovernor::ManagerLaunched { project, principal, scope_version })
                if project == config.project_id
                    && principal == config.manager_session_id
                    && scope_version == config.row_version
        ));

        // Close the lineage into a cycle above the attributed root.
        store
            .conn
            .execute(
                "UPDATE sessions SET continued_from=?1 WHERE id=?2",
                params![chain[150].to_string(), chain[1].to_string()],
            )
            .unwrap();
        let error = store.resume_governor(tip).err().unwrap();
        assert!(
            error.to_string().contains("manager_v2_cohort_cycle"),
            "{error}"
        );
    }
}
