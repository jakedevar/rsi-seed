// #8720: the Store-free half of hub-side satellite admission and sender notices; `rsid-store` is at its size cap.

use crate::error::DaemonError;
use chrono::{DateTime, Utc};
use rsi_common::rpc::INVALID_PARAMS;
use rsi_common::satellite_dispatch::{
    SATELLITE_TARGET_NOT_AUTHORIZED, find_remote_terminal, split_waiting_for,
};
use rsi_common::types::{Recurrence, ScheduleSpec, ScheduledJob, WakeMode};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use uuid::Uuid;

// #1928: the address is all the hub can verify; the satellite resolves the seat.
pub fn peer_declares_address(
    conn: &Connection,
    peer: &str,
    address: &str,
) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM satellite_peer_scope WHERE peer_id=?1 AND remote_session_id=?2)
             OR EXISTS(SELECT 1 FROM satellite_peer_project_scope WHERE peer_id=?1 AND project_id=?2)",
        params![peer, address],
        |row| row.get(0),
    )
}

pub fn peer_declares_project(
    conn: &Connection,
    peer: &str,
    project: &str,
) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM satellite_peer_project_scope WHERE peer_id=?1 AND project_id=?2)",
        params![peer, project],
        |row| row.get(0),
    )
}

// #1928: a scope project authorizes a target the hub cannot see; without one the target is the address.
pub fn peer_authorizes_target(
    conn: &Connection,
    peer: &str,
    target: &str,
    scope_project: Option<&str>,
) -> rusqlite::Result<bool> {
    match scope_project {
        Some(project) => peer_declares_project(conn, peer, project),
        None => peer_declares_address(conn, peer, target),
    }
}

// #8720: hub-side facts only, named to a caller that already holds a seat; satellite replies stay uniform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SatelliteTargetRefusal {
    PeerNotDeclared,
    PeerNotPaired,
    PeerDisabled,
    PeerReadDisabled,
    PeerDispatchDisabled,
    ScopeNotDeclared,
    ScopeProjectNotDeclared,
    ProjectScopeMissing,
    AddressNotDeclared,
    InvalidTargetId,
    SenderExecuteRequired,
}

impl SatelliteTargetRefusal {
    #[must_use]
    pub const fn reason(self) -> &'static str {
        match self {
            Self::PeerNotDeclared => "peer_not_declared",
            Self::PeerNotPaired => "peer_not_paired",
            Self::PeerDisabled => "peer_disabled",
            Self::PeerReadDisabled => "peer_read_disabled",
            Self::PeerDispatchDisabled => "peer_dispatch_disabled",
            Self::ScopeNotDeclared => "scope_not_declared",
            Self::ScopeProjectNotDeclared => "scope_project_not_declared",
            Self::ProjectScopeMissing => "project_scope_missing",
            Self::AddressNotDeclared => "address_not_declared",
            Self::InvalidTargetId => "invalid_target_id",
            Self::SenderExecuteRequired => "sender_execute_required",
        }
    }

    const fn next_action(self) -> &'static str {
        match self {
            Self::PeerNotDeclared => "the operator declares this peer_id on the hub",
            Self::PeerNotPaired => "the operator pairs the peer (pins its installation id)",
            Self::PeerDisabled => "the operator enables the peer",
            Self::PeerReadDisabled => "the operator enables read for the peer",
            Self::PeerDispatchDisabled => "the operator enables dispatch for the peer",
            Self::ScopeNotDeclared => {
                "the operator declares a session or project in this peer's scope"
            }
            Self::ScopeProjectNotDeclared => {
                "use a project id the operator declared for this peer as scope_project_id"
            }
            Self::ProjectScopeMissing => {
                "name scope_project_id, or send to the declared project id"
            }
            Self::AddressNotDeclared => "the operator declares this address in the peer's scope",
            Self::InvalidTargetId => "send non-nil peer, target and project ids",
            Self::SenderExecuteRequired => {
                "this portfolio seat sends only in Execute mode and unpaused"
            }
        }
    }

    #[must_use]
    pub fn error(self) -> DaemonError {
        let (reason, next_action) = (self.reason(), self.next_action());
        DaemonError::StructuredRpc {
            rpc_code: INVALID_PARAMS,
            message: format!("{SATELLITE_TARGET_NOT_AUTHORIZED}: {reason}; {next_action}"),
            data: json!({
                "code": SATELLITE_TARGET_NOT_AUTHORIZED,
                "reason": reason,
                "next_action": next_action,
            }),
        }
    }
}

