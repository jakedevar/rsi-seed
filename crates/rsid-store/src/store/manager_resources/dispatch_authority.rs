//! #4828, #4829 (redesigned after reviews #4888 and #4921): the dispatch
//! check and its rechecks, linearized with tightenings by the in-memory
//! authority fence (`store_support::authority_fence`), never the Store lock.
//!
//! - **The check** ([`Store::check_dispatch_authority`]) judges the launch's
//!   own fence ([`DispatchFence`]: a delegated project appointment, a manager
//!   action or succession, a manager seat) and the live gate for the admitted
//!   invocation and the exact tuple handed to the provider, in one short
//!   Store critical section, and returns a [`DispatchStamp`]. The caller holds
//!   its fence hold across the check and its first provider effect, and the
//!   launch's [`AdmissionPermit`] carries the stamp
//!   ([`AdmissionPermit::record_dispatch`]): no process-wide map, and the
//!   stamp is gone with the launch's last permit clone (#4923).
//! - **A recheck** ([`Store::revalidate_dispatch_authority`]) judges the fence
//!   and the live gate again, every time (#4925): the gate reads the current
//!   time and settled spend (a grant's expiry and budget) as well as the grant
//!   tables, and a write made outside the daemon takes no fence hold, so
//!   nothing short of rerunning it is complete. A refusal is
//!   `launch_dispatch_authority_revoked: <refusal>`; the caller stops the
//!   session before any further provider turn.
//! - **An in-process provider's model requests**
//!   ([`Store::revalidate_model_request_dispatch`]) recheck the stamp, and a
//!   governed launch whose permit carries no stamp fails closed (#4923).

use rsi_common::harness_manager_v2::{
    LAUNCH_DISPATCH_AUTHORITY_REFUSED, LAUNCH_DISPATCH_AUTHORITY_REVOKED, ManagerLaunchChoiceV2,
};
use rsi_common::portfolio_delegation::AgentManagerAppointChildRequestV1;
use uuid::Uuid;

use crate::error::{DaemonError, Result};
use crate::model_control::AdmissionPermit;
use crate::store::Store;
use crate::store::harness_manager_v2::refused;
use crate::store::manager_actions::ManagerActionClaimV2;
use crate::store::manager_intent::manager_seat::ManagerSeatClaimV1;
use crate::store::manager_successions::ManagerSuccessionClaim;
use crate::store::portfolio_nodes::delegation::ChildAppointment;

#[cfg(test)]
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
#[path = "dispatch_tests.rs"]
mod tests;

/// The refusal detail of a governed launch whose permit carries no checked
/// dispatch (#4923: fail closed).
pub const DISPATCH_STAMP_MISSING: &str = "dispatch_stamp_missing";

/// A launch's own authority fence (#4532, #669), judged at its dispatch
/// check and again at every recheck: it reads more than grants and ceilings
/// (operations, claims, seat state).
#[derive(Debug, Clone)]
pub enum DispatchFence {
    /// The original Issue worker whose recovery brief is being dispatched.
    IssueRecovery(Uuid),
    /// A delegated PM appointment: the grantor, the target and the launch
    /// under the chain's ceiling (`check_project_appointment_launch`).
    ProjectAppointment {
        caller: Uuid,
        request: Box<AgentManagerAppointChildRequestV1>,
        appointment: Box<ChildAppointment>,
    },
    /// A manager-action launch (`manager_launch_fence`).
    ManagerAction(Box<ManagerActionClaimV2>),
    /// A manager self-succession (`manager_succession_effect_gate`).
    ManagerSuccessor(Box<ManagerSuccessionClaim>),
    /// A manager seat's continuation (#669, `manager_seat_effect_gate`).
    ManagerSeat {
        claim: Box<ManagerSeatClaimV1>,
        retry_enabled: bool,
    },
}

impl DispatchFence {
    /// Judge the fence on the store the caller holds locked.
    ///
    /// # Errors
    /// The fence's own refusal, or a persistence error.
    pub fn check(&self, store: &Store) -> Result<()> {
        match self {
            Self::IssueRecovery(worker) => match store.superseded_issue_recovery_notice(*worker)? {
                Some(notice) => Err(DaemonError::PolicyDenied(notice)),
                None => Ok(()),
            },
            Self::ProjectAppointment {
                caller,
                request,
                appointment,
            } => store.check_project_appointment_launch(*caller, request, appointment),
            Self::ManagerAction(claim) => store.manager_launch_fence(claim, false),
            Self::ManagerSuccessor(claim) => store.manager_succession_effect_gate(claim),
            Self::ManagerSeat {
                claim,
                retry_enabled,
            } => store.manager_seat_effect_gate(claim, *retry_enabled),
        }
    }
}

