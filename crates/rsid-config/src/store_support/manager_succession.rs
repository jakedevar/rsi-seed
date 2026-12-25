//! Store-free runtime witnesses for manager succession. They are constructed
//! by daemon code and cannot be deserialized from caller JSON.
use rsi_common::types::{Session, SessionStatus};
use rsid_core::error::{DaemonError, Result};
use uuid::Uuid;

/// Runtime creates this only after holding the exact predecessor spawn guard,
/// draining its monitor, excluding active/token writers, and physically settling
/// the exact process cohort. An absent active map entry alone is insufficient.
#[derive(Debug)]
pub struct ManagerPredecessorSettledWitness {
    session: Session,
    invocation_id: Option<Uuid>,
    boot_id: Uuid,
}
impl ManagerPredecessorSettledWitness {
    pub fn observed(&self) -> (&Session, Option<Uuid>, Uuid) {
        (&self.session, self.invocation_id, self.boot_id)
    }

    pub fn after_checked_drain(
        session: &Session,
        invocation_id: Option<Uuid>,
        boot_id: Uuid,
    ) -> Result<Self> {
        if !matches!(
            session.status,
            SessionStatus::Completed | SessionStatus::Interrupted | SessionStatus::Failed
        ) || boot_id.is_nil()
        {
            return Err(DaemonError::InvalidParam(
                "manager_succession_unsettled_predecessor".into(),
            ));
        }
        Ok(Self {
            session: session.clone(),
            invocation_id,
            boot_id,
        })
    }
}

/// Live provider establishment witness, constructed by the launch callback while
/// retaining candidate spawn/cwd custody guards. Queue or channel acceptance is
/// not establishment. No JSON constructor exists.
#[derive(Debug)]
pub struct ManagerSuccessionPublicationWitness {
    candidate_id: Uuid,
    invocation_id: Uuid,
    attempt_id: Uuid,
    boot_id: Uuid,
}
impl ManagerSuccessionPublicationWitness {
    pub fn identity(&self) -> (Uuid, Uuid, Uuid, Uuid) {
        (
            self.candidate_id,
            self.invocation_id,
            self.attempt_id,
            self.boot_id,
        )
    }

    pub fn after_provider_established(
        candidate_id: Uuid,
        invocation_id: Uuid,
        attempt_id: Uuid,
        boot_id: Uuid,
    ) -> Result<Self> {
        if [candidate_id, invocation_id, attempt_id, boot_id]
            .iter()
            .any(Uuid::is_nil)
        {
            return Err(DaemonError::InvalidParam(
                "manager_succession_establishment_invalid".into(),
            ));
        }
        Ok(Self {
            candidate_id,
            invocation_id,
            attempt_id,
            boot_id,
        })
    }
}
