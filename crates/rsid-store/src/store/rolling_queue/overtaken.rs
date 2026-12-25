//! #4850: a claim never passes a queued entry silently.
//!
//! #8415: a batch fill, an expedited head (#3487) or a lane (#1224) can admit an entry ahead of an older `queued` one.
//! #4800: the claim records one `overtaken` event per passed entry in its own transaction, and `AgentListRollingQueue` shows the latest.

use super::*;
use rsi_common::rolling_queue::RollingQueueOvertakenV1;

/// The event kind a passed entry carries.
pub(super) const OVERTAKEN_EVENT: &str = "overtaken";

/// Why a claim passed a queued entry.
pub const OVERTAKEN_EXPEDITED: &str = "expedited";
pub const OVERTAKEN_OTHER_PROJECT: &str = "other_project";
pub const OVERTAKEN_OTHER_REPOSITORY: &str = "other_repository";
pub const OVERTAKEN_LANE: &str = "lane_not_disjoint";
pub const OVERTAKEN_PREPARING: &str = "awaiting_preparation";

/// One claim-window row as the claim saw it.
pub(super) struct WindowSeat {
    id: Uuid,
    /// Its FIFO position (a `resume_position=` marker, else its sequence).
    position: i64,
    expedited: bool,
    pending: bool,
    project: Option<String>,
    repository: String,
}

impl WindowSeat {
    pub(super) fn of(row: &EntryRow, repository: String) -> Self {
        Self {
            id: row.entry.id,
            position: row
                .resume
                .map_or(row.entry.sequence, |(position, _)| position),
            expedited: row.entry.expedite_reason.is_some(),
            pending: awaiting_preparation(&row.entry),
            project: row.project_id.clone(),
            repository,
        }
    }
}

/// The window entries the claimed batch passes, with the reason and the
/// members that passed each: every unclaimed seat with a claimed seat behind
/// it in FIFO order. `head` is the claimed batch's project and repository.
pub(super) fn passed(
    seats: &[WindowSeat],
    claimed: &[Uuid],
    head: (&Option<String>, &str),
    parallel_lane: bool,
) -> Vec<(Uuid, &'static str, Vec<Uuid>)> {
    let members: Vec<&WindowSeat> = seats
        .iter()
        .filter(|seat| claimed.contains(&seat.id))
        .collect();
    seats
        .iter()
        .filter(|seat| !claimed.contains(&seat.id))
        .filter_map(|seat| {
            let by: Vec<&WindowSeat> = members
                .iter()
                .copied()
                .filter(|member| member.position > seat.position)
                .collect();
            if by.is_empty() {
                return None;
            }
            let reason = if seat.pending {
                OVERTAKEN_PREPARING
            } else if !seat.expedited && by.iter().all(|member| member.expedited) {
                OVERTAKEN_EXPEDITED
            } else if seat.project != *head.0 {
                OVERTAKEN_OTHER_PROJECT
            } else if seat.repository != head.1 {
                OVERTAKEN_OTHER_REPOSITORY
            } else if parallel_lane {
                OVERTAKEN_LANE
            } else {
                "batch_admission"
            };
            Some((seat.id, reason, by.iter().map(|member| member.id).collect()))
        })
        .collect()
}

/// Record [`passed`] as `overtaken` events of `batch`.
pub(super) fn record(
    tx: &Transaction<'_>,
    batch: Uuid,
    passed: &[(Uuid, &'static str, Vec<Uuid>)],
    now: DateTime<Utc>,
) -> Result<()> {
    for (entry, reason, by) in passed {
        record_event(
            tx,
            batch,
            OVERTAKEN_EVENT,
            Some(*entry),
            Some(serde_json::json!({ "reason": reason, "passed_by": by })),
            now,
        )?;
    }
    Ok(())
}

/// The latest `overtaken` event of `entry` and how many it has.
pub(super) fn latest(
    conn: &rusqlite::Connection,
    entry: Uuid,
) -> Result<Option<RollingQueueOvertakenV1>> {
    let found = conn
        .query_row(
            "SELECT batch_id, json_extract(detail_json, '$.reason'), \
                    json_array_length(detail_json, '$.passed_by'), at, \
                    (SELECT count(*) FROM rolling_queue_events c \
                     WHERE c.entry_id = ?1 AND c.kind = 'overtaken') \
             FROM rolling_queue_events \
             WHERE entry_id = ?1 AND kind = 'overtaken' ORDER BY id DESC LIMIT 1",
            [entry.to_string()],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            },
        )
        .optional()?;
    Ok(
        found.map(|(batch, reason, by, at, count)| RollingQueueOvertakenV1 {
            count: u32::try_from(count).unwrap_or(u32::MAX),
            batch_id: Uuid::parse_str(&batch).ok(),
            reason: reason.unwrap_or_default(),
            passed_by: u32::try_from(by.unwrap_or(0)).unwrap_or(u32::MAX),
            at,
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seat(id: u128, position: i64, expedited: bool, project: &str, repo: &str) -> WindowSeat {
        WindowSeat {
            id: Uuid::from_u128(id),
            position,
            expedited,
            pending: false,
            project: Some(project.into()),
            repository: repo.into(),
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn every_entry_a_claim_passes_is_named_with_its_reason_4850() {
        // Window in admission order: expedited 10, then FIFO 1..5.
        let seats = [
            seat(10, 10, true, "rsi", "git:rsi"),
            seat(1, 1, false, "rsi", "git:rsi"),
            seat(2, 2, false, "aws", "git:aws"),
            seat(3, 3, false, "rsi", "git:rsi"),
            seat(4, 4, false, "rsi", "path:/gone"),
            seat(5, 5, false, "rsi", "git:rsi"),
            seat(6, 6, false, "rsi", "git:rsi"),
        ];
        let id = Uuid::from_u128;
        let head = (&Some("rsi".to_owned()), "git:rsi");
        // A batch of the expedited head, 1, 3 and 5 passes 2 (another project)
        // and 4 (another repository); 6 is passed only by the expedited head.
        let claimed = [id(10), id(1), id(3), id(5)];
        let passed = passed(&seats, &claimed, head, false);
        assert_eq!(
            passed
                .iter()
                .map(|(entry, reason, by)| (*entry, *reason, by.len()))
                .collect::<Vec<_>>(),
            [
                (id(2), OVERTAKEN_OTHER_PROJECT, 3),
                (id(4), OVERTAKEN_OTHER_REPOSITORY, 2),
                (id(6), OVERTAKEN_EXPEDITED, 1),
            ]
        );
        // A plain FIFO prefix passes nobody.
        assert!(super::passed(&seats[1..], &[id(1)], head, false).is_empty());
        // A lane member behind a same-family entry it skipped.
        let lane = super::passed(&seats[1..], &[id(3)], head, true);
        assert_eq!(lane[0].0, id(1));
        assert_eq!(lane[0].1, OVERTAKEN_LANE);
    }
}
