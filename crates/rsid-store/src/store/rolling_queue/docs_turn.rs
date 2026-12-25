//! #7942: one bounded docs-only batch takes a turn while no batch gates, never beside a code gate.

use super::*;

pub const DOCS_TURN_CLAIMED: &str = "docs_turn_claimed";
pub const DOCS_TURN_RETURNED: &str = "docs_turn_returned";
pub const OVERTAKEN_DOCS_TURN: &str = "docs_turn";
pub const DOCS_TURN_TAKEN: &str = "docs_turn_taken";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocsTurnSeat {
    pub docs_only: bool,
    pub touches_docs_tree: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocsTurnCandidate {
    pub source: String,
    pub checkout: String,
    pub eligible: bool,
}

pub(super) fn batch_is_docs_turn(tx: &Transaction<'_>, batch: Uuid) -> Result<bool> {
    Ok(tx
        .query_row(
            "SELECT 1 FROM rolling_queue_events WHERE batch_id=?1 AND kind=?2 LIMIT 1",
            params![batch.to_string(), DOCS_TURN_CLAIMED],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

fn took_a_turn(conn: &rusqlite::Connection, entry: Uuid) -> Result<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM rolling_queue_events WHERE entry_id=?1 AND kind IN (?2, ?3) LIMIT 1",
            params![entry.to_string(), DOCS_TURN_TAKEN, DOCS_TURN_RETURNED],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

fn turn_member(entry: &RollingQueueEntryV1) -> bool {
    entry.migration_version.is_none()
        && entry.gate == RollingQueueGate::Rsi
        && entry.cargo_selection.is_none()
        && entry.fixes_tests.is_empty()
        && entry
            .test_filters
            .iter()
            .all(|filter| entry.derived_test_filters.contains(filter))
        && entry.filters_state != Some(QueueFiltersState::Deriving)
        && entry.provisional_proof.is_none()
}

impl Store {
    pub fn rolling_queue_docs_turn_window(
        &self,
        limit: usize,
    ) -> Result<Option<Vec<DocsTurnCandidate>>> {
        let gating: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM rolling_queue_entries WHERE state='gating'",
            [],
            |row| row.get(0),
        )?;
        if gating > 0 {
            return Ok(None);
        }
        let mut statement = self.conn.prepare(&format!(
            "SELECT {ENTRY_COLUMNS} FROM rolling_queue_entries WHERE state='queued' \
             ORDER BY {QUEUED_ADMISSION_ORDER} LIMIT ?1"
        ))?;
        let rows =
            statement.query_map([limit.min(ROLLING_QUEUE_CLAIM_WINDOW) as i64], map_entry)?;
        let mut window = Vec::new();
        for row in rows {
            let row = row?;
            window.push(DocsTurnCandidate {
                eligible: turn_member(&row.entry) && !took_a_turn(&self.conn, row.entry.id)?,
                source: row.entry.source_commit,
                checkout: row.repo_path,
            });
        }
        Ok(Some(window))
    }

    pub fn rolling_queue_docs_turn_gating(&self) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM rolling_queue_entries e JOIN rolling_queue_events v \
             ON v.entry_id=e.id AND v.kind=?1 AND v.batch_id=e.batch_id WHERE e.state='gating')",
            [DOCS_TURN_TAKEN],
            |row| row.get(0),
        )?)
    }

    pub fn rolling_queue_last_batch_was_docs_turn(&self) -> Result<bool> {
        Ok(self
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM rolling_queue_events WHERE kind=?1 AND batch_id=\
                 (SELECT id FROM rolling_queue_batches WHERE speculative_of_batch_id IS NULL \
                 ORDER BY rowid DESC LIMIT 1))",
                [DOCS_TURN_CLAIMED],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or(false))
    }

    pub fn claim_rolling_queue_docs_turn<'a>(
        &self,
        now: DateTime<Utc>,
        max: usize,
        tip: &str,
        repository_of: &dyn Fn(&str) -> String,
        seat_of: &dyn Fn(&str) -> Option<&'a DocsTurnSeat>,
    ) -> Result<Option<ClaimedQueueBatch>> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let gating: i64 = tx.query_row(
            "SELECT COUNT(*) FROM rolling_queue_entries WHERE state='gating'",
            [],
            |row| row.get(0),
        )?;
        if max == 0 || gating > 0 {
            return Ok(None);
        }
        let mut window = Vec::new();
        {
            let mut statement = tx.prepare(&format!(
                "SELECT {ENTRY_COLUMNS} FROM rolling_queue_entries WHERE state='queued' \
                 ORDER BY {QUEUED_ADMISSION_ORDER} LIMIT ?1"
            ))?;
            for row in statement.query_map([ROLLING_QUEUE_CLAIM_WINDOW as i64], map_entry)? {
                window.push(row?);
            }
        }
        let Some(head) = window.first() else {
            return Ok(None);
        };
        let family = (head.project_id.clone(), repository_of(&head.repo_path));
        let seats: Vec<overtaken::WindowSeat> = window
            .iter()
            .map(|row| overtaken::WindowSeat::of(row, repository_of(&row.repo_path)))
            .collect();
        let mut members = Vec::new();
        let mut repo_paths = Vec::new();
        let mut passable: Vec<(Uuid, String)> = Vec::new();
        let mut passed_count = 0;
        let mut ended = None;
        for row in window {
            if members.len() == max {
                break;
            }
            if row.project_id != family.0 {
                ended = Some(QueueFillStop::OtherProject);
                break;
            }
            let Some(seat) = seat_of(&row.entry.source_commit)
                .filter(|_| repository_of(&row.repo_path) == family.1)
            else {
                ended = Some(QueueFillStop::DocsTurn);
                break;
            };
            let qualifies = seat.docs_only
                && turn_member(&row.entry)
                && !took_a_turn(&tx, row.entry.id)?
                && (members.is_empty() || batch_admits(&members, &row.entry));
            if qualifies {
                repo_paths.push(row.repo_path);
                members.push(row.entry);
                passed_count = passable.len();
            } else if seat.touches_docs_tree {
                ended = Some(QueueFillStop::DocsTurn);
                break;
            } else {
                passable.push((row.entry.id, row.entry.source_commit));
            }
        }
        if members.is_empty() {
            return Ok(None);
        }
        let stop = fill_stop(&members, max, ended);
        passable.truncate(passed_count);
        let (passed_ids, passed_sources): (Vec<Uuid>, Vec<String>) = passable.into_iter().unzip();
        let ids: Vec<Uuid> = members.iter().map(|entry| entry.id).collect();
        let Some(batch_id) = insert_gating_batch(&tx, &family.0, &mut members, now)? else {
            return Ok(None);
        };
        record_event(
            &tx,
            batch_id,
            DOCS_TURN_CLAIMED,
            None,
            Some(serde_json::json!({ "tip": tip, "members": ids, "passed": passed_ids })),
            now,
        )?;
        for id in &ids {
            record_event(&tx, batch_id, DOCS_TURN_TAKEN, Some(*id), None, now)?;
        }
        let passed: Vec<(Uuid, &'static str, Vec<Uuid>)> =
            overtaken::passed(&seats, &ids, (&family.0, &family.1), false)
                .into_iter()
                .map(|(entry, _, by)| (entry, OVERTAKEN_DOCS_TURN, by))
                .collect();
        overtaken::record(&tx, batch_id, &passed, now)?;
        tx.commit_noting_queue_board(members.iter().map(|entry| entry.id))?;
        Ok(Some(ClaimedQueueBatch {
            batch_id,
            repo_path: repo_paths[0].clone(),
            repo_paths,
            entries: members,
            parallel_lane: false,
            docs_turn: true,
            docs_turn_passed: passed_sources,
            overtaken: passed
                .into_iter()
                .map(|(entry, reason, _)| (entry, reason))
                .collect(),
            fill_stop: stop,
        }))
    }

    pub fn return_docs_turn_entries(
        &self,
        batch_id: Uuid,
        ids: &[Uuid],
        detail: &serde_json::Value,
        now: DateTime<Utc>,
    ) -> Result<Vec<Uuid>> {
        self.requeue_open_batch_entries(batch_id, ids, DOCS_TURN_RETURNED, detail, now)
    }
}

