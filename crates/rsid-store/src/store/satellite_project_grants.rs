//! #1258: the satellite's operator-granted project mappings and their launch decision.

use super::Store;
use super::satellite_scope::ScopeResolution;
use crate::error::{DaemonError, Result};
use chrono::{DateTime, SecondsFormat, Utc};
use rsi_common::satellite::SatelliteUuidV1;
use rsi_common::satellite_dispatch::SatelliteScopeKindV1;
use rsi_common::satellite_project_grant::{
    SatelliteProjectGrantStatusV1, SatelliteProjectGrantV1, SatelliteProjectLaunchRefusalV1,
    evaluate_project_grant, validate_project_grants,
};
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use uuid::Uuid;

pub const SATELLITE_PROJECT_GRANTS_KEY: &str = "satellite.inbound_project_grants.v1";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SatelliteProjectLaunchDecision {
    Allowed {
        grant: SatelliteProjectGrantV1,
        seat_session_id: Uuid,
    },
    Refused(SatelliteProjectLaunchRefusalV1),
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredProjectGrants {
    revision_counter: u64,
    #[serde(default)]
    generation: u64,
    grants: Vec<SatelliteProjectGrantV1>,
}

fn stored_project_grants(conn: &Connection) -> Result<Option<StoredProjectGrants>> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM daemon_settings WHERE key=?1",
            [SATELLITE_PROJECT_GRANTS_KEY],
            |row| row.get(0),
        )
        .optional()?;
    let Some(raw) = raw else {
        return Ok(None);
    };
    let stored: StoredProjectGrants = serde_json::from_str(&raw).map_err(|error| {
        DaemonError::Store(format!("invalid {SATELLITE_PROJECT_GRANTS_KEY}: {error}"))
    })?;
    validate_project_grants(&stored.grants).map_err(|code| {
        DaemonError::Store(format!("invalid {SATELLITE_PROJECT_GRANTS_KEY}: {code}"))
    })?;
    Ok(Some(stored))
}

pub(crate) fn read_project_grants(
    conn: &Connection,
) -> (Option<Vec<SatelliteProjectGrantV1>>, Option<u64>) {
    let stored = match stored_project_grants(conn) {
        Ok(stored) => stored,
        Err(error) => {
            tracing::warn!(%error, "satellite project grants unreadable; no launch is granted");
            return (None, None);
        }
    };
    let Some(stored) = stored else {
        return (None, None);
    };
    let generation = Some(stored.generation);
    (
        (!stored.grants.is_empty()).then_some(stored.grants),
        generation,
    )
}

pub(crate) struct ProjectGrantsUpdate<'a> {
    pub grants: Option<&'a [SatelliteProjectGrantV1]>,
    pub expected_generation: Option<u64>,
    pub prior_hubs: &'a HashSet<Uuid>,
    pub allowed_hubs: &'a HashSet<Uuid>,
    pub local_operator: bool,
}

fn reactivates(
    prior: &[SatelliteProjectGrantV1],
    grant: &SatelliteProjectGrantV1,
    update: &ProjectGrantsUpdate<'_>,
) -> bool {
    let hub = grant.hub_installation_id.0;
    grant.enabled
        && !update.prior_hubs.contains(&hub)
        && update.allowed_hubs.contains(&hub)
        && prior
            .iter()
            .any(|old| old.key() == grant.key() && old.same_terms(grant))
}

fn refuse_reactivation(
    prior: &[SatelliteProjectGrantV1],
    next: &[SatelliteProjectGrantV1],
    update: &ProjectGrantsUpdate<'_>,
) -> Result<()> {
    let reactivated = next.iter().find(|grant| reactivates(prior, grant, update));
    let Some(grant) = reactivated else {
        return Ok(());
    };
    Err(DaemonError::InvalidParam(format!(
        "satellite_project_grant_reactivation: grant {} is dormant because its hub installation is not allowed; edit that grant explicitly to reactivate it",
        grant.name
    )))
}

