//! #1058 (hub #7194): which hub Issue a satellite may name in an ENQUEUE report.
//!
//! A satellite numbers its own Issues in the same space as the hub's, so the
//! `issue=#N` of a report is a claim, not a fact: the laptop reported its local
//! #1016 for a commit and an open hub #1016 would have been closed by the wrong
//! landing. The intake keeps the number only when hub #N is Open or InProgress,
//! not archived, and linked to the reporting peer:
//!
//! 1. the Issue's `assignee` names the peer (`satellite:<label>`, see
//!    [`assignee_names_peer`]), or
//! 2. the hub sent that Issue to the peer: a `sent` satellite message of the
//!    peer, from a session of the intake's project, carries a snapshot of it that
//!    the snapshot renderer itself emitted (`issue_refs`, [`snapshot_issue_numbers`]).
//!
//! Otherwise the number is dropped: the report is enqueued untagged and the
//! satellite is told ([`rsi_common::satellite_intake::issue_tag_note`]).
//!
//! The message link is read back out of the stored payload (no typed table; a
//! later follow-up if the hub wants one), which is sound only because nothing but
//! the renderer can write a fence line (`neutralize_issue_text` on every Issue
//! text and on the sender's message) and the reader takes only whole,
//! self-consistent snapshots (`rsi_common::satellite_issue_snapshot`).
//!
//! Free functions over a borrowed connection, so the store (which keeps its code
//! under the crate-size ceiling) only calls them. They read the `issues`,
//! `satellite_peers`, `satellite_messages` and `sessions` tables.

use rsi_common::satellite_dispatch::SATELLITE_ISSUE_SNAPSHOT_FENCE;
use rsi_common::satellite_intake::{
    DroppedIssueClaimV1, IssueTagDropV1, IssueTagDropsV1, SatelliteEnqueueClaimV1,
    assignee_names_peer,
};
use rsi_common::satellite_issue_snapshot::{SNAPSHOT_HEADER_OPEN, snapshot_issue_numbers};
use rusqlite::{Connection, OptionalExtension, Result, params};
use uuid::Uuid;

/// Snapshots read back per intake claim, newest first.
const SNAPSHOT_MESSAGES_READ: i64 = 32;

/// What the intake does with one hub Issue number a satellite named.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssueTagVerdict {
    /// An open hub Issue linked to the peer: the tag is kept.
    Linked,
    /// The tag is dropped and the report enqueued untagged.
    Dropped(IssueTagDropV1),
}

/// Gate both hub Issue numbers of an ENQUEUE `claim` (`issue` and `fixes_issue`)
/// for `peer_id`: the effective `(issue, fixes_issue)` the intake row keeps and
/// the claims it dropped. `fixes_tests` names tests, not an Issue, and is left
/// as claimed.
///
/// # Errors
/// A failed read of the tables above.
pub fn gate_enqueue_issue_claims(
    conn: &Connection,
    project_id: Uuid,
    peer_id: Uuid,
    claim: &SatelliteEnqueueClaimV1,
) -> Result<(Option<i64>, Option<i64>, IssueTagDropsV1)> {
    let gate = |claimed: Option<i64>| -> Result<(Option<i64>, Option<DroppedIssueClaimV1>)> {
        let Some(number) = claimed else {
            return Ok((None, None));
        };
        Ok(
            match issue_tag_verdict(conn, project_id, peer_id, number)? {
                IssueTagVerdict::Linked => (Some(number), None),
                IssueTagVerdict::Dropped(dropped) => (
                    None,
                    Some(DroppedIssueClaimV1 {
                        claimed: number,
                        dropped,
                    }),
                ),
            },
        )
    };
    let (issue, issue_drop) = gate(claim.issue)?;
    let (fixes_issue, fixes_drop) = gate(claim.fixes_issue)?;
    let drops = IssueTagDropsV1 {
        issue: issue_drop,
        fixes_issue: fixes_drop,
    };
    Ok((issue, fixes_issue, drops))
}