// #8720: the first peer setting that stops any dispatch to the peer.
pub fn peer_refusal(
    conn: &Connection,
    peer: &str,
) -> rusqlite::Result<Option<SatelliteTargetRefusal>> {
    let flags = conn
        .query_row(
            "SELECT enabled,read_enabled,dispatch_enabled,expected_installation_id IS NOT NULL
             FROM satellite_peers WHERE id=?1",
            [peer],
            |row| {
                Ok((
                    row.get::<_, bool>(0)?,
                    row.get::<_, bool>(1)?,
                    row.get::<_, bool>(2)?,
                    row.get::<_, bool>(3)?,
                ))
            },
        )
        .optional()?;
    Ok(match flags {
        None => Some(SatelliteTargetRefusal::PeerNotDeclared),
        Some((false, ..)) => Some(SatelliteTargetRefusal::PeerDisabled),
        Some((.., false)) => Some(SatelliteTargetRefusal::PeerNotPaired),
        Some((_, false, ..)) => Some(SatelliteTargetRefusal::PeerReadDisabled),
        Some((_, _, false, _)) => Some(SatelliteTargetRefusal::PeerDispatchDisabled),
        Some(_) => None,
    })
}

// #8720: why the peer does not authorize this target, if it does not.
pub fn target_refusal(
    conn: &Connection,
    peer: &str,
    target: &str,
    scope_project: Option<&str>,
) -> rusqlite::Result<Option<SatelliteTargetRefusal>> {
    if let Some(refusal) = peer_refusal(conn, peer)? {
        return Ok(Some(refusal));
    }
    if peer_authorizes_target(conn, peer, target, scope_project)? {
        return Ok(None);
    }
    if scope_project.is_some() {
        return Ok(Some(SatelliteTargetRefusal::ScopeProjectNotDeclared));
    }
    let declares_project: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM satellite_peer_project_scope WHERE peer_id=?1)",
        [peer],
        |row| row.get(0),
    )?;
    Ok(Some(if declares_project {
        SatelliteTargetRefusal::ProjectScopeMissing
    } else {
        SatelliteTargetRefusal::AddressNotDeclared
    }))
}

// #2566: subject-version suffix of the stalled-message notice.
pub const SATELLITE_STALLED_SUFFIX: &str = ":stalled";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SatelliteNoticeKind {
    // #2456: the message settled `failed` or `expired`.
    Terminal,
    // #2566: the message is still `queued` past the stall threshold.
    Stalled,
    // #2744: the message is `queued` and its remote target is terminal.
    RemoteTerminal,
}

pub struct SatelliteNoticeFacts<'a> {
    pub message_id: Uuid,
    pub peer: &'a str,
    pub state: &'a str,
    pub class: Option<&'a str>,
    pub attempts: i64,
    pub queued_since: &'a str,
}

impl SatelliteNoticeKind {
    // #2744: one notice per distinct (status, stop reason) the target shows; `None` when it shows none.
    #[must_use]
    pub fn version(self, message_id: Uuid, class: Option<&str>) -> Option<String> {
        match self {
            Self::Terminal => Some(message_id.to_string()),
            Self::Stalled => Some(format!("{message_id}{SATELLITE_STALLED_SUFFIX}")),
            Self::RemoteTerminal => class
                .and_then(find_remote_terminal)
                .map(|token| format!("{message_id}:{token}")),
        }
    }

    // #2456: no payload, remote error text or peer label is copied into a notice.
    #[must_use]
    pub fn detail(self, subject: &str, facts: &SatelliteNoticeFacts<'_>) -> Value {
        let SatelliteNoticeFacts {
            message_id,
            peer,
            state,
            class,
            attempts,
            queued_since,
        } = *facts;
        match self {
            Self::Terminal => json!({
                "record_kind": subject, "message_id": message_id, "peer_id": peer,
                "terminal_state": state, "safe_error_class": class,
                "automatic_replay": false,
            }),
            Self::Stalled => json!({
                "record_kind": subject, "message_id": message_id, "peer_id": peer,
                "state": "queued", "stalled": true,
                "waiting_for": class, "attempt_count": attempts,
                "queued_since": queued_since,
                "automatic_replay": false,
            }),
            Self::RemoteTerminal => {
                let (waiting_for, status, reason) = split_waiting_for(class.unwrap_or_default());
                json!({
                    "record_kind": subject, "message_id": message_id, "peer_id": peer,
                    "state": "queued", "waiting_for": waiting_for,
                    "remote_status": status, "remote_stop_reason": reason,
                    "attempt_count": attempts, "queued_since": queued_since,
                    "automatic_replay": false,
                })
            }
        }
    }
}

