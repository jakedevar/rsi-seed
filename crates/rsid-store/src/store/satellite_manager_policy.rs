//! Satellite-side policy CAS and provenance, using the existing policy journal.
use super::Store;
use crate::error::{DaemonError, Result};
use rsi_common::SessionStatus;
use rsi_common::harness_manager_v2::ConfigureHarnessManagerPolicyRequestV2;
use rsi_common::satellite_dispatch::SATELLITE_TARGET_NOT_AUTHORIZED;
use rsi_common::satellite_launch_ceiling::SatelliteInheritanceV1;
use rsi_common::satellite_manager_policy::*;
use rusqlite::{Transaction, TransactionBehavior};

/// Whether a hub pushed a manager policy for the project (`?1`). #6522: the
/// manager creation-cap raise path asks this on every per-minute
/// `health_anomaly` pass under the Store lock, and no row matches on a hub, so
/// the EXISTS read every event of the project (~96k pages for the hub project)
/// until it seeked the #6522 partial index
/// `harness_manager_v2_events_satellite_policy` (the `kind` literal proves it
/// applies; `plan_tests` below pins it).
const POLICY_PUSHED_BY_HUB_SQL: &str = "SELECT EXISTS(SELECT 1 FROM harness_manager_v2_events WHERE project_id=?1 AND kind='satellite_policy')";

/// #7659: the journal row of the newest hub push for the project (`?1`), or
/// NULL when no hub ever pushed. Always one row. It reads the same partial
/// index as the probe above (`plan_tests` pins that too): a seat on a host
/// with no push must never read the project's other events.
const HUB_PUSH_SQL: &str = "SELECT (SELECT payload_json FROM harness_manager_v2_events INDEXED BY harness_manager_v2_events_satellite_policy WHERE project_id=?1 AND kind='satellite_policy' ORDER BY sequence DESC LIMIT 1)";

fn denied() -> DaemonError {
    DaemonError::PolicyDenied(SATELLITE_TARGET_NOT_AUTHORIZED.into())
}

/// #7605: whether this daemon is a paired satellite: its operator allows at
/// least one hub to deliver. One row of a table that holds a handful.
const PAIRED_SATELLITE_SQL: &str =
    "SELECT EXISTS(SELECT 1 FROM satellite_inbound_policy WHERE kind='hub')";

/// A project manager appointed by a portfolio grant (`?1` project, `?2` seat
/// root, `?3` scope version) whose saved launch list is empty, so it inherits
/// that grant. With no live ancestor left the grant is gone: the seat fails
/// closed (`manager_ancestor_launch_gate`) and never inherits its host (#7605).
const DELEGATED_INHERITING_SEAT_SQL: &str = "SELECT EXISTS(
    SELECT 1 FROM manager_portfolio_appointments a
    JOIN harness_manager_v2_policies p ON p.project_id=?1
    WHERE a.target_ref='project:'||?1 AND a.state='appointed'
      AND a.session_id=?2 AND a.scope_version=?3
      AND p.manager_session_id=?2 AND p.scope_version=?3
      AND json_array_length(p.policy_json,'$.allowed_launches')=0
)";

impl Store {
    /// Whether `config` is a project manager a portfolio grant appointed with
    /// an empty (inheriting) launch list. Meaningful when it has no live
    /// ancestor: the grant it inherited is gone.
    pub(crate) fn delegated_inheriting_seat(
        &self,
        config: &rsi_common::harness_manager::HarnessManagerConfigV1,
    ) -> Result<bool> {
        let seat = rusqlite::params![
            config.project_id.to_string(),
            config.manager_session_id.to_string(),
            config.row_version
        ];
        Ok(self
            .conn
            .query_row(DELEGATED_INHERITING_SEAT_SQL, seat, |row| row.get(0))?)
    }

