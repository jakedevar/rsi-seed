// #8514: receiver inbox keyed by (hub installation, attempt id); the work stays in session, job and source rows.

use super::Store;
use crate::error::{DaemonError, Result};
use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReceiverInboxState {
    Offered,
    Bound,
    OutcomeRecorded,
    Acknowledged,
}

impl ReceiverInboxState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Offered => "offered",
            Self::Bound => "bound",
            Self::OutcomeRecorded => "outcome_recorded",
            Self::Acknowledged => "acknowledged",
        }
    }

    fn parse(value: &str) -> Result<Self> {
        match value {
            "offered" => Ok(Self::Offered),
            "bound" => Ok(Self::Bound),
            "outcome_recorded" => Ok(Self::OutcomeRecorded),
            "acknowledged" => Ok(Self::Acknowledged),
            other => Err(DaemonError::Store(format!(
                "invalid satellite receiver inbox state {other}"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReceiverOutcome {
    Succeeded,
    Failed,
    Cancelled,
}

impl ReceiverOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    fn parse(value: &str) -> Result<Self> {
        match value {
            "succeeded" => Ok(Self::Succeeded),
            "failed" => Ok(Self::Failed),
            "cancelled" => Ok(Self::Cancelled),
            other => Err(DaemonError::Store(format!(
                "invalid satellite receiver inbox outcome {other}"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiverInboxRow {
    pub hub_installation_id: Uuid,
    pub attempt_id: Uuid,
    pub request_fingerprint: String,
    pub local_project_id: Uuid,
    pub local_session_id: Option<Uuid>,
    pub state: ReceiverInboxState,
    pub receipt_sequence: i64,
    pub outcome: Option<ReceiverOutcome>,
    pub outcome_detail: Option<String>,
    pub offered_at: DateTime<Utc>,
    pub bound_at: Option<DateTime<Utc>>,
    pub outcome_at: Option<DateTime<Utc>>,
    pub acknowledged_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiverOffer {
    pub row: ReceiverInboxRow,
    pub created: bool,
}

const COLUMNS: &str = "hub_installation_id,attempt_id,request_fingerprint,local_project_id,
    local_session_id,state,receipt_sequence,outcome,outcome_detail,offered_at,bound_at,
    outcome_at,acknowledged_at";

const MAX_OUTCOME_DETAIL_BYTES: usize = 4096;

fn stamp(now: DateTime<Utc>) -> String {
    now.to_rfc3339_opts(SecondsFormat::Nanos, true)
}

fn parse_uuid(value: &str) -> Result<Uuid> {
    Uuid::parse_str(value)
        .map_err(|_| DaemonError::Store("invalid satellite receiver inbox id".into()))
}

fn parse_time(value: &str) -> Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .map(|time| time.with_timezone(&Utc))
        .map_err(|_| DaemonError::Store("invalid satellite receiver inbox time".into()))
}

fn optional_uuid(value: Option<String>) -> Result<Option<Uuid>> {
    value.map(|text| parse_uuid(&text)).transpose()
}

fn optional_time(value: Option<String>) -> Result<Option<DateTime<Utc>>> {
    value.map(|text| parse_time(&text)).transpose()
}

fn refused(reason: &str) -> DaemonError {
    DaemonError::Store(format!("satellite receiver inbox refused: {reason}"))
}

type RawRow = (
    String,
    String,
    String,
    String,
    Option<String>,
    String,
    i64,
    Option<String>,
    Option<String>,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
);

fn raw_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawRow> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
        row.get(8)?,
        row.get(9)?,
        row.get(10)?,
        row.get(11)?,
        row.get(12)?,
    ))
}

fn decode_row(
    (
        hub,
        attempt,
        fingerprint,
        project,
        session,
        state,
        sequence,
        outcome,
        detail,
        offered,
        bound,
        recorded,
        acknowledged,
    ): RawRow,
) -> Result<ReceiverInboxRow> {
    Ok(ReceiverInboxRow {
        hub_installation_id: parse_uuid(&hub)?,
        attempt_id: parse_uuid(&attempt)?,
        request_fingerprint: fingerprint,
        local_project_id: parse_uuid(&project)?,
        local_session_id: optional_uuid(session)?,
        state: ReceiverInboxState::parse(&state)?,
        receipt_sequence: sequence,
        outcome: outcome
            .map(|text| ReceiverOutcome::parse(&text))
            .transpose()?,
        outcome_detail: detail,
        offered_at: parse_time(&offered)?,
        bound_at: optional_time(bound)?,
        outcome_at: optional_time(recorded)?,
        acknowledged_at: optional_time(acknowledged)?,
    })
}

fn read_row(connection: &Connection, hub: Uuid, attempt: Uuid) -> Result<Option<ReceiverInboxRow>> {
    connection
        .query_row(
            &format!(
                "SELECT {COLUMNS} FROM satellite_receiver_inbox
                 WHERE hub_installation_id=?1 AND attempt_id=?2"
            ),
            params![hub.to_string(), attempt.to_string()],
            raw_row,
        )
        .optional()?
        .map(decode_row)
        .transpose()
}

fn project_rows(connection: &Connection, project: Uuid) -> Result<Vec<ReceiverInboxRow>> {
    let mut statement = connection.prepare(&format!(
        "SELECT {COLUMNS} FROM satellite_receiver_inbox
         WHERE local_project_id=?1 ORDER BY hub_installation_id,receipt_sequence"
    ))?;
    let raw = statement
        .query_map([project.to_string()], raw_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    raw.into_iter().map(decode_row).collect()
}

fn require_row(connection: &Connection, hub: Uuid, attempt: Uuid) -> Result<ReceiverInboxRow> {
    read_row(connection, hub, attempt)?
        .ok_or_else(|| refused("no offer is recorded for this hub installation and attempt"))
}

fn valid_fingerprint(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn begin(store: &Store) -> Result<Transaction<'_>> {
    Ok(Transaction::new_unchecked(
        &store.conn,
        TransactionBehavior::Immediate,
    )?)
}

#[rsid_store_ext::store_ext(ReceiverInboxStore)]
impl Store {
    pub fn satellite_receiver_inbox_row(
        &self,
        hub_installation_id: Uuid,
        attempt_id: Uuid,
    ) -> Result<Option<ReceiverInboxRow>> {
        read_row(&self.conn, hub_installation_id, attempt_id)
    }

    pub fn satellite_receiver_inbox_rows_for_project(
        &self,
        local_project_id: Uuid,
    ) -> Result<Vec<ReceiverInboxRow>> {
        project_rows(&self.conn, local_project_id)
    }

    pub fn offer_satellite_receiver_attempt(
        &self,
        hub_installation_id: Uuid,
        attempt_id: Uuid,
        request_fingerprint: &str,
        local_project_id: Uuid,
        now: DateTime<Utc>,
    ) -> Result<ReceiverOffer> {
        if !valid_fingerprint(request_fingerprint) {
            return Err(refused(
                "the request fingerprint is not 64 lowercase hex digits",
            ));
        }
        let tx = begin(self)?;
        if let Some(row) = read_row(&tx, hub_installation_id, attempt_id)? {
            return same_fingerprint(row, request_fingerprint);
        }
        let hub = hub_installation_id.to_string();
        let sequence: i64 = tx.query_row(
            "SELECT COALESCE(MAX(receipt_sequence),0)+1 FROM satellite_receiver_inbox
             WHERE hub_installation_id=?1",
            [&hub],
            |row| row.get(0),
        )?;
        tx.execute(
            "INSERT INTO satellite_receiver_inbox
             (hub_installation_id,attempt_id,request_fingerprint,local_project_id,state,
              receipt_sequence,offered_at)
             VALUES(?1,?2,?3,?4,'offered',?5,?6)",
            params![
                hub,
                attempt_id.to_string(),
                request_fingerprint,
                local_project_id.to_string(),
                sequence,
                stamp(now),
            ],
        )?;
        let row = require_row(&tx, hub_installation_id, attempt_id)?;
        tx.commit()?;
        Ok(ReceiverOffer { row, created: true })
    }

    pub fn bind_satellite_receiver_session(
        &self,
        hub_installation_id: Uuid,
        attempt_id: Uuid,
        local_session_id: Uuid,
        now: DateTime<Utc>,
    ) -> Result<ReceiverInboxRow> {
        let tx = begin(self)?;
        let row = require_row(&tx, hub_installation_id, attempt_id)?;
        if row.local_session_id == Some(local_session_id) {
            return Ok(row);
        }
        if row.state != ReceiverInboxState::Offered {
            return Err(refused("the attempt is no longer open for a session"));
        }
        tx.execute(
            "UPDATE satellite_receiver_inbox
             SET local_session_id=?3,state='bound',bound_at=?4
             WHERE hub_installation_id=?1 AND attempt_id=?2 AND state='offered'",
            params![
                hub_installation_id.to_string(),
                attempt_id.to_string(),
                local_session_id.to_string(),
                stamp(now),
            ],
        )?;
        let bound = require_row(&tx, hub_installation_id, attempt_id)?;
        tx.commit()?;
        Ok(bound)
    }

    pub fn record_satellite_receiver_outcome(
        &self,
        hub_installation_id: Uuid,
        attempt_id: Uuid,
        outcome: ReceiverOutcome,
        detail: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<ReceiverInboxRow> {
        if detail.is_some_and(|text| text.is_empty() || text.len() > MAX_OUTCOME_DETAIL_BYTES) {
            return Err(refused("the outcome detail is empty or too long"));
        }
        let tx = begin(self)?;
        let row = require_row(&tx, hub_installation_id, attempt_id)?;
        if row.outcome.is_some() {
            return same_outcome(row, outcome, detail);
        }
        if outcome == ReceiverOutcome::Succeeded && row.local_session_id.is_none() {
            return Err(refused(
                "no session ran, so the attempt cannot have succeeded",
            ));
        }
        tx.execute(
            "UPDATE satellite_receiver_inbox
             SET state='outcome_recorded',outcome=?3,outcome_detail=?4,outcome_at=?5
             WHERE hub_installation_id=?1 AND attempt_id=?2 AND state IN ('offered','bound')",
            params![
                hub_installation_id.to_string(),
                attempt_id.to_string(),
                outcome.as_str(),
                detail,
                stamp(now),
            ],
        )?;
        let recorded = require_row(&tx, hub_installation_id, attempt_id)?;
        tx.commit()?;
        Ok(recorded)
    }

    pub fn acknowledge_satellite_receiver_attempt(
        &self,
        hub_installation_id: Uuid,
        attempt_id: Uuid,
        now: DateTime<Utc>,
    ) -> Result<ReceiverInboxRow> {
        let tx = begin(self)?;
        let row = require_row(&tx, hub_installation_id, attempt_id)?;
        if row.state == ReceiverInboxState::Acknowledged {
            return Ok(row);
        }
        if row.state != ReceiverInboxState::OutcomeRecorded {
            return Err(refused(
                "the attempt has no recorded outcome to acknowledge",
            ));
        }
        tx.execute(
            "UPDATE satellite_receiver_inbox SET state='acknowledged',acknowledged_at=?3
             WHERE hub_installation_id=?1 AND attempt_id=?2 AND state='outcome_recorded'",
            params![
                hub_installation_id.to_string(),
                attempt_id.to_string(),
                stamp(now),
            ],
        )?;
        let acknowledged = require_row(&tx, hub_installation_id, attempt_id)?;
        tx.commit()?;
        Ok(acknowledged)
    }
}

fn same_fingerprint(row: ReceiverInboxRow, fingerprint: &str) -> Result<ReceiverOffer> {
    if row.request_fingerprint != fingerprint {
        return Err(refused(
            "the attempt is already recorded with a different request fingerprint",
        ));
    }
    Ok(ReceiverOffer {
        row,
        created: false,
    })
}

fn same_outcome(
    row: ReceiverInboxRow,
    outcome: ReceiverOutcome,
    detail: Option<&str>,
) -> Result<ReceiverInboxRow> {
    if row.outcome != Some(outcome) || row.outcome_detail.as_deref() != detail {
        return Err(refused(
            "the attempt already has a different recorded outcome",
        ));
    }
    Ok(row)
}

#[cfg(test)]
#[path = "satellite_receiver_inbox_tests.rs"]
mod tests;
