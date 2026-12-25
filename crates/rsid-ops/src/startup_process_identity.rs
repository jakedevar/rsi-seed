//! Exact process-carried daemon/session identity shared by recovery and settlement.

use std::collections::HashSet;
use std::path::Path;
use uuid::Uuid;

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartupOwnershipProof {
    Namespaced,
    LegacySocketAndStoreId,
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartupExactStamp {
    pub proof: StartupOwnershipProof,
    pub namespace: Option<Vec<u8>>,
    pub socket: Option<Vec<u8>>,
    pub session_id: Option<Uuid>,
    pub invocation_id: Option<Uuid>,
}

#[derive(Clone, Debug, Default)]
pub struct StartupObservedStampField {
    pub token_count: usize,
    pub canonical_values: Vec<Uuid>,
    pub malformed: bool,
}

#[derive(Clone, Debug, Default)]
pub struct StartupObservedRawField {
    pub token_count: usize,
    pub values: Vec<Vec<u8>>,
}

#[derive(Clone, Debug, Default)]
pub struct StartupStampObservation {
    pub namespace: StartupObservedRawField,
    pub socket: StartupObservedRawField,
    pub session: StartupObservedStampField,
    pub invocation: StartupObservedStampField,
}

impl StartupStampObservation {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn token_count(&self) -> rsid_core::error::Result<usize> {
        self.namespace
            .token_count
            .checked_add(self.socket.token_count)
            .and_then(|count| count.checked_add(self.session.token_count))
            .and_then(|count| count.checked_add(self.invocation.token_count))
            .ok_or_else(|| {
                rsid_core::error::DaemonError::Process(
                    "startup provider stamp token count overflowed".into(),
                )
            })
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn is_empty(&self) -> bool {
        self.namespace.token_count == 0
            && self.socket.token_count == 0
            && self.session.token_count == 0
            && self.invocation.token_count == 0
    }

    fn has_owned_id(&self, ownership: &StartupProcessOwnership) -> bool {
        self.session
            .canonical_values
            .iter()
            .any(|id| ownership.session_ids.contains(id))
            || self
                .invocation
                .canonical_values
                .iter()
                .any(|id| ownership.invocation_ids.contains(id))
    }

    pub fn authorized_exact_stamp(
        &self,
        pid: i32,
        ownership: &StartupProcessOwnership,
    ) -> rsid_core::error::Result<Option<StartupExactStamp>> {
        let namespace_matches = self
            .namespace
            .values
            .iter()
            .any(|value| value == &ownership.domain.namespace);
        if namespace_matches {
            let namespace = exact_startup_raw_field(
                pid,
                rsi_common::identity::ENV_PROCESS_OWNERSHIP_NAMESPACE,
                &self.namespace,
            )?;
            if namespace.as_deref() != Some(ownership.domain.namespace.as_slice()) {
                return Err(rsid_core::error::DaemonError::Process(format!(
                    "startup provider process {pid} changed its ownership namespace"
                )));
            }
            let session_id = exact_startup_stamp_field(
                pid,
                rsi_common::identity::ENV_SESSION_ID,
                &self.session,
            )?;
            if ownership
                .namespaced_session_ids
                .as_ref()
                .is_some_and(|ids| !session_id.is_some_and(|session_id| ids.contains(&session_id)))
            {
                return Ok(None);
            }
            return Ok(Some(StartupExactStamp {
                proof: StartupOwnershipProof::Namespaced,
                namespace,
                socket: exact_startup_raw_field(
                    pid,
                    rsi_common::identity::ENV_SOCKET,
                    &self.socket,
                )?,
                session_id,
                invocation_id: exact_startup_stamp_field(
                    pid,
                    rsi_common::identity::ENV_MODEL_INVOCATION_ID,
                    &self.invocation,
                )?,
            }));
        }

        // A namespace-bearing process from another daemon domain is foreign
        // even when a copied database contains the same Session/invocation
        // UUID. Never fall back from an explicit foreign namespace to legacy
        // UUID ownership.
        if self.namespace.token_count != 0 {
            return Ok(None);
        }
        let socket_matches = self
            .socket
            .values
            .iter()
            .any(|value| value == &ownership.domain.legacy_socket);
        if !socket_matches || !self.has_owned_id(ownership) {
            return Ok(None);
        }
        let socket = exact_startup_raw_field(pid, rsi_common::identity::ENV_SOCKET, &self.socket)?;
        if socket.as_deref() != Some(ownership.domain.legacy_socket.as_slice()) {
            return Err(rsid_core::error::DaemonError::Process(format!(
                "startup provider process {pid} changed its legacy socket identity"
            )));
        }
        Ok(Some(StartupExactStamp {
            proof: StartupOwnershipProof::LegacySocketAndStoreId,
            namespace: None,
            socket,
            session_id: exact_startup_stamp_field(
                pid,
                rsi_common::identity::ENV_SESSION_ID,
                &self.session,
            )?,
            invocation_id: exact_startup_stamp_field(
                pid,
                rsi_common::identity::ENV_MODEL_INVOCATION_ID,
                &self.invocation,
            )?,
        }))
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Clone, Debug)]
pub struct StartupProcessDomain {
    pub namespace: Vec<u8>,
    pub legacy_socket: Vec<u8>,
}

impl StartupProcessDomain {
    pub fn for_socket(socket_path: &Path) -> Self {
        Self {
            namespace: rsi_common::identity::process_ownership_namespace_for_socket(socket_path)
                .into_bytes(),
            legacy_socket: socket_path.as_os_str().as_encoded_bytes().to_vec(),
        }
    }

    pub fn default_domain() -> Self {
        let socket_path = rsi_common::identity::default_socket_path();
        Self {
            namespace: rsi_common::identity::process_ownership_namespace().into_bytes(),
            legacy_socket: socket_path.as_os_str().as_encoded_bytes().to_vec(),
        }
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Clone, Debug)]
pub struct StartupProcessOwnership {
    pub domain: StartupProcessDomain,
    pub detached_turns: Vec<rsid_store::store::provider_turn_custody::ProviderTurnCustody>,
    /// `None` authorizes every exact namespace member at daemon boot. `Some`
    /// restricts runtime/settlement repair to exact Session stamps in the set.
    pub namespaced_session_ids: Option<HashSet<Uuid>>,
    pub session_ids: HashSet<Uuid>,
    pub invocation_ids: HashSet<Uuid>,
}

impl StartupProcessOwnership {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn is_empty(&self) -> bool {
        self.namespaced_session_ids
            .as_ref()
            .is_some_and(HashSet::is_empty)
            && self.session_ids.is_empty()
            && self.invocation_ids.is_empty()
    }

    pub fn for_sessions(session_ids: HashSet<Uuid>) -> Self {
        Self::for_sessions_in_domain(session_ids, StartupProcessDomain::default_domain())
    }

    pub fn for_sessions_in_domain(
        session_ids: HashSet<Uuid>,
        domain: StartupProcessDomain,
    ) -> Self {
        Self {
            domain,
            detached_turns: Vec::new(),
            namespaced_session_ids: Some(session_ids.clone()),
            session_ids,
            invocation_ids: HashSet::new(),
        }
    }
}

pub fn parse_startup_stamp_observation(
    environ: &[u8],
) -> rsid_core::error::Result<StartupStampObservation> {
    let namespace_prefix = format!("{}=", rsi_common::identity::ENV_PROCESS_OWNERSHIP_NAMESPACE);
    let socket_prefix = format!("{}=", rsi_common::identity::ENV_SOCKET);
    let session_prefix = format!("{}=", rsi_common::identity::ENV_SESSION_ID);
    let invocation_prefix = format!("{}=", rsi_common::identity::ENV_MODEL_INVOCATION_ID);
    let mut observation = StartupStampObservation::default();
    for token in environ.split(|byte| *byte == 0) {
        if let Some(value) = token.strip_prefix(namespace_prefix.as_bytes()) {
            observation.namespace.token_count = observation
                .namespace
                .token_count
                .checked_add(1)
                .ok_or_else(|| {
                    rsid_core::error::DaemonError::Process(
                        "startup provider process namespace count overflowed".into(),
                    )
                })?;
            observation.namespace.values.push(value.to_vec());
            continue;
        }
        if let Some(value) = token.strip_prefix(socket_prefix.as_bytes()) {
            observation.socket.token_count = observation
                .socket
                .token_count
                .checked_add(1)
                .ok_or_else(|| {
                    rsid_core::error::DaemonError::Process(
                        "startup provider process socket count overflowed".into(),
                    )
                })?;
            observation.socket.values.push(value.to_vec());
            continue;
        }
        let (field, value) = if let Some(value) = token.strip_prefix(session_prefix.as_bytes()) {
            (&mut observation.session, value)
        } else if let Some(value) = token.strip_prefix(invocation_prefix.as_bytes()) {
            (&mut observation.invocation, value)
        } else {
            continue;
        };
        field.token_count = field.token_count.checked_add(1).ok_or_else(|| {
            rsid_core::error::DaemonError::Process(
                "startup provider process stamp count overflowed".into(),
            )
        })?;
        let Some(value) = std::str::from_utf8(value).ok() else {
            field.malformed = true;
            continue;
        };
        match Uuid::parse_str(value) {
            Ok(id) if id.to_string() == value => field.canonical_values.push(id),
            _ => field.malformed = true,
        }
    }
    Ok(observation)
}

fn exact_startup_raw_field(
    pid: i32,
    name: &str,
    field: &StartupObservedRawField,
) -> rsid_core::error::Result<Option<Vec<u8>>> {
    if field.token_count > 1 {
        return Err(rsid_core::error::DaemonError::Process(format!(
            "startup provider process {pid} has duplicate {name} stamps"
        )));
    }
    if field.values.len() != field.token_count {
        return Err(rsid_core::error::DaemonError::Process(format!(
            "startup provider process {pid} has malformed {name} stamp"
        )));
    }
    Ok(field.values.first().cloned())
}

fn exact_startup_stamp_field(
    pid: i32,
    name: &str,
    field: &StartupObservedStampField,
) -> rsid_core::error::Result<Option<Uuid>> {
    if field.token_count > 1 {
        return Err(rsid_core::error::DaemonError::Process(format!(
            "startup provider process {pid} has duplicate {name} stamps"
        )));
    }
    if field.malformed || field.canonical_values.len() != field.token_count {
        return Err(rsid_core::error::DaemonError::Process(format!(
            "startup provider process {pid} has noncanonical {name} stamp"
        )));
    }
    Ok(field.canonical_values.first().copied())
}