    /// #7605: what a seat with an empty launch list and no live ancestor
    /// inherits from this host's own providers; `None` when it inherits
    /// nothing. The daemon is a paired satellite, and no local restriction
    /// stands that the fallback would widen: the seat did not lose a
    /// delegating grant, its policy is not revoked, and the policy carries no
    /// provider grant (a seat bounded by a provider grant launches through
    /// that grant only, spent or not, #4925).
    ///
    /// #7659: the operator's restriction on the hub binds too. Where a hub
    /// pushed the project's policy, the newest push's journal row bounds the
    /// inherited set (`SatelliteInheritanceV1::resolve`): by the operator
    /// ceiling it recorded, else by the list it saved.
    pub(crate) fn satellite_seat_inherits_host(
        &self,
        config: &rsi_common::harness_manager::HarnessManagerConfigV1,
    ) -> Result<Option<SatelliteInheritanceV1>> {
        let paired: bool = self
            .conn
            .query_row(PAIRED_SATELLITE_SQL, [], |row| row.get(0))?;
        let open = (self.get_harness_manager_policy(config.project_id)?)
            .is_none_or(|policy| !policy.revoked && policy.policy.provider_grants.is_empty());
        if !paired || !open || self.delegated_inheriting_seat(config)? {
            return Ok(None);
        }
        let host = self.get_daemon_setting(HOST_LAUNCH_PROVIDERS_KEY)?;
        let pushed: Option<String> =
            (self.conn).query_row(HUB_PUSH_SQL, [config.project_id.to_string()], |r| r.get(0))?;
        Ok(Some(SatelliteInheritanceV1::of_saved(host, pushed)))
    }

