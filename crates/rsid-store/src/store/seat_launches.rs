//! #4288: a manager seat change keeps the successor's launch list.
//!
//! Every seat change of a project manager (a reseat, a global or satellite
//! manager's re-appointment, an operator appointment that saves a policy)
//! that would leave the successor's own `allowed_launches` empty while the
//! predecessor's live grant held some keeps that list and its caps
//! ([`ManagerPolicyV2::carry_seat_launches`]), and journals the carry as a
//! `seat_launches_carried` event so the change's receipt can say so. A
//! context-cap rotation and `succeed_manager` keep the appointment anchor and
//! scope version, so the saved policy stands as it is.

use super::Store;
use crate::error::Result;
use rsi_common::harness_manager::HarnessManagerConfigV1;
use rsi_common::harness_manager_v2::{
    HarnessManagerPolicyConfigV2, ManagerCapabilityV2, ManagerLaunchChoiceV2, ManagerPolicyV2,
    SEAT_CHANGE_NO_LAUNCHES, SeatLaunchInheritance, SeatLaunchesV1,
};
use rusqlite::{OptionalExtension, params};
use uuid::Uuid;

const CARRIED_KIND: &str = "seat_launches_carried";
const COMPARED_KIND: &str = "seat_capabilities_compared";
const POLICY_CHANGES_KIND: &str = "seat_policy_changes";

impl Store {
    /// The project's saved policy when it is a live grant: what a seat change
    /// may carry. Read before the scope save, which revokes it.
    pub(crate) fn seat_change_predecessor_policy(
        &self,
        project: Uuid,
    ) -> Result<Option<HarnessManagerPolicyConfigV2>> {
        Ok(self
            .get_harness_manager_policy(project)?
            .filter(|saved| !saved.revoked))
    }

    /// Carry `predecessor`'s launch list into `policy` when it names none,
    /// narrowed to `within` and to `policy`'s supplied caps (see
    /// [`ManagerPolicyV2::carry_seat_launches`]). Returns the predecessor's
    /// policy version when it carried.
    pub(crate) fn carry_seat_launches(
        predecessor: Option<&HarnessManagerPolicyConfigV2>,
        policy: &mut ManagerPolicyV2,
        within: Option<&[ManagerLaunchChoiceV2]>,
        inherit: SeatLaunchInheritance,
    ) -> Option<i64> {
        let predecessor = predecessor?;
        policy
            .carry_seat_launches(&predecessor.policy, within, inherit)
            .then_some(predecessor.row_version)
    }

    /// Journal a carry under the saved successor policy's version, in the
    /// caller's transaction.
    pub(crate) fn record_seat_launches_carried(
        &self,
        config: &HarnessManagerConfigV1,
        saved: &HarnessManagerPolicyConfigV2,
        carried_from: i64,
    ) -> Result<()> {
        let count = saved.policy.allowed_launches.len();
        tracing::info!(
            project_id = %config.project_id,
            successor = ?config.current_session_id,
            carried_from,
            allowed_launches = count,
            "manager seat change kept the predecessor's launch list"
        );
        self.manager_v2_event(
            config,
            None,
            CARRIED_KIND,
            &format!("seat-launches:{}", saved.row_version),
            saved.row_version,
            &serde_json::json!({
                "carried_from_policy_version": carried_from,
                "allowed_launches": count,
                "successor_session_id": config.current_session_id,
            }),
        )?;
        Ok(())
    }

    // #8733: journaled even when empty, so a replay can tell that from no comparison.
    pub(crate) fn record_seat_capabilities_compared(
        &self,
        config: &HarnessManagerConfigV1,
        saved: &HarnessManagerPolicyConfigV2,
        predecessor: &HarnessManagerPolicyConfigV2,
        appointment: Uuid,
    ) -> Result<i64> {
        let mut dropped = predecessor.policy.capabilities.clone();
        dropped.retain(|capability| !saved.policy.capabilities.contains(capability));
        self.manager_v2_event(
            config,
            None,
            COMPARED_KIND,
            &appointment.to_string(),
            saved.row_version,
            &serde_json::json!(dropped),
        )
    }