// #8720: a portfolio seat has no project notice ledger, so its sender notice is one Resume wake.
#[must_use]
pub fn portfolio_sender_wake(
    seat: Uuid,
    name: String,
    detail: &Value,
    now: DateTime<Utc>,
) -> ScheduledJob {
    const NAMESPACE: Uuid = Uuid::from_u128(0x8720_5a11_7e11_4e0a_9c3d_2b6f_51d4_a8e7);
    ScheduledJob {
        id: Uuid::new_v5(&NAMESPACE, name.as_bytes()),
        name,
        message: format!(
            "A satellite message you sent needs attention. Nothing is replayed automatically. {detail}"
        ),
        schedule: ScheduleSpec {
            recurrence: Recurrence::Once,
            anchor: now,
        },
        last_fired_at: None,
        next_fire_at: now,
        enabled: true,
        working_dir: None,
        provider: None,
        model: None,
        project_id: None,
        created_at: now,
        updated_at: now,
        wake_mode: WakeMode::Resume,
        wake_session_id: Some(seat),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry(enabled: bool, read: bool, dispatch: bool, paired: bool) -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE satellite_peers(id TEXT, enabled INTEGER, read_enabled INTEGER,
                 dispatch_enabled INTEGER, expected_installation_id TEXT);
             CREATE TABLE satellite_peer_scope(peer_id TEXT, remote_session_id TEXT);
             CREATE TABLE satellite_peer_project_scope(peer_id TEXT, project_id TEXT);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO satellite_peers VALUES('peer',?1,?2,?3,?4)",
            params![enabled, read, dispatch, paired.then_some("pin")],
        )
        .unwrap();
        conn
    }

    #[test]
    fn each_peer_and_target_check_has_its_own_reason_8720() {
        use SatelliteTargetRefusal as Refusal;
        for (flags, expected) in [
            ((false, false, false, true), Refusal::PeerDisabled),
            ((true, false, false, false), Refusal::PeerNotPaired),
            ((true, false, true, true), Refusal::PeerReadDisabled),
            ((true, true, false, true), Refusal::PeerDispatchDisabled),
        ] {
            let conn = registry(flags.0, flags.1, flags.2, flags.3);
            assert_eq!(
                target_refusal(&conn, "peer", "seat", None).unwrap(),
                Some(expected)
            );
        }
        let conn = registry(true, true, true, true);
        let refusal = |peer, target, project| target_refusal(&conn, peer, target, project).unwrap();
        assert_eq!(
            refusal("other", "seat", None),
            Some(Refusal::PeerNotDeclared)
        );
        assert_eq!(
            refusal("peer", "seat", None),
            Some(Refusal::AddressNotDeclared)
        );
        assert_eq!(
            refusal("peer", "seat", Some("project")),
            Some(Refusal::ScopeProjectNotDeclared)
        );
        conn.execute(
            "INSERT INTO satellite_peer_project_scope VALUES('peer','project')",
            [],
        )
        .unwrap();
        assert_eq!(
            refusal("peer", "seat", None),
            Some(Refusal::ProjectScopeMissing)
        );
        assert_eq!(refusal("peer", "project", None), None);
        assert_eq!(refusal("peer", "seat", Some("project")), None);
    }

    #[test]
    fn a_portfolio_sender_wake_resumes_the_seat_once_per_notice_version_8720() {
        let (message_id, seat) = (Uuid::new_v4(), Uuid::new_v4());
        let version = SatelliteNoticeKind::Stalled
            .version(message_id, None)
            .unwrap();
        assert_eq!(version, format!("{message_id}:stalled"));
        let detail = SatelliteNoticeKind::Stalled.detail(
            "subject",
            &SatelliteNoticeFacts {
                message_id,
                peer: "peer",
                state: "queued",
                class: None,
                attempts: 2,
                queued_since: "then",
            },
        );
        let wake = portfolio_sender_wake(seat, version.clone(), &detail, Utc::now());
        assert_eq!(wake.wake_session_id, Some(seat));
        assert_eq!(wake.wake_mode, WakeMode::Resume);
        assert!(wake.message.contains(&message_id.to_string()));
        assert_eq!(
            wake.id,
            portfolio_sender_wake(seat, version, &detail, Utc::now()).id
        );
    }
}