    /// Effective launch-choice count per live manager seat (#1941), read from
    /// the saved policy and live ancestors only: no schema or authority change.
    /// A revoked or paused-out policy (its seat rotated away) is skipped.
    pub fn satellite_manager_launches(&self) -> Result<Vec<SatelliteManagerLaunchesV1>> {
        let mut rows = Vec::new();
        let mut after = None;
        'pages: loop {
            let page = self.manager_v2_projects_after(after, 32)?;
            let Some(last) = page.last().copied() else {
                break;
            };
            for project in page {
                if let Some(row) = self.satellite_manager_launch_row(project, false)? {
                    rows.push(row);
                }
                if rows.len() >= SATELLITE_MAX_MANAGER_LAUNCH_ROWS {
                    break 'pages;
                }
            }
            after = Some(last);
        }
        Ok(rows)
    }

    /// Every declared project, including vacant seats and absent policies.
    /// Kept separate from the legacy eight-row summary for old hub validators.
    pub fn satellite_manager_policies(&self) -> Result<Vec<SatelliteManagerLaunchesV1>> {
        let mut rows = Vec::new();
        for project in self.satellite_inbound_policy()?.scope_projects {
            if let Some(row) = self.satellite_manager_launch_row(project.0, true)? {
                rows.push(row);
            }
        }
        Ok(rows)
    }

    fn satellite_manager_launch_row(
        &self,
        project: uuid::Uuid,
        declared: bool,
    ) -> Result<Option<SatelliteManagerLaunchesV1>> {
        let policy = self.get_harness_manager_policy(project)?;
        let config = self.get_harness_manager_notice_config(project)?;
        if !declared && (policy.as_ref().is_none_or(|p| p.revoked) || config.is_none()) {
            return Ok(None);
        }
        let allowed = policy
            .as_ref()
            .map(|p| p.policy.allowed_launches.as_slice());
        let live_config = config
            .as_ref()
            .filter(|c| !c.is_revoked() && !policy.as_ref().is_some_and(|p| p.revoked));
        let launches = match live_config {
            Some(config) => self
                .manager_effective_launches(config, allowed.unwrap_or_default())?
                .len(),
            None => 0,
        };
        Ok(Some(SatelliteManagerLaunchesV1 {
            project_id: project,
            launches: u32::try_from(launches).unwrap_or(u32::MAX),
            manager_session_id: live_config.and_then(|c| c.current_session_id),
            scope_version: config.as_ref().map(|c| c.row_version),
            policy_version: Some(policy.as_ref().map_or(0, |p| p.row_version)),
            allowed_launches: Some(
                u32::try_from(allowed.unwrap_or_default().len()).unwrap_or(u32::MAX),
            ),
        }))
    }

    /// #2750: the project whose manager seat a hub's reseat names. The same
    /// gate as a policy push: an allowlisted hub, the declared address in the
    /// satellite's own inbound scope resolved to a live seat (a session
    /// root's rotation tip, or a project's current appointed manager), and
    /// that seat the project's appointed manager. A seat that is already a
    /// healthy successor passes here and is refused by the reseat plan.
    pub fn hub_manager_reseat_project(
        &self,
        wire: &rsi_common::manager_reseat::SatelliteManagerReseatRequestV1,
    ) -> Result<uuid::Uuid> {
        wire.validate()
            .map_err(|code| DaemonError::InvalidParam(code.into()))?;
        let scope = self.inbound_scope()?;
        if !scope.allows_hub(wire.hub_installation_id.0) {
            return Err(denied());
        }
        let seat = scope
            .seat_for_address(wire.request.remote_session_id.0)
            .ok_or_else(denied)?;
        let session = self
            .get_session(seat)?
            .filter(|s| !matches!(s.status, SessionStatus::Archived | SessionStatus::Deleted))
            .ok_or_else(denied)?;
        let (config, is_manager) = self
            .manager_config_for_caller(session.id)
            .map_err(|_| denied())?;
        if !is_manager || config.is_revoked() {
            return Err(denied());
        }
        Ok(config.project_id)
    }

    /// #3028: whether a hub has pushed a manager policy for `project`
    /// (`apply_hub_manager_policy` journals a `satellite_policy` event per push).
    pub(crate) fn project_policy_pushed_by_hub(&self, project: uuid::Uuid) -> Result<bool> {
        Ok(self
            .conn
            .query_row(POLICY_PUSHED_BY_HUB_SQL, [project.to_string()], |row| {
                row.get(0)
            })?)
    }

    pub fn apply_hub_manager_policy(
        &self,
        wire: &SatelliteManagerPolicyRequestV1,
    ) -> Result<SatelliteManagerPolicyReceiptV1> {
        // #6951: the allowance pair is judged after the replay lookup, so an
        // exact retry of a push an earlier build accepted (a count without its
        // window) still returns its stored receipt.
        wire.validate_shape()
            .map_err(|code| DaemonError::InvalidParam(code.into()))?;
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        // #1928: the same resolver as delivery, deploy and reports. The
        // declared address (a root or a project) resolves to its live seat.
        let scope = self.inbound_scope()?;
        let request = &wire.request;
        if !scope.allows_hub(wire.hub_installation_id.0) {
            return Err(denied());
        }
        let seat = scope
            .seat_for_address(request.remote_session_id.0)
            .ok_or_else(denied)?;
        let session = self
            .get_session(seat)?
            .filter(|s| !matches!(s.status, SessionStatus::Archived | SessionStatus::Deleted))
            .ok_or_else(denied)?;
        let (config, is_manager) = self
            .manager_config_for_caller(session.id)
            .map_err(|_| denied())?;
        if !is_manager || config.is_revoked() {
            return Err(denied());
        }
        // Namespace keys by the authenticated hub and sending seat. Hashing
        // keeps them bounded and prevents collisions with operator saves.
        let identity = serde_json::json!([
            wire.hub_installation_id,
            wire.sender_session_id,
            request.idempotency_key
        ]);
        let hash = super::super::harness_manager_v2::fingerprint(&identity)?;
        let key = format!("sat-policy:{hash}");
        // #7659: without the carried ceiling, which is the hub's state at
        // send time and no part of the caller's request.
        let payload = wire.replay_payload()?;
        // Receipts belong to the scope admitted by the original request. An
        // exact retry after a scope edit returns that outcome without writing
        // policy again; current inbound and manager authority still gate it.
        let mut replay_config = config.clone();
        replay_config.row_version = request.expected_scope_version;
        if let Some(replay) = self
            .manager_v2_replay(&replay_config, &key, &payload)
            .map_err(policy_error)?
        {
            return Ok(serde_json::from_value(replay)?);
        }
        wire.request
            .validate_allowance_received()
            .map_err(|code| DaemonError::InvalidParam(code.into()))?;
        let previous = self.get_harness_manager_policy(config.project_id)?;
        let revoked = previous.as_ref().is_some_and(|p| p.revoked);
        let version = previous.as_ref().map_or(0, |p| p.row_version);
        // Keep the original refusal precedence: a scope edit is stale even
        // when it revoked the policy; with a matching scope, revocation wins.
        if config.row_version != request.expected_scope_version
            || (!revoked && version != request.expected_policy_version)
        {
            let error = SatelliteManagerPolicyStaleV1 {
                actual_scope_version: Some(config.row_version),
                actual_policy_version: Some(version),
                allowed_launches: Some(
                    u32::try_from(
                        previous
                            .as_ref()
                            .map_or(0, |p| p.policy.allowed_launches.len()),
                    )
                    .unwrap_or(u32::MAX),
                ),
                manager_session_id: Some(session.id),
            }
            .rpc_error();
            return Err(DaemonError::StructuredRpc {
                rpc_code: error.code,
                message: error.message,
                data: error.data.unwrap_or_default(),
            });
        }
        if revoked {
            return Err(denied());
        }
        // #6951: a neither-push keeps the saved allowance; with no saved
        // policy there is none to keep. Judged on the actual state, after the
        // stale check, so a stale view of a saved seat is told the facts.
        if previous.is_none() {
            wire.request
                .require_allowance_without_saved_policy()
                .map_err(|code| DaemonError::InvalidParam(code.into()))?;
        }
        let mut policy = previous.map(|p| p.policy).unwrap_or_default();
        request.policy.apply(&mut policy);
        let result = self.configure_harness_manager_policy_in_tx(
            &tx,
            &ConfigureHarnessManagerPolicyRequestV2 {
                project_id: config.project_id,
                expected_scope_version: config.row_version,
                expected_policy_version: version,
                idempotency_key: format!("sat-save:{hash}"),
                policy,
            },
        )?;
        let receipt = SatelliteManagerPolicyReceiptV1 {
            hub_installation_id: wire.hub_installation_id,
            sender_session_id: wire.sender_session_id,
            config: result,
            deduplicated: false,
        };
        let value = serde_json::to_value(&receipt)?;
        // #7659: the journal row keeps the operator ceiling the push carried.
        self.manager_v2_event(
            &config,
            None,
            "satellite_policy",
            &key,
            receipt.config.row_version,
            &wire.journal(&value),
        )?;
        self.manager_v2_save_receipt(
            &config,
            None,
            receipt.config.row_version,
            "satellite_policy",
            &key,
            &payload,
            &value,
        )?;
        tx.commit()?;
        Ok(receipt)
    }
}
fn policy_error(error: DaemonError) -> DaemonError {
    match error {
        DaemonError::InvalidParam(code) if code == "manager_v2_idempotency_conflict" => {
            DaemonError::PolicyDenied(POLICY_KEY_CONFLICT.into())
        }
        other => other,
    }
}