pub const DOCS_TURN_HELD: &str = "docs_turn_held";
pub const DOCS_TURN_HOLD_CLEARED: &str = "docs_turn_hold_cleared";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocsTurnHold {
    pub entry: Uuid,
    pub project_id: Option<Uuid>,
    pub detail: String,
    pub since: String,
}

const GATING_TURN_ENTRIES: &str = "SELECT e.id, e.batch_id, e.project_id FROM rolling_queue_entries e \
     JOIN rolling_queue_events v ON v.entry_id=e.id AND v.kind='docs_turn_taken' \
     AND v.batch_id=e.batch_id WHERE e.state='gating' ORDER BY e.sequence";

fn gating_turn_entries(conn: &rusqlite::Connection) -> Result<Vec<(Uuid, Uuid, Option<Uuid>)>> {
    let mut statement = conn.prepare(GATING_TURN_ENTRIES)?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, Option<String>>(2)?,
        ))
    })?;
    let mut entries = Vec::new();
    for row in rows {
        let (entry, batch, project) = row?;
        entries.push((
            parse_uuid(&entry)?,
            parse_uuid(&batch)?,
            project.as_deref().map(parse_uuid).transpose()?,
        ));
    }
    Ok(entries)
}

fn latest_hold(
    conn: &rusqlite::Connection,
    entry: Uuid,
    batch: Uuid,
) -> Result<Option<(String, String)>> {
    let found = conn
        .query_row(
            "SELECT kind, json_extract(detail_json, '$.detail'), \
                    (SELECT min(s.at) FROM rolling_queue_events s WHERE s.entry_id=?1 \
                     AND s.batch_id=?2 AND s.kind=?3 AND s.id > coalesce((SELECT max(c.id) \
                     FROM rolling_queue_events c WHERE c.entry_id=?1 AND c.batch_id=?2 \
                     AND c.kind=?4), 0)) \
             FROM rolling_queue_events WHERE entry_id=?1 AND batch_id=?2 AND kind IN (?3, ?4) \
             ORDER BY id DESC LIMIT 1",
            params![
                entry.to_string(),
                batch.to_string(),
                DOCS_TURN_HELD,
                DOCS_TURN_HOLD_CLEARED
            ],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .optional()?;
    Ok(found.and_then(|(kind, detail, since)| {
        (kind == DOCS_TURN_HELD).then(|| (detail.unwrap_or_default(), since.unwrap_or_default()))
    }))
}

pub(super) fn held_detail(
    conn: &rusqlite::Connection,
    entry: &AgentRollingQueueEntryV1,
) -> Result<Option<String>> {
    if entry.state != RollingQueueEntryState::Gating {
        return Ok(None);
    }
    let Some(batch) = entry.batch_id else {
        return Ok(None);
    };
    Ok(
        latest_hold(conn, entry.id, batch)?
            .map(|(detail, since)| format!("{detail} since={since}")),
    )
}

impl Store {
    pub fn hold_rolling_queue_docs_turn(
        &self,
        detail: &str,
        now: DateTime<Utc>,
    ) -> Result<Vec<Uuid>> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let mut changed = Vec::new();
        for (entry, batch, _) in gating_turn_entries(&tx)? {
            if latest_hold(&tx, entry, batch)?.is_some_and(|(held, _)| held == detail) {
                continue;
            }
            record_event(
                &tx,
                batch,
                DOCS_TURN_HELD,
                Some(entry),
                Some(serde_json::json!({ "detail": detail })),
                now,
            )?;
            changed.push(entry);
        }
        tx.commit_noting_queue_board(changed.iter().copied())?;
        Ok(changed)
    }

    pub fn release_rolling_queue_docs_turn_hold(&self, now: DateTime<Utc>) -> Result<Vec<Uuid>> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let mut changed = Vec::new();
        for (entry, batch, _) in gating_turn_entries(&tx)? {
            if latest_hold(&tx, entry, batch)?.is_some() {
                record_event(&tx, batch, DOCS_TURN_HOLD_CLEARED, Some(entry), None, now)?;
                changed.push(entry);
            }
        }
        tx.commit_noting_queue_board(changed.iter().copied())?;
        Ok(changed)
    }

    pub fn rolling_queue_docs_turn_holds(&self) -> Result<Vec<DocsTurnHold>> {
        let mut holds = Vec::new();
        for (entry, batch, project_id) in gating_turn_entries(&self.conn)? {
            if let Some((detail, since)) = latest_hold(&self.conn, entry, batch)? {
                holds.push(DocsTurnHold {
                    entry,
                    project_id,
                    detail,
                    since,
                });
            }
        }
        Ok(holds)
    }

    pub fn overlay_rolling_queue_docs_turn_holds(
        &self,
        entries: &mut [(RollingQueueEntryV1, String)],
    ) -> Result<()> {
        let holds = self.rolling_queue_docs_turn_holds()?;
        for (entry, _) in entries.iter_mut() {
            if entry.state != RollingQueueEntryState::Gating || entry.outcome.is_some() {
                continue;
            }
            if let Some(hold) = holds.iter().find(|hold| hold.entry == entry.id) {
                entry.outcome = Some(RollingQueueOutcome {
                    detail: Some(format!("{} since={}", hold.detail, hold.since)),
                    ..Default::default()
                });
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "docs_turn_tests.rs"]
mod tests;