pub(crate) fn write_project_grants(
    conn: &Connection,
    update: &ProjectGrantsUpdate<'_>,
    now: DateTime<Utc>,
) -> Result<()> {
    let prior_row = stored_project_grants(conn)?;
    let hub_list_changed = update.prior_hubs != update.allowed_hubs;
    let prior = prior_row.unwrap_or_default();
    if let Some(expected) = update.expected_generation
        && expected != prior.generation
    {
        return Err(DaemonError::InvalidParam(format!(
            "satellite_project_grants_stale: the grants changed since they were read (read generation {expected}, stored generation {}); reopen the policy and apply the edit again",
            prior.generation
        )));
    }
    let requested = update.grants.unwrap_or(&prior.grants);
    if update.local_operator {
        refuse_reactivation(&prior.grants, requested, update)?;
    }
    let stored_before = prior.revision_counter > 0 || !prior.grants.is_empty();
    let nothing_to_store = update.grants.is_none() || (!stored_before && requested.is_empty());
    if nothing_to_store && !hub_list_changed {
        return Ok(());
    }
    let mut counter = prior.revision_counter;
    let mut next = Vec::with_capacity(requested.len());
    for grant in requested {
        let mut grant = grant.clone();
        // #8568: any other put answers alike with or without a dormant grant, and leaves it off.
        if !update.local_operator && reactivates(&prior.grants, &grant, update) {
            grant.enabled = false;
        }
        let kept = prior
            .grants
            .iter()
            .find(|old| old.key() == grant.key() && old.same_terms(&grant));
        grant.revision = match kept {
            Some(old) => old.revision,
            None => {
                counter += 1;
                counter
            }
        };
        next.push(grant);
    }
    let generation = if next == prior.grants && !hub_list_changed {
        prior.generation
    } else {
        prior.generation + 1
    };
    let value = serde_json::to_string(&StoredProjectGrants {
        revision_counter: counter,
        generation,
        grants: next,
    })?;
    crate::store::daemon_settings::upsert_daemon_setting_on(
        conn,
        SATELLITE_PROJECT_GRANTS_KEY,
        &value,
        &now.to_rfc3339_opts(SecondsFormat::Nanos, true),
    )?;
    Ok(())
}

impl Store {
    pub fn satellite_project_launch_decision(
        &self,
        hub_installation_id: Uuid,
        hub_project_id: Uuid,
        now: DateTime<Utc>,
    ) -> Result<SatelliteProjectLaunchDecision> {
        let policy = self.satellite_inbound_policy()?;
        let grants = policy.project_grants.unwrap_or_default();
        let grant = match evaluate_project_grant(
            &policy.allowed_hub_installations,
            &grants,
            hub_installation_id,
            hub_project_id,
            now,
        ) {
            Ok(grant) => grant,
            Err(refusal) => return Ok(SatelliteProjectLaunchDecision::Refused(refusal)),
        };
        self.decide_with_seat(grant)
    }

    // #8557: a seatless receiver worker needs the operator's grant, not a manager seat.
    pub fn satellite_project_seatless_grant(
        &self,
        hub_installation_id: Uuid,
        hub_project_id: Uuid,
        now: DateTime<Utc>,
    ) -> Result<std::result::Result<SatelliteProjectGrantV1, SatelliteProjectLaunchRefusalV1>> {
        let policy = self.satellite_inbound_policy()?;
        let grants = policy.project_grants.unwrap_or_default();
        Ok(evaluate_project_grant(
            &policy.allowed_hub_installations,
            &grants,
            hub_installation_id,
            hub_project_id,
            now,
        )
        .cloned())
    }

    fn decide_with_seat(
        &self,
        grant: &SatelliteProjectGrantV1,
    ) -> Result<SatelliteProjectLaunchDecision> {
        let resolution = self.resolve_satellite_scope_entry(
            SatelliteScopeKindV1::Project,
            grant.local_project_id.0,
        )?;
        let ScopeResolution::Live { seat } = resolution else {
            return Ok(SatelliteProjectLaunchDecision::Refused(
                SatelliteProjectLaunchRefusalV1::NoAppointedSeat,
            ));
        };
        Ok(SatelliteProjectLaunchDecision::Allowed {
            grant: grant.clone(),
            seat_session_id: seat,
        })
    }

    pub fn satellite_project_grant_statuses(
        &self,
        now: DateTime<Utc>,
    ) -> Result<Vec<SatelliteProjectGrantStatusV1>> {
        let grants = self
            .satellite_inbound_policy()?
            .project_grants
            .unwrap_or_default();
        let mut statuses = Vec::with_capacity(grants.len());
        for grant in grants {
            let decision = self.satellite_project_launch_decision(
                grant.hub_installation_id.0,
                grant.hub_project_id.0,
                now,
            )?;
            let (refusal, seat) = match decision {
                SatelliteProjectLaunchDecision::Allowed {
                    seat_session_id, ..
                } => (None, Some(SatelliteUuidV1(seat_session_id))),
                SatelliteProjectLaunchDecision::Refused(refusal) => (Some(refusal), None),
            };
            statuses.push(SatelliteProjectGrantStatusV1 {
                name: grant.name,
                hub_installation_id: grant.hub_installation_id,
                hub_project_id: grant.hub_project_id,
                local_project_id: grant.local_project_id,
                revision: grant.revision,
                refusal,
                seat_session_id: seat,
            });
        }
        Ok(statuses)
    }
}

#[cfg(test)]
#[path = "satellite_project_grants_tests.rs"]
mod tests;