#[cfg(test)]
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
mod plan_tests {
    use super::{HUB_PUSH_SQL, POLICY_PUSHED_BY_HUB_SQL, Store};

    /// #6522: the creation-cap raise path runs this probe in the per-minute
    /// `health_anomaly` pass under the Store lock. It must seek the
    /// `satellite_policy` partial index: no row matches on a hub, so any plan
    /// through the project's events reads every one of them (~96k pages).
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn hub_policy_probe_seeks_the_satellite_policy_index_and_never_scans_events() {
        let store = Store::open_in_memory().unwrap();
        let mut statement = store
            .conn
            .prepare(&format!("EXPLAIN QUERY PLAN {POLICY_PUSHED_BY_HUB_SQL}"))
            .unwrap();
        let lines = statement
            .query_map([rusqlite::types::Value::Null], |row| {
                row.get::<_, String>(3)
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        let joined = lines.join("\n");
        assert!(
            lines.iter().any(|line| line
                .contains("harness_manager_v2_events USING COVERING INDEX harness_manager_v2_events_satellite_policy")
                || line.contains("harness_manager_v2_events USING INDEX harness_manager_v2_events_satellite_policy")),
            "the hub policy probe must seek harness_manager_v2_events_satellite_policy:\n{joined}"
        );
        assert!(
            !lines
                .iter()
                .any(|line| line == "SCAN harness_manager_v2_events"),
            "the hub policy probe must not scan harness_manager_v2_events:\n{joined}"
        );
    }

    /// #7659: the newest-push read behind a satellite seat's inherited
    /// launches seeks the same partial index, for the same reason.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn newest_hub_push_read_seeks_the_satellite_policy_index_and_returns_one_row() {
        let store = Store::open_in_memory().unwrap();
        let mut statement = store
            .conn
            .prepare(&format!("EXPLAIN QUERY PLAN {HUB_PUSH_SQL}"))
            .unwrap();
        let lines = statement
            .query_map([rusqlite::types::Value::Null], |row| {
                row.get::<_, String>(3)
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        let joined = lines.join("\n");
        assert!(
            lines.iter().any(|line| line.contains(
                "harness_manager_v2_events USING INDEX harness_manager_v2_events_satellite_policy"
            )),
            "the newest-push read must seek harness_manager_v2_events_satellite_policy:\n{joined}"
        );
        // No push: one row holding NULL, never `QueryReturnedNoRows`.
        let none: Option<String> = store
            .conn
            .query_row(HUB_PUSH_SQL, [uuid::Uuid::new_v4().to_string()], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(none, None);
    }
}