/// The verdict on one hub Issue number a satellite `peer_id` named in an ENQUEUE
/// report of `project_id`: kept only for an Open or InProgress, unarchived hub
/// Issue linked to the peer (module docs). Read-only.
///
/// # Errors
/// A failed read of the tables above.
pub fn issue_tag_verdict(
    conn: &Connection,
    project_id: Uuid,
    peer_id: Uuid,
    number: i64,
) -> Result<IssueTagVerdict> {
    let issue = conn
        .query_row(
            "SELECT status, archived_at IS NOT NULL, assignee FROM issues
             WHERE project_id=?1 AND display_number=?2",
            params![project_id.to_string(), number],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, bool>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .optional()?;
    let Some((status, archived, assignee)) = issue else {
        return Ok(IssueTagVerdict::Dropped(IssueTagDropV1::NotFound));
    };
    if archived || !matches!(status.as_str(), "Open" | "InProgress") {
        return Ok(IssueTagVerdict::Dropped(IssueTagDropV1::Closed));
    }
    if issue_is_linked_to_peer(conn, project_id, peer_id, number, assignee.as_deref())? {
        return Ok(IssueTagVerdict::Linked);
    }
    Ok(IssueTagVerdict::Dropped(IssueTagDropV1::NotLinked))
}

fn issue_is_linked_to_peer(
    conn: &Connection,
    project_id: Uuid,
    peer_id: Uuid,
    number: i64,
    assignee: Option<&str>,
) -> Result<bool> {
    let label: Option<String> = conn
        .query_row(
            "SELECT label FROM satellite_peers WHERE id=?1",
            [peer_id.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    let assigned = matches!(
        (label.as_deref(), assignee),
        (Some(label), Some(assignee)) if assignee_names_peer(assignee, label)
    );
    if assigned {
        return Ok(true);
    }
    peer_was_sent_issue(conn, project_id, peer_id, number)
}

/// Whether a delivered (`sent`) message to `peer_id` from a session of
/// `project_id` carries a renderer-emitted snapshot of hub Issue `number`. A
/// queued, failed or expired message may never have arrived; another peer's or
/// another project's message links nothing.
fn peer_was_sent_issue(
    conn: &Connection,
    project_id: Uuid,
    peer_id: Uuid,
    number: i64,
) -> Result<bool> {
    let needle = format!("{SATELLITE_ISSUE_SNAPSHOT_FENCE}{number}{SNAPSHOT_HEADER_OPEN}");
    let mut statement = conn.prepare(
        "SELECT m.payload FROM satellite_messages m
         JOIN sessions s ON s.id=m.owner_session_id
         WHERE m.peer_id=?1 AND m.state='sent' AND s.project_id=?2
           AND instr(m.payload, ?3)>0
         ORDER BY m.created_at DESC, m.id LIMIT ?4",
    )?;
    let payloads = statement
        .query_map(
            params![
                peer_id.to_string(),
                project_id.to_string(),
                needle,
                SNAPSHOT_MESSAGES_READ
            ],
            |row| row.get::<_, String>(0),
        )?
        .collect::<Result<Vec<_>>>()?;
    Ok(payloads
        .iter()
        .any(|payload| snapshot_issue_numbers(payload).contains(&number)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsi_common::satellite_intake::parse_enqueue_claim;

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
    const LABEL: &str = "arch-laptop";

    /// The minimal slice of the hub schema the gate reads.
    struct Hub {
        conn: Connection,
        project: Uuid,
        peer: Uuid,
        sender: Uuid,
    }

    fn hub() -> Hub {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE issues (project_id TEXT, display_number INTEGER, status TEXT,
                                  archived_at TEXT, assignee TEXT);
             CREATE TABLE satellite_peers (id TEXT PRIMARY KEY, label TEXT);
             CREATE TABLE sessions (id TEXT PRIMARY KEY, project_id TEXT);
             CREATE TABLE satellite_messages (id TEXT, owner_session_id TEXT, peer_id TEXT,
                                              payload TEXT, created_at TEXT, state TEXT);",
        )
        .unwrap();
        let hub = Hub {
            conn,
            project: Uuid::new_v4(),
            peer: Uuid::new_v4(),
            sender: Uuid::new_v4(),
        };
        hub.conn
            .execute(
                "INSERT INTO satellite_peers VALUES(?1,?2)",
                params![hub.peer.to_string(), LABEL],
            )
            .unwrap();
        hub.conn
            .execute(
                "INSERT INTO sessions VALUES(?1,?2)",
                params![hub.sender.to_string(), hub.project.to_string()],
            )
            .unwrap();
        hub
    }

    fn issue(hub: &Hub, number: i64, status: &str, archived: bool, assignee: Option<&str>) {
        hub.conn
            .execute(
                "INSERT INTO issues VALUES(?1,?2,?3,?4,?5)",
                params![
                    hub.project.to_string(),
                    number,
                    status,
                    archived.then_some("2026-11-16T00:00:00.000000000Z"),
                    assignee
                ],
            )
            .unwrap();
    }

    /// A snapshot as the renderer writes it (the body `abc` has the FIPS 180-2
    /// SHA-256 vector `ba7816bf8f01cfea...`).
    fn snapshot(number: i64) -> String {
        format!(
            "{SATELLITE_ISSUE_SNAPSHOT_FENCE}{number}{SNAPSHOT_HEADER_OPEN}Open; priority 3; labels: kaizen; body 3 bytes, sha256 ba7816bf8f01cfea) ---\nTitle: t\n\nabc\n--- end hub Issue #{number} sha256 ba7816bf8f01cfea ---"
        )
    }

    fn message(hub: &Hub, peer: Uuid, state: &str, payload: &str) {
        hub.conn
            .execute(
                "INSERT INTO satellite_messages VALUES(?1,?2,?3,?4,?5,?6)",
                params![
                    Uuid::new_v4().to_string(),
                    hub.sender.to_string(),
                    peer.to_string(),
                    payload,
                    "2026-11-16T00:00:00.000000000Z",
                    state
                ],
            )
            .unwrap();
    }

    fn verdict(hub: &Hub, number: i64) -> IssueTagVerdict {
        issue_tag_verdict(&hub.conn, hub.project, hub.peer, number).unwrap()
    }

    const NOT_LINKED: IssueTagVerdict = IssueTagVerdict::Dropped(IssueTagDropV1::NotLinked);

    #[test]
    fn a_tag_is_kept_only_for_an_open_hub_issue_linked_to_the_peer_1058() {
        let hub = hub();
        issue(&hub, 1, "Open", false, None);
        issue(
            &hub,
            2,
            "Open",
            false,
            Some("satellite:arch-laptop #1058 (worker)"),
        );
        issue(&hub, 3, "InProgress", false, Some("Arch-Laptop"));
        issue(&hub, 4, "Open", false, Some("satellite:arch-laptop2"));
        issue(&hub, 5, "Closed", false, Some("satellite:arch-laptop"));
        issue(&hub, 6, "Open", true, Some("satellite:arch-laptop"));
        issue(&hub, 7, "Cancelled", false, Some("satellite:arch-laptop"));
        assert_eq!(verdict(&hub, 1), NOT_LINKED);
        assert_eq!(verdict(&hub, 2), IssueTagVerdict::Linked);
        assert_eq!(verdict(&hub, 3), IssueTagVerdict::Linked);
        assert_eq!(verdict(&hub, 4), NOT_LINKED);
        let closed = IssueTagVerdict::Dropped(IssueTagDropV1::Closed);
        for number in [5, 6, 7] {
            assert_eq!(verdict(&hub, number), closed, "#{number}");
        }
        assert_eq!(
            verdict(&hub, 99),
            IssueTagVerdict::Dropped(IssueTagDropV1::NotFound)
        );
    }

    #[test]
    fn a_delivered_snapshot_to_this_peer_from_this_project_links_1058() {
        let hub = hub();
        for number in [1, 2, 3, 4, 5] {
            issue(&hub, number, "Open", false, None);
        }
        message(&hub, hub.peer, "sent", &format!("read{}", snapshot(1)));
        message(&hub, hub.peer, "queued", &format!("read{}", snapshot(2)));
        message(&hub, hub.peer, "failed", &format!("read{}", snapshot(3)));
        message(
            &hub,
            Uuid::new_v4(),
            "sent",
            &format!("read{}", snapshot(4)),
        );
        // A hand-typed fence is not a snapshot.
        message(
            &hub,
            hub.peer,
            "sent",
            &format!("{SATELLITE_ISSUE_SNAPSHOT_FENCE}5{SNAPSHOT_HEADER_OPEN}Open) ---\nTitle: t"),
        );
        assert_eq!(verdict(&hub, 1), IssueTagVerdict::Linked);
        for number in [2, 3, 4, 5] {
            assert_eq!(verdict(&hub, number), NOT_LINKED, "#{number}");
        }
        // The sender must belong to the intake's project.
        let elsewhere = issue_tag_verdict(&hub.conn, Uuid::new_v4(), hub.peer, 1).unwrap();
        assert_eq!(
            elsewhere,
            IssueTagVerdict::Dropped(IssueTagDropV1::NotFound)
        );
        hub.conn
            .execute(
                "UPDATE sessions SET project_id=?1",
                [Uuid::new_v4().to_string()],
            )
            .unwrap();
        assert_eq!(verdict(&hub, 1), NOT_LINKED);
    }

    #[test]
    fn both_hub_issue_numbers_of_a_claim_take_the_gate_1058() {
        let hub = hub();
        issue(&hub, 1, "Open", false, Some("satellite:arch-laptop"));
        issue(&hub, 2, "Open", false, None);
        let claim = |text: &str| {
            parse_enqueue_claim(&format!("ENQUEUE {SHA} branch=rsi/x {text}")).unwrap()
        };
        let gate = |text: &str| {
            gate_enqueue_issue_claims(&hub.conn, hub.project, hub.peer, &claim(text)).unwrap()
        };
        let (issue, fixes, drops) = gate("hub=#1 fixes=#1 fixes_tests=a::b");
        assert_eq!((issue, fixes), (Some(1), Some(1)));
        assert!(drops.is_empty());
        let (issue, fixes, drops) = gate("issue=#2 fixes=#99");
        assert_eq!((issue, fixes), (None, None));
        assert_eq!(drops.issue.map(|claim| claim.claimed), Some(2));
        assert_eq!(
            drops.issue.map(|claim| claim.dropped),
            Some(IssueTagDropV1::NotLinked)
        );
        assert_eq!(
            drops.fixes_issue.map(|claim| claim.dropped),
            Some(IssueTagDropV1::NotFound)
        );
        let (issue, fixes, drops) = gate("");
        assert_eq!((issue, fixes), (None, None));
        assert!(drops.is_empty());
    }
}