/// The record of one checked provider dispatch: the session's admitted
/// invocation, the exact tuple handed to the provider and the launch's fence.
/// Plain data, never a store guard. Only [`Store::check_dispatch_authority`]
/// makes one, so a provider spawn that takes it was checked.
#[derive(Debug, Clone)]
pub struct DispatchStamp {
    invocation_id: Uuid,
    launch: ManagerLaunchChoiceV2,
    fence: Option<DispatchFence>,
}

impl DispatchStamp {
    #[must_use]
    pub const fn invocation_id(&self) -> Uuid {
        self.invocation_id
    }

    #[must_use]
    pub const fn launch(&self) -> &ManagerLaunchChoiceV2 {
        &self.launch
    }

    /// A stamp for provider-spawn unit tests, which dispatch no admitted
    /// launch.
    #[cfg(any(test, feature = "test-seam"))]
    #[must_use]
    pub const fn unchecked_for_test(invocation_id: Uuid, launch: ManagerLaunchChoiceV2) -> Self {
        Self {
            invocation_id,
            launch,
            fence: None,
        }
    }
}

/// `<code>: <refusal>` for a refusal; other errors pass through.
fn with_code(code: &str, error: DaemonError) -> DaemonError {
    match error {
        DaemonError::InvalidParam(detail) => refused(&format!("{code}: {detail}")),
        other => other,
    }
}

impl Store {
    /// #4828, #4829: the check of a provider dispatch, in one short critical
    /// section (the caller's store guard, taken while the caller holds its
    /// authority-fence hold): judge the launch's `fence` and the live gate
    /// for `invocation_id` and the exact tuple handed to the provider.
    ///
    /// # Errors
    /// The fence's own refusal (as before #4829), or
    /// `launch_dispatch_authority_refused: <gate refusal>` (also when the
    /// admitted invocation is missing from the ledger), or a persistence
    /// error.
    pub fn check_dispatch_authority(
        &self,
        invocation_id: Uuid,
        launch: &ManagerLaunchChoiceV2,
        fence: Option<DispatchFence>,
    ) -> Result<DispatchStamp> {
        if let Some(fence) = fence.as_ref() {
            fence.check(self)?;
        }
        self.manager_dispatch_authority_gate(invocation_id, launch)
            .map_err(|error| with_code(LAUNCH_DISPATCH_AUTHORITY_REFUSED, error))?;
        Ok(DispatchStamp {
            invocation_id,
            launch: launch.clone(),
            fence,
        })
    }

    /// #4829, #4925: recheck `stamp` at a later checkpoint: its fence and the
    /// live gate for the dispatched tuple, always (time and spend move
    /// without any write).
    ///
    /// # Errors
    /// `launch_dispatch_authority_revoked: <refusal>`: the caller stops the
    /// session before any further provider turn. Or a persistence error.
    pub fn revalidate_dispatch_authority(&self, stamp: &DispatchStamp) -> Result<()> {
        let revoked = |error| with_code(LAUNCH_DISPATCH_AUTHORITY_REVOKED, error);
        match stamp.fence.as_ref() {
            Some(DispatchFence::ManagerAction(claim)) => self.manager_launch_fence(claim, true),
            Some(fence) => fence.check(self),
            None => Ok(()),
        }
        .map_err(revoked)?;
        self.manager_dispatch_authority_gate(stamp.invocation_id, &stamp.launch)
            .map(|_| ())
            .map_err(revoked)
    }

    /// #4829, #4892, #4923: an in-process provider's model request (and an
    /// App Server's productive request) under the launch `permit`. A checked
    /// dispatch is rechecked; a launch the gate governs whose permit carries
    /// no checked dispatch fails closed. A permit with no ledger row (a unit
    /// test's) names no governor.
    ///
    /// # Errors
    /// `launch_dispatch_authority_revoked: <refusal>` (or
    /// `...: dispatch_stamp_missing`), or a persistence error.
    pub fn revalidate_model_request_dispatch(&self, permit: &AdmissionPermit) -> Result<()> {
        if let Some(stamp) = permit.dispatch_stamp() {
            return self.revalidate_dispatch_authority(&stamp);
        }
        if self.dispatch_governed(permit.invocation_id())? {
            return Err(refused(&format!(
                "{LAUNCH_DISPATCH_AUTHORITY_REVOKED}: {DISPATCH_STAMP_MISSING}: governed invocation {} reached a model request without a dispatch check",
                permit.invocation_id()
            )));
        }
        Ok(())
    }
}