    pub fn seat_dropped_capabilities(
        &self,
        project: Uuid,
        appointment: Uuid,
    ) -> Result<Option<Vec<ManagerCapabilityV2>>> {
        let raw: Option<String> = self
            .conn
            .query_row(
                "SELECT payload_json FROM harness_manager_v2_events
                 WHERE project_id=?1 AND kind=?2 AND record_key=?3",
                params![project.to_string(), COMPARED_KIND, appointment.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        Ok(raw.map(|j| serde_json::from_str(&j)).transpose()?)
    }

    pub(crate) fn record_seat_policy_changes(
        &self,
        config: &HarnessManagerConfigV1,
        saved: &HarnessManagerPolicyConfigV2,
        predecessor: &HarnessManagerPolicyConfigV2,
        template: &ManagerPolicyV2,
        disjoint_launches: bool,
        appointment: Uuid,
    ) -> Result<()> {
        let before = serde_json::to_value(&predecessor.policy)?;
        let after = serde_json::to_value(&saved.policy)?;
        let mut fields: Vec<_> = before
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(key, value)| after.get(*key) != Some(*value))
            .map(|(key, _)| key.clone())
            .collect();
        for key in after.as_object().into_iter().flatten().map(|(key, _)| key) {
            if before.get(key).is_none() {
                fields.push(key.clone());
            }
        }
        let template = serde_json::to_value(template)?;
        for (key, value) in template.as_object().into_iter().flatten() {
            if !(key == "allowed_launches" && value.as_array().is_some_and(|list| list.is_empty()))
                && after.get(key) != Some(value)
                && !fields.contains(key)
            {
                fields.push(key.clone());
            }
        }
        if disjoint_launches && !fields.iter().any(|key| key == "allowed_launches") {
            fields.push("allowed_launches".to_string());
        }
        fields.sort();
        self.manager_v2_event(
            config,
            None,
            POLICY_CHANGES_KIND,
            &appointment.to_string(),
            saved.row_version,
            &serde_json::json!(fields),
        )?;
        Ok(())
    }

    /// #9071: read the policy field changes recorded for this appointment.
    pub fn seat_policy_changes(
        &self,
        project: Uuid,
        appointment: Uuid,
    ) -> Result<Option<Vec<String>>> {
        let raw: Option<String> = self.conn.query_row(
            "SELECT payload_json FROM harness_manager_v2_events WHERE project_id=?1 AND kind=?2 AND record_key=?3",
            params![project.to_string(), POLICY_CHANGES_KIND, appointment.to_string()],
            |row| row.get(0),
        ).optional()?;
        Ok(raw.map(|j| serde_json::from_str(&j)).transpose()?)
    }

    /// The receipt line for a seat change that left `saved` (or no policy).
    pub fn seat_launches_receipt(
        &self,
        saved: Option<&HarnessManagerPolicyConfigV2>,
    ) -> Result<SeatLaunchesV1> {
        let allowed = saved.map_or(0, |policy| policy.policy.allowed_launches.len());
        let carried = match saved {
            Some(policy) => self
                .conn
                .query_row(
                    "SELECT json_extract(payload_json,'$.carried_from_policy_version')
                     FROM harness_manager_v2_events
                     WHERE project_id=?1 AND kind=?2 AND row_version=?3
                     ORDER BY sequence DESC LIMIT 1",
                    params![
                        policy.project_id.to_string(),
                        CARRIED_KIND,
                        policy.row_version
                    ],
                    |row| row.get::<_, Option<i64>>(0),
                )
                .optional()?
                .flatten(),
            None => None,
        };
        Ok(SeatLaunchesV1 {
            allowed_launches: u32::try_from(allowed).unwrap_or(u32::MAX),
            carried_from_policy_version: carried,
            warning: (allowed == 0).then(|| SEAT_CHANGE_NO_LAUNCHES.to_owned()),
        })
    }
}

#[cfg(test)]
#[path = "seat_launches_tests.rs"]
mod tests;
