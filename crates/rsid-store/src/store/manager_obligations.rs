//! #2471: what a manager seat owes survives every same-role seat change.
//!
//! A manager seat holds two kinds of resume wakes. A *backstop* (a recurring
//! safety net, a lead check-in, a generic `resume` continuation) belongs to
//! the seat, not to the session that armed it, so a rotation or self-handoff
//! of the seat (`backstop_follows`) moves it with its name, message and fire
//! time (#2511); a wake whose time has passed fires on the successor once. A
//! #8104: an appointment or replacement moves it too; `succeed_manager` moves only its one-shots (#8515) and `chore:` wakes (#8643) and cancels the rest (#2652). A durable *obligation* is a result or a predicate the
//! seat is waiting on, and the seat's successor must receive it exactly once:
//!
//! - the outcome wake of a settled daemon job (`agent_jobs.wake_job_id`);
//! - a `mode:"when"` predicate wake (`jobs_terminal`, `issue_closed`,
//!   `todo_closed`, `topology_execution_settled`, `sha_on_rolling`,
//!   `health_anomaly`), including
//!   an all-terminal batch wait whose jobs already settled;
//! - an enabled terminal watch (`on_terminal:`);
//! - a live deploy and its outcome wake;
//! - an unsettled rolling-queue outcome (see `rolling_queue`);
//! - a pending parent-manager message (legacy global or queued tier mail);
//! - every other enabled `resume` wake of the seat (the backstop, #2511).
//!
//! [`transfer_manager_obligations_on`] retargets all of them to the successor
//! inside the caller's transaction, so the sweep never sees an obligation on a
//! superseded session. Protected rows (manager notice watches, the wakes of an
//! open capacity incident) and the daemon's own per-session rows (`keepalive-*`
//! child valves, `background-process-*` wakes) keep their owners; the
//! maintenance sweep retires those with the superseded session. Rows are
//! retargeted or disabled (a duplicate terminal watch), never deleted.

use super::Store;
use crate::error::{DaemonError, Result};
use rsi_common::model_control::ModelInvocationPurpose;
use rusqlite::{Connection, OptionalExtension, params};
use uuid::Uuid;

impl Store {
    /// The enabled wakes of `session` that a seat change would hand to its
    /// successor (#2511): the cap handoff lists exactly these as armed.
    pub fn seat_change_carried_wake_ids(&self, session: Uuid) -> Result<Vec<Uuid>> {
        carried_wake_ids_on(&self.conn, session, false)
    }
}

/// Wakes whose own owner is not the ordinary scheduler.
macro_rules! not_protected {
    () => {
        "NOT EXISTS(SELECT 1 FROM harness_manager_watches w WHERE w.job_id=scheduled_jobs.id)
     AND NOT EXISTS(SELECT 1 FROM master_no_idle_capacity_incidents i
                    WHERE i.state='open' AND (i.wake_job_id=scheduled_jobs.id OR i.program_guard_job_id=scheduled_jobs.id))"
    };
}

macro_rules! outcome_wake {
    () => {
        "(id IN (SELECT wake_job_id FROM agent_deploys WHERE wake_job_id IS NOT NULL)
          OR id IN (SELECT wake_job_id FROM agent_jobs WHERE wake_job_id IS NOT NULL))"
    };
}

macro_rules! pending_mail_wake {
    () => {
        "(id IN (SELECT id FROM global_manager_messages WHERE direction='to_manager')
          OR id IN (SELECT id FROM manager_tier_messages WHERE state='queued'))"
    };
}

// #8515: a one-shot is carried by its id whether or not its time has passed.
macro_rules! dated_one_shot {
    () => {
        "(json_valid(schedule_json)
          AND json_extract(schedule_json,'$.recurrence.type')='Once')"
    };
}

// #8643: a `chore:` wake is the seat's standing schedule, so every seat change carries it.
macro_rules! chore_wake {
    () => {
        "name LIKE 'chore:%'"
    };
}

// #8312: ?1 predecessor, ?2 successor, ?3 stamp, ?4 successor baseline.
macro_rules! carried_resume_schedule {
    () => {
        "CASE WHEN json_valid(schedule_json) THEN json_set(
           json_remove(schedule_json,'$.continuation_retry','$.self_wake_input_seen'),
           '$.self_wake_transfer',json_object('owner',?2,'event_sequence',?4),
           '$.transferred_from',?1,'$.transferred_at',?3) ELSE schedule_json END"
    };
}
pub(crate) use carried_resume_schedule;

/// What one transfer retargeted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ObligationsMoved {
    /// Enabled terminal watches handed over.
    pub watches: usize,
    /// Live deploys handed over.
    pub deploys: usize,
    pub wakes: usize,
}

fn stamp() -> String {
    super::harness_manager_v2::now()
}

pub(crate) fn carried_resume_baseline_on(conn: &Connection, successor: Uuid) -> Result<i64> {
    let baseline = Store::conversation_max_sequence_conn(conn, successor)?;
    if baseline >= 1 {
        return Ok(baseline);
    }
    // #8200: a fresh or rotation launch can publish the seat before persisting its synthetic prompt at sequence 1.
    let launching: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sessions s JOIN model_invocations m ON m.id=s.model_invocation_id
         WHERE s.id=?1 AND s.status IN ('Starting','Running','WaitingApproval')
           AND m.admission_status='admitted' AND m.status IN ('running','cancellation_requested')
           AND m.purpose IN (?2,?3))",
        params![
            successor.to_string(),
            ModelInvocationPurpose::SessionLaunchFresh.as_str(),
            ModelInvocationPurpose::SessionRotateChild.as_str(),
        ],
        |row| row.get(0),
    )?;
    Ok(if launching { 1 } else { baseline })
}

/// Hand every durable obligation of `predecessor` to `successor`. Callers
/// validate the seat custody and hold the publication transaction.
pub(crate) fn transfer_manager_obligations_on(
    conn: &Connection,
    predecessor: Uuid,
    successor: Uuid,
    backstop_follows: bool,
) -> Result<ObligationsMoved> {
    let moved = transfer_seat_obligations_on(conn, predecessor, successor, backstop_follows, true)?;
    if predecessor != successor {
        carry_operator_pause_on(conn, predecessor, successor)?;
        record_seat_displacement_on(conn, predecessor, successor)?;
    }
    Ok(moved)
}

fn displaced_seat_key(seat: Uuid) -> String {
    format!("manager_seat_displaced:{seat}")
}

/// #7806: the forward pointer from a displaced seat to its successor is written in the publication transaction; a seat that holds the role again drops its own pointer so the chain never cycles.
fn record_seat_displacement_on(
    conn: &Connection,
    predecessor: Uuid,
    successor: Uuid,
) -> Result<()> {
    conn.execute(
        "DELETE FROM daemon_settings WHERE key=?1",
        [displaced_seat_key(successor)],
    )?;
    conn.execute(
        "INSERT INTO daemon_settings(key,value,updated_at) VALUES(?1,?2,?3)
         ON CONFLICT(key) DO UPDATE SET value=excluded.value,updated_at=excluded.updated_at",
        params![
            displaced_seat_key(predecessor),
            successor.to_string(),
            stamp()
        ],
    )?;
    Ok(())
}

pub(crate) fn effective_seat_on(conn: &Connection, session: Uuid) -> Result<Uuid> {
    let mut visited = vec![session];
    let mut current = session;
    for _ in 0..64 {
        let next: Option<String> = conn
            .query_row(
                "SELECT value FROM daemon_settings WHERE key=?1",
                [displaced_seat_key(current)],
                |row| row.get(0),
            )
            .optional()?;
        match next.and_then(|value| Uuid::parse_str(&value).ok()) {
            Some(successor) if !visited.contains(&successor) => {
                visited.push(successor);
                current = successor;
            }
            _ => break,
        }
    }
    Ok(current)
}

/// #7762: an operator spend pause belongs to the seat, so the new seat holds the obligations it takes over until the operator clears it there.
/// #7805: when both seats carry a marker the stronger one (hard over soft) survives.
fn carry_operator_pause_on(conn: &Connection, predecessor: Uuid, successor: Uuid) -> Result<()> {
    conn.execute(
        "INSERT INTO daemon_settings(key,value,updated_at)
         SELECT ?2,value,updated_at FROM daemon_settings WHERE key=?1 AND value<>'false'
         ON CONFLICT(key) DO UPDATE SET value=excluded.value,updated_at=excluded.updated_at
           WHERE daemon_settings.value='false'
              OR (daemon_settings.value='soft' AND excluded.value NOT IN ('false','soft'))",
        params![
            format!("manager_operator_pause:{predecessor}"),
            format!("manager_operator_pause:{successor}")
        ],
    )?;
    Ok(())
}

/// Shared publication path for manager seats and rotating Epic leads. Lead
/// rotation carries its own resume/predicate obligations, leaving terminal
/// watches on their existing routes (the scheduler follows published tips).
pub(crate) fn transfer_seat_obligations_on(
    conn: &Connection,
    predecessor: Uuid,
    successor: Uuid,
    backstop_follows: bool,
    terminal_watches_follow: bool,
) -> Result<ObligationsMoved> {
    if conn.is_autocommit() {
        return Err(DaemonError::Store(
            "manager obligation transfer requires a transaction".into(),
        ));
    }
    if predecessor == successor {
        return Ok(ObligationsMoved::default());
    }
    // Live jobs, the rolling-queue outcomes and the batch waits that follow
    // their jobs.
    super::agent_jobs::transfer_manager_jobs_on(conn, predecessor, successor)?;
    let old = predecessor.to_string();
    let target = successor.to_string();
    let stamp = stamp();
    let mut moved = ObligationsMoved::default();
    if terminal_watches_follow {
        let owned: Vec<(String, String)> = {
            let mut statement = conn.prepare(
                "SELECT j.id, j.wake_mode FROM scheduled_jobs j
             WHERE j.enabled=1 AND j.wake_session_id=?1 AND j.wake_mode LIKE 'on_terminal:%'
               AND NOT EXISTS(SELECT 1 FROM harness_manager_watches w WHERE w.job_id=j.id)
             ORDER BY j.id",
            )?;
            statement
                .query_map([&old], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<std::result::Result<_, _>>()?
        };
        for (job, mode) in owned {
            // One terminal fires one wake: a watch the successor already holds on
            // the same session wins and this duplicate is disabled instead.
            let held: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM scheduled_jobs
             WHERE enabled=1 AND wake_session_id=?1 AND wake_mode=?2)",
                params![target, mode],
                |r| r.get(0),
            )?;
            let changed = if held {
                conn.execute(
                    "UPDATE scheduled_jobs SET enabled=0,updated_at=?2 WHERE id=?1 AND enabled=1",
                    params![job, stamp],
                )?
            } else {
                conn.execute(
                    "UPDATE scheduled_jobs SET wake_session_id=?2,updated_at=?3
                 WHERE id=?1 AND enabled=1 AND wake_session_id=?4",
                    params![job, target, stamp, old],
                )?
            };
            moved.watches += usize::from(changed == 1 && !held);
        }
        // Earlier hops of the same slot's lineage too: a watch armed before this
        // change shipped may still sit on a seat retired several handovers ago.
        for hop in slot_lineage_on(conn, predecessor)? {
            follow_slot_watches_on(conn, hop, successor, &stamp)?;
        }
    }
    // #1572: only the settling owner moves; the deploy keeps the request
    // identity (`request_session_id`) its key was recorded under, so a key the
    // successor already used for a settled deployment cannot block the handover.
    moved.deploys += conn.execute(
        "UPDATE agent_deploys SET owner_session_id=?2
         WHERE owner_session_id=?1 AND state IN ('staged','restarting')",
        params![old, target],
    )?;
    // Deploy outcome wakes, and the outcome wake of every settled job. A job
    // row is immutable once terminal, so its outcome wake is the only thing
    // that can follow the seat.
    let baseline = carried_resume_baseline_on(conn, successor)?;
    moved.wakes += conn.execute(
        concat!(
            "UPDATE scheduled_jobs SET wake_session_id=?2,updated_at=?3,
               next_fire_at=min(next_fire_at,?3),schedule_json=",
            carried_resume_schedule!(),
            " WHERE enabled=1 AND wake_mode='resume' AND wake_session_id=?1 AND ",
            not_protected!(),
            " AND ",
            outcome_wake!()
        ),
        params![old, target, stamp, baseline],
    )?;
    // Predicate waits. A batch wait follows its jobs when every member is a
    // known job and every live member belongs to this seat change; the other
    // predicates name no job. A terminal job row is immutable, so its owner
    // stays the first seat it ran under: it is seat-neutral here, or the wait
    // would stop following the seat after one hop (#2483).
    // #482: the successor's existing bootstrap/history is the new fence
    // baseline, not operator input after the predecessor armed this wait.
    // Retry state belongs to the displaced delivery target: re-evaluate now
    // rather than inheriting its potentially ten-minute refusal backoff.
    moved.wakes += conn.execute(
        concat!(
            "UPDATE scheduled_jobs SET wake_session_id=?2,updated_at=?3,
               next_fire_at=min(next_fire_at,?3),schedule_json=",
            carried_resume_schedule!(),
            " WHERE enabled=1 AND wake_mode='resume' AND wake_session_id=?1 AND ",
            not_protected!(),
            " AND json_valid(schedule_json)
               AND json_extract(schedule_json,'$.wake_when') IS NOT NULL
               AND (json_type(schedule_json,'$.wake_when.predicate.jobs_terminal') IS NULL
                 OR (EXISTS(SELECT 1 FROM json_each(schedule_json,'$.wake_when.predicate.jobs_terminal'))
                     AND NOT EXISTS(SELECT 1
                       FROM json_each(schedule_json,'$.wake_when.predicate.jobs_terminal') ids
                       LEFT JOIN agent_jobs j ON j.id=ids.value
                       WHERE j.id IS NULL
                          OR (j.state IN ('queued','running')
                              AND j.owner_session_id NOT IN (?1,?2)))))"
        ),
        params![old, target, stamp, baseline],
    )?;
    // #5727: pending manager mail is an obligation, even during explicit
    // succession. Keep the same one-shot wake and full delivery body; the
    // existing delivery fence still checks the sender grant and published tip.
    // This obligation transfer excludes already claimed or settled tier mail.
    moved.wakes += conn.execute(
        concat!(
            "UPDATE scheduled_jobs SET wake_session_id=?2,updated_at=?3
             WHERE enabled=1 AND wake_mode='resume' AND wake_session_id=?1 AND ",
            not_protected!(),
            " AND ",
            pending_mail_wake!()
        ),
        params![old, target, stamp],
    )?;
    // #8194: the deterministic program guard keeps its original custody (its id and owner are one identity), so no seat change moves it.
    // #8515: the backstop (every other enabled resume wake) follows any seat change by its id; `succeed_manager` carries its one-shots and `chore:` wakes (#8643), and cancels and names the other recurring ones (#2652).
    if !backstop_follows {
        return Ok(moved);
    }
    let explicit = explicit_succession_publishing_on(conn, predecessor)?;
    moved.wakes += conn.execute(
        concat!(
            "UPDATE scheduled_jobs SET wake_session_id=?2,updated_at=?3,
               schedule_json=",
            carried_resume_schedule!(),
            " WHERE enabled=1 AND wake_mode='resume' AND wake_session_id=?1 AND ",
            not_protected!(),
            " AND NOT (json_valid(schedule_json)
                       AND json_extract(schedule_json,'$.wake_when') IS NOT NULL)
               AND name NOT LIKE 'keepalive-%' AND name NOT LIKE 'background-process-%'
               AND id<>?5
               AND (NOT ?6 OR ",
            dated_one_shot!(),
            " OR ",
            chore_wake!(),
            ")"
        ),
        params![
            old,
            target,
            stamp,
            baseline,
            crate::store_support::schedule_wake_job::deterministic_program_guard_job_id(
                predecessor,
            )
            .to_string(),
            explicit
        ],
    )?;
    Ok(moved)
}

/// True while `predecessor`'s explicit manager succession is being published:
/// its root row is `established` and only the publication transaction moves it
/// on to `committed`.
fn explicit_succession_publishing_on(conn: &Connection, predecessor: Uuid) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM manager_root_successions
         WHERE predecessor_session_id=?1 AND state='established')",
        [predecessor.to_string()],
        |r| r.get(0),
    )?)
}

/// #2560: a terminal watch on a seat is a watch on the slot. When the seat
/// changes hands, every ordinary terminal watch ON the predecessor (armed by a
/// parent, not by the seat itself) is retargeted to the successor, so routine
/// succession neither fires it nor leaves a stale watch behind. A watch its
/// owner already holds on the successor wins and the duplicate is disabled
/// (one watch per slot). Manager notice watches keep their own routes.
///
/// #3781: an agent-message delivery watch (`agent-message-*`) whose sender
/// wrote a `PIPELINE HANDOFF` after its latest mail is retired instead: a
/// re-pointed watch followed the slot forever, waking a finished sender at
/// every seat end. #4650: a sender still awaiting a reply keeps it, so the
/// slot's end still reaches it (the delivered mail cannot arm another).
fn follow_slot_watches_on(
    conn: &Connection,
    predecessor: Uuid,
    successor: Uuid,
    stamp: &str,
) -> Result<usize> {
    let old_mode = format!("on_terminal:{predecessor}");
    let new_mode = format!("on_terminal:{successor}");
    let owners: Vec<(String, String)> = {
        let mut statement = conn.prepare(
            "SELECT j.id, j.wake_session_id FROM scheduled_jobs j
             WHERE j.enabled=1 AND j.wake_mode=?1
               AND j.wake_session_id IS NOT NULL
               AND j.wake_session_id NOT IN (?2,?3)
               AND NOT EXISTS(SELECT 1 FROM harness_manager_watches w WHERE w.job_id=j.id)
             ORDER BY j.id",
        )?;
        statement
            .query_map(
                params![old_mode, predecessor.to_string(), successor.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?
            .collect::<std::result::Result<_, _>>()?
    };
    let mut followed = 0;
    for (job, owner) in owners {
        let held: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM scheduled_jobs
             WHERE enabled=1 AND wake_session_id=?1 AND wake_mode=?2)",
            params![owner, new_mode],
            |r| r.get(0),
        )?;
        // #4650: only a sender that handed off after its latest mail is quiet.
        let moot_mail = match (Uuid::parse_str(&owner), Uuid::parse_str(&job)) {
            (Ok(sender), Ok(job_id)) => {
                let identity = rsid_core::automatic_watch::automatic_watch_on(conn, job_id)?;
                identity.mail
                    && !identity.child
                    && super::worker_no_result::mail_sender_handed_off_on(conn, sender, job_id)?
            }
            _ => false,
        };
        let changed = if held || moot_mail {
            conn.execute(
                "UPDATE scheduled_jobs SET enabled=0,updated_at=?2 WHERE id=?1 AND enabled=1",
                params![job, stamp],
            )?
        } else {
            conn.execute(
                "UPDATE scheduled_jobs SET wake_mode=?2,updated_at=?3
                 WHERE id=?1 AND enabled=1 AND wake_mode=?4",
                params![job, new_mode, stamp, old_mode],
            )?
        };
        followed += changed;
    }
    Ok(followed)
}

/// `seat` and its `continued_from` ancestors in the same project, nearest
/// first (bounded; stops at a cycle or a project change).
pub(super) fn slot_lineage_on(conn: &Connection, seat: Uuid) -> Result<Vec<Uuid>> {
    let mut hops = vec![seat];
    let mut current = seat;
    for _ in 0..32 {
        let parent: Option<(Option<String>, Option<String>, Option<String>)> = conn
            .query_row(
                "SELECT s.continued_from, s.project_id, p.project_id FROM sessions s
                 LEFT JOIN sessions p ON p.id=s.continued_from WHERE s.id=?1",
                [current.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((Some(parent), project, parent_project)) = parent else {
            break;
        };
        if project != parent_project {
            break;
        }
        let Ok(parent) = Uuid::parse_str(&parent) else {
            break;
        };
        if hops.contains(&parent) {
            break;
        }
        hops.push(parent);
        current = parent;
    }
    Ok(hops)
}

/// Enabled wakes of `session` that a seat change hands to the successor
/// ([`transfer_manager_obligations_on`] moves exactly these), for the cap
/// handoff's "Armed wakes" list (#2511).
pub(crate) fn carried_wake_ids_on(
    conn: &Connection,
    session: Uuid,
    explicit: bool,
) -> Result<Vec<Uuid>> {
    let mut statement = conn.prepare(concat!(
        "SELECT id FROM scheduled_jobs
         WHERE enabled=1 AND wake_session_id=?1
           AND (wake_mode='resume' OR wake_mode LIKE 'on_terminal:%')
           AND name NOT LIKE 'keepalive-%' AND name NOT LIKE 'background-process-%'
           AND id<>?2 AND ",
        not_protected!(),
        " AND (NOT json_valid(schedule_json)
               OR json_extract(schedule_json,'$.wake_when') IS NULL
               OR json_type(schedule_json,'$.wake_when.predicate.jobs_terminal') IS NULL
               OR (EXISTS(SELECT 1 FROM json_each(schedule_json,'$.wake_when.predicate.jobs_terminal'))
                   AND NOT EXISTS(SELECT 1
                     FROM json_each(schedule_json,'$.wake_when.predicate.jobs_terminal') ids
                     LEFT JOIN agent_jobs j ON j.id=ids.value
                     WHERE j.id IS NULL
                        OR (j.state IN ('queued','running') AND j.owner_session_id<>?1))))
           AND (NOT ?3 OR wake_mode<>'resume'
               OR (json_valid(schedule_json) AND json_extract(schedule_json,'$.wake_when') IS NOT NULL)
               OR ",
        dated_one_shot!(),
        " OR ",
        chore_wake!(),
        " OR ",
        outcome_wake!(),
        " OR ",
        pending_mail_wake!(),
        ")"
    ))?;
    let ids: Vec<String> = statement
        .query_map(
            params![
                session.to_string(),
                crate::store_support::schedule_wake_job::deterministic_program_guard_job_id(
                    session
                )
                .to_string(),
                explicit
            ],
            |r| r.get(0),
        )?
        .collect::<std::result::Result<_, _>>()?;
    Ok(ids
        .iter()
        .filter_map(|id| Uuid::parse_str(id).ok())
        .collect())
}

/// Shared arming and assertions for the seat-transition matrix (#2471).
#[cfg(test)]
#[allow(dead_code, clippy::unwrap_used, clippy::expect_used)]
pub(crate) mod test_support {
    use super::super::Store;
    use crate::store_support::schedule_wake_job::{ScheduleWakeRequest, build_agent_scheduled_job};
    use rsi_common::agent_jobs::{AgentJobResultV1, JobState};
    use rsi_common::wake_predicate::{WakePredicate, WakeWhenState};
    use uuid::Uuid;

    /// Every obligation one seat can owe, plus the rows a transfer must leave.
    pub(crate) struct Armed {
        /// Label and wake id of each durable obligation.
        pub obligations: Vec<(&'static str, Uuid)>,
        /// The seat's recurring safety net (#2511): carried with its name,
        /// message and fire time.
        pub keepalive: Uuid,
        /// The backstop as armed, to compare after a transfer.
        pub keepalive_row: rsi_common::types::ScheduledJob,
        /// A predicate wake that is a protected manager watch.
        pub protected: Option<Uuid>,
        /// The live deploy the seat staged.
        pub live_deploy: Uuid,
        /// The live daemon job the seat runs.
        pub live_job: Uuid,
    }

    pub(crate) fn wake_row(
        owner: Uuid,
        mode: &str,
        name: &str,
        every: Option<i64>,
        watch: Option<Uuid>,
    ) -> rsi_common::types::ScheduledJob {
        build_agent_scheduled_job(ScheduleWakeRequest {
            message: format!("wake {name}"),
            in_seconds: Some(600),
            at: None,
            name: Some(name.into()),
            every_seconds: every,
            mode: Some(mode.into()),
            working_dir: std::path::PathBuf::from("/tmp/issue-2471"),
            provider: None,
            model: None,
            project_id: None,
            origin_session_id: Some(owner),
            watch_session_id: watch,
        })
        .unwrap()
    }

    pub(crate) fn guard_row(owner: Uuid) -> rsi_common::types::ScheduledJob {
        build_agent_scheduled_job(ScheduleWakeRequest {
            message: "program guard".into(),
            in_seconds: None,
            at: None,
            name: Some("program-guard".into()),
            every_seconds: None,
            mode: Some("program_guard".into()),
            working_dir: std::path::PathBuf::from("/tmp/issue-8194"),
            provider: None,
            model: None,
            project_id: None,
            origin_session_id: Some(owner),
            watch_session_id: None,
        })
        .unwrap()
    }

    /// #8194: arm `owner`'s deterministic program guard, linked to no capacity incident.
    pub(crate) fn plant_guard(store: &Store, owner: Uuid) -> Uuid {
        let guard = guard_row(owner);
        store.insert_scheduled_job(&guard).unwrap();
        guard.id
    }

    /// #8194: the guard still belongs to `owner`, armed and still its sentinel.
    pub(crate) fn assert_guard_kept(store: &Store, guard: Uuid, owner: Uuid) {
        assert_eq!(
            wake_owner(store, guard),
            (Some(owner), true),
            "a deterministic program guard keeps its original custody"
        );
        let row = store.get_scheduled_job(&guard).unwrap().unwrap();
        assert!(crate::store_support::schedule_wake_job::is_program_guard_sentinel(&row, owner));
    }

    pub(crate) fn job(owner: Uuid) -> crate::store::agent_jobs::NewAgentJob {
        let id = Uuid::new_v4();
        crate::store::agent_jobs::NewAgentJob {
            id,
            owner_session_id: owner,
            project_id: None,
            name: None,
            params: serde_json::from_value(serde_json::json!({
                "kind":"build", "command":"check", "workspace":true
            }))
            .unwrap(),
            cwd: "/tmp/issue-2471".into(),
            unit_name: format!("seed-job-{id}"),
            log_path: format!("/tmp/{id}.log"),
            status_path: format!("/tmp/{id}.status"),
            idempotency_key: Some(format!("k-{id}")),
            wake: rsi_common::agent_jobs::JobWake::Owner,
        }
    }

    pub(crate) fn state(predicate: WakePredicate) -> WakeWhenState {
        WakeWhenState {
            predicate,
            armed_at: chrono::Utc::now(),
            deadline: None,
            repo_dir: None,
            delivered_shas: Vec::new(),
        }
    }

    /// Record, for `owner`: a completed job's outcome wake, an all-terminal
    /// batch wait, a batch wait on a still-live job, `issue_closed`,
    /// `todo_closed`, `topology_execution_settled`, `sha_on_rolling` and
    /// `health_anomaly` waits, a terminal watch, a settled deploy's outcome wake, a live
    /// deploy and a generic keep-alive. `protect` names `(project, epic)` for a
    /// predicate wake that is also a protected manager watch.
    pub(crate) fn arm(store: &Store, owner: Uuid, protect: Option<(Uuid, Uuid)>) -> Armed {
        use crate::store::agent_deploys::{NewDeploy, deploy_fingerprint_with};
        use rsi_common::agent_deploy::DeployState;
        const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
        let mut obligations = Vec::new();

        let done = job(owner);
        store.insert_agent_job(&done, chrono::Utc::now()).unwrap();
        let outcome = store
            .settle_agent_job(
                done.id,
                JobState::Succeeded,
                &AgentJobResultV1::default(),
                true,
                chrono::Utc::now(),
            )
            .unwrap()
            .expect("the settled job's outcome wake");
        obligations.push(("job outcome", outcome));

        let batch_member = job(owner);
        store
            .insert_agent_job(&batch_member, chrono::Utc::now())
            .unwrap();
        store
            .settle_agent_job(
                batch_member.id,
                JobState::Failed,
                &AgentJobResultV1::default(),
                false,
                chrono::Utc::now(),
            )
            .unwrap();
        let batch = wake_row(owner, "resume", "batch", None, None);
        store
            .insert_wake_when(
                &batch,
                &state(WakePredicate {
                    jobs_terminal: Some(vec![batch_member.id]),
                    ..WakePredicate::default()
                }),
                false,
            )
            .unwrap();
        obligations.push(("all-terminal batch", batch.id));

        let live = job(owner);
        store.insert_agent_job(&live, chrono::Utc::now()).unwrap();
        let live_batch = wake_row(owner, "resume", "live-batch", None, None);
        store
            .insert_wake_when(
                &live_batch,
                &state(WakePredicate {
                    jobs_terminal: Some(vec![live.id]),
                    ..WakePredicate::default()
                }),
                false,
            )
            .unwrap();
        obligations.push(("live batch", live_batch.id));

        for (label, predicate) in [
            (
                "issue_closed",
                WakePredicate {
                    issue_closed: Some(7),
                    ..WakePredicate::default()
                },
            ),
            (
                "todo_closed",
                WakePredicate {
                    todo_closed: Some(Uuid::new_v4()),
                    ..WakePredicate::default()
                },
            ),
            (
                "topology_execution_settled",
                WakePredicate {
                    topology_execution_settled: Some(Uuid::new_v4()),
                    ..WakePredicate::default()
                },
            ),
            (
                "sha_on_rolling",
                WakePredicate {
                    sha_on_rolling: Some(SHA.into()),
                    ..WakePredicate::default()
                },
            ),
            // #2747: a manager's standing health wait follows the seat.
            (
                "health_anomaly",
                WakePredicate {
                    health_anomaly: Some(rsi_common::health_anomaly::HealthAnomalySpec::default()),
                    ..WakePredicate::default()
                },
            ),
        ] {
            let row = wake_row(owner, "resume", label, None, None);
            store.insert_scheduled_job(&row).unwrap();
            store
                .set_wake_when_state_for_test(row.id, &state(predicate))
                .unwrap();
            obligations.push((label, row.id));
        }

        let watch = wake_row(
            owner,
            "on_terminal",
            "terminal-watch",
            None,
            Some(Uuid::new_v4()),
        );
        store.insert_scheduled_job(&watch).unwrap();
        obligations.push(("terminal watch", watch.id));

        fn deploy(owner: Uuid, key: &str) -> NewDeploy<'_> {
            NewDeploy {
                id: Uuid::new_v4(),
                owner_session_id: owner,
                idempotency_key: key,
                sha: SHA,
                fingerprint: deploy_fingerprint_with(SHA, "x", 60, false),
                manifest: &[],
                max_wait_secs: 60,
                interrupt_workers: false,
            }
        }
        let settled = store
            .insert_agent_deploy(&deploy(owner, "settled"), chrono::Utc::now())
            .unwrap();
        let deploy_wake = store
            .settle_agent_deploy(
                settled.id,
                DeployState::Failed,
                Some("test"),
                chrono::Utc::now(),
            )
            .unwrap()
            .expect("the settled deploy's outcome wake");
        obligations.push(("deploy outcome", deploy_wake));
        let live_deploy = store
            .insert_agent_deploy(&deploy(owner, "live"), chrono::Utc::now())
            .unwrap()
            .id;

        let keepalive = wake_row(owner, "resume", "keep-alive", Some(600), None);
        store.insert_scheduled_job(&keepalive).unwrap();

        let protected = protect.map(|(project, epic)| {
            let row = wake_row(owner, "resume", "protected", None, None);
            store.insert_scheduled_job(&row).unwrap();
            store
                .set_wake_when_state_for_test(
                    row.id,
                    &state(WakePredicate {
                        issue_closed: Some(8),
                        ..WakePredicate::default()
                    }),
                )
                .unwrap();
            store
                .conn
                .execute(
                    "INSERT INTO harness_manager_watches(job_id,project_id,epic_id,scope_version,direction,source_session_id,target_session_id,attention_signature)
                     VALUES(?1,?2,?3,1,'to_manager',?4,?4,'sig')",
                    rusqlite::params![
                        row.id.to_string(),
                        project.to_string(),
                        epic.to_string(),
                        owner.to_string()
                    ],
                )
                .unwrap();
            row.id
        });

        Armed {
            obligations,
            keepalive: keepalive.id,
            keepalive_row: keepalive,
            protected,
            live_deploy,
            live_job: live.id,
        }
    }

    pub(crate) fn wake_owner(store: &Store, id: Uuid) -> (Option<Uuid>, bool) {
        let row = store
            .get_scheduled_job(&id)
            .unwrap()
            .expect("retargeted, never deleted");
        (row.wake_session_id, row.enabled)
    }

    /// Every obligation now belongs to `successor` and is still armed; the
    /// live job and deploy followed; the protected watch kept `predecessor`.
    pub(crate) fn assert_carried(
        store: &Store,
        armed: &Armed,
        predecessor: Uuid,
        successor: Uuid,
        backstop_follows: bool,
    ) {
        for (label, id) in &armed.obligations {
            assert_eq!(
                wake_owner(store, *id),
                (Some(successor), true),
                "{label} reaches the successor"
            );
        }
        assert_eq!(
            store
                .get_agent_job(armed.live_job)
                .unwrap()
                .unwrap()
                .job
                .owner_session_id,
            successor
        );
        assert_eq!(
            store
                .get_agent_deploy(armed.live_deploy)
                .unwrap()
                .unwrap()
                .owner_session_id,
            Some(successor)
        );
        if let Some(protected) = armed.protected {
            assert_eq!(
                wake_owner(store, protected).0,
                Some(predecessor),
                "a protected manager watch keeps its owner"
            );
        }
        if !backstop_follows {
            assert_eq!(
                wake_owner(store, armed.keepalive),
                (Some(predecessor), true),
                "a displaced holder's continuation stays with it"
            );
            return;
        }
        assert_eq!(
            wake_owner(store, armed.keepalive),
            (Some(successor), true),
            "the backstop follows the seat"
        );
        let carried = store
            .list_owned_wake_views(successor, false, 64)
            .unwrap()
            .into_iter()
            .find(|wake| wake.job_id == armed.keepalive)
            .expect("the successor's AgentListWakes returns the backstop");
        assert_eq!(carried.name, armed.keepalive_row.name);
        assert_eq!(carried.mode, "resume");
        assert_eq!(carried.next_fire_at, armed.keepalive_row.next_fire_at);
        let row = store.get_scheduled_job(&armed.keepalive).unwrap().unwrap();
        assert_eq!(row.message, armed.keepalive_row.message);
    }

    /// Maintenance runs before delivery: it retires nothing the seat carried.
    pub(crate) fn assert_maintenance_keeps_obligations(store: &Store, armed: &Armed) {
        let retired = store.sweep_superseded_resume_wakes().unwrap();
        for (label, id) in &armed.obligations {
            assert!(!retired.contains(id), "{label} survives maintenance");
            assert!(wake_owner(store, *id).1, "{label} stays armed");
        }
        assert!(!retired.contains(&armed.protected.unwrap_or_default()));
    }

    pub(crate) fn user_turn(store: &Store, session: Uuid, sequence: i32, text: &str) {
        store
            .insert_event(&rsi_common::types::ConversationEvent {
                id: 0,
                session_id: session,
                sequence,
                event_type: rsi_common::types::EventType::Message,
                role: Some(rsi_common::types::Role::User),
                content: text.into(),
                tool_name: None,
                tool_input: None,
                created_at: chrono::Utc::now(),
                offload_id: None,
                tool_use_id: None,
                metadata: None,
            })
            .unwrap();
    }

    /// #8312: the displaced holder's input cursor and a retry budget one refusal from exhaustion.
    pub(crate) fn plant_predecessor_delivery_state(store: &Store, id: Uuid, predecessor: Uuid) {
        let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
        store
            .conn
            .execute(
                "UPDATE scheduled_jobs SET schedule_json=json_set(schedule_json,
                   '$.continuation_retry',json_object('attempts',?3,'first_refused_at',?4,
                     'last_code','continuation_tip_changed','last_tip',?2),
                   '$.self_wake_input_seen',json_object('through_sequence',9999,
                     'armed_at',?4,'owner',?2))
                 WHERE id=?1",
                rusqlite::params![
                    id.to_string(),
                    predecessor.to_string(),
                    crate::store::scheduled_jobs::CONTINUATION_RETRY_MAX_ATTEMPTS,
                    now
                ],
            )
            .unwrap();
    }

    /// #8312: the row is bound to `successor` at `baseline` and holds no predecessor delivery state.
    pub(crate) fn assert_successor_delivery_state(
        store: &Store,
        id: Uuid,
        successor: Uuid,
        baseline: i64,
        label: &str,
    ) {
        let (owner, transfer_owner, sequence, retry, seen): (
            Option<String>,
            Option<String>,
            Option<i64>,
            Option<String>,
            Option<String>,
        ) = store
            .conn
            .query_row(
                "SELECT wake_session_id,
                        json_extract(schedule_json,'$.self_wake_transfer.owner'),
                        json_extract(schedule_json,'$.self_wake_transfer.event_sequence'),
                        json_extract(schedule_json,'$.continuation_retry'),
                        json_extract(schedule_json,'$.self_wake_input_seen')
                 FROM scheduled_jobs WHERE id=?1",
                [id.to_string()],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .unwrap();
        let successor = successor.to_string();
        assert_eq!(owner.as_deref(), Some(successor.as_str()), "{label} owner");
        assert_eq!(
            transfer_owner.as_deref(),
            Some(successor.as_str()),
            "{label} baseline owner"
        );
        assert_eq!(sequence, Some(baseline), "{label} successor baseline");
        assert_eq!(retry, None, "{label} drops the predecessor retry budget");
        assert_eq!(seen, None, "{label} drops the predecessor input cursor");
    }

    /// Run one seat transfer in its own publication transaction.
    pub(crate) fn transfer(
        store: &Store,
        predecessor: Uuid,
        successor: Uuid,
    ) -> super::ObligationsMoved {
        let tx = rusqlite::Transaction::new_unchecked(
            &store.conn,
            rusqlite::TransactionBehavior::Immediate,
        )
        .unwrap();
        let moved =
            super::transfer_manager_obligations_on(&store.conn, predecessor, successor, true)
                .unwrap();
        tx.commit().unwrap();
        moved
    }

    /// A second transfer finds nothing: each obligation reaches the successor once
    /// (the backstop is checked by `assert_carried`).
    pub(crate) fn assert_second_transfer_is_empty(
        store: &Store,
        predecessor: Uuid,
        successor: Uuid,
    ) {
        let tx = rusqlite::Transaction::new_unchecked(
            &store.conn,
            rusqlite::TransactionBehavior::Immediate,
        )
        .unwrap();
        let moved =
            super::transfer_manager_obligations_on(&store.conn, predecessor, successor, false)
                .unwrap();
        tx.commit().unwrap();
        assert_eq!(moved, super::ObligationsMoved::default());
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::super::Store;
    use super::carried_resume_baseline_on;
    use super::test_support as ob;
    use rsi_common::agent_jobs::{AgentJobResultV1, JobState};
    use rsi_common::model_control::ModelInvocationPurpose;
    use rsi_common::wake_predicate::WakePredicate;
    use uuid::Uuid;

    /// A stored session, so job and wake foreign keys resolve.
    fn seat(store: &Store) -> Uuid {
        let session = crate::test_support::test_session(
            Uuid::new_v4(),
            std::path::PathBuf::from("/tmp/issue-2483"),
        );
        store.insert_session(&session).unwrap();
        session.id
    }

    fn wake_owner(store: &Store, id: Uuid) -> Option<Uuid> {
        store
            .get_scheduled_job(&id)
            .unwrap()
            .expect("retargeted, never deleted")
            .wake_session_id
    }

    /// #2483: a terminal job row keeps its first owner, so a settled-job
    /// batch wait must keep following the seat on every later change.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn settled_batch_wait_follows_the_seat_across_two_changes_2483() {
        let store = Store::open_in_memory().unwrap();
        let (a, b, c) = (seat(&store), seat(&store), seat(&store));
        let armed = ob::arm(&store, a, None);

        ob::transfer(&store, a, b);
        ob::transfer(&store, b, c);

        // Every obligation, the settled-job batch wait included, reached C.
        ob::assert_carried(&store, &armed, a, c, true);
        let batch = armed
            .obligations
            .iter()
            .find(|(label, _)| *label == "all-terminal batch")
            .expect("the settled batch wait")
            .1;
        assert_eq!(wake_owner(&store, batch), Some(c));
        ob::assert_second_transfer_is_empty(&store, b, c);
    }

    /// A batch with a live member owned by an unrelated seat is not moved,
    /// whatever the terminal members are.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn batch_wait_with_a_live_job_of_an_unrelated_seat_stays_2483() {
        let store = Store::open_in_memory().unwrap();
        let (a, b, stranger) = (seat(&store), seat(&store), seat(&store));
        let settled = ob::job(a);
        store
            .insert_agent_job(&settled, chrono::Utc::now())
            .unwrap();
        store
            .settle_agent_job(
                settled.id,
                JobState::Succeeded,
                &AgentJobResultV1::default(),
                false,
                chrono::Utc::now(),
            )
            .unwrap();
        let foreign = ob::job(stranger);
        store
            .insert_agent_job(&foreign, chrono::Utc::now())
            .unwrap();
        let wait = ob::wake_row(a, "resume", "mixed-batch", None, None);
        store.insert_scheduled_job(&wait).unwrap();
        store
            .set_wake_when_state_for_test(
                wait.id,
                &ob::state(WakePredicate {
                    jobs_terminal: Some(vec![settled.id, foreign.id]),
                    ..WakePredicate::default()
                }),
            )
            .unwrap();

        ob::transfer(&store, a, b);

        assert_eq!(wake_owner(&store, wait.id), Some(a));
    }

    /// #8515: an overdue safety net follows the seat with its fire time and a same-named wake keeps its id; the carried list names exactly what moves (#2511).
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn overdue_backstop_follows_the_seat_and_the_carried_list_is_exact_2511() {
        let store = Store::open_in_memory().unwrap();
        let (a, b) = (seat(&store), seat(&store));
        let overdue = ob::wake_row(a, "resume", "gm-safety-net", Some(3600), None);
        let past = (chrono::Utc::now() - chrono::Duration::hours(2))
            .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
        store.insert_scheduled_job(&overdue).unwrap();
        store
            .conn
            .execute(
                "UPDATE scheduled_jobs SET next_fire_at=?2 WHERE id=?1",
                rusqlite::params![overdue.id.to_string(), past],
            )
            .unwrap();
        let contested = ob::wake_row(a, "resume", "contested", Some(600), None);
        store.insert_scheduled_job(&contested).unwrap();
        let held = ob::wake_row(b, "resume", "contested", Some(600), None);
        store.insert_scheduled_job(&held).unwrap();
        let daemon = ob::wake_row(a, "resume", "keepalive-session", None, None);
        store.insert_scheduled_job(&daemon).unwrap();
        let guard = ob::wake_row(a, "fresh", "other-mode", None, None);
        store.insert_scheduled_job(&guard).unwrap();

        let mut before = store.seat_change_carried_wake_ids(a).unwrap();
        before.sort();
        let mut expected = vec![overdue.id, contested.id];
        expected.sort();
        assert_eq!(before, expected, "the carried list is what a change moves");

        ob::transfer(&store, a, b);

        let moved = store.get_scheduled_job(&overdue.id).unwrap().unwrap();
        assert_eq!(moved.wake_session_id, Some(b));
        assert!(moved.enabled);
        assert_eq!(
            moved
                .next_fire_at
                .to_rfc3339_opts(chrono::SecondsFormat::Nanos, true),
            past,
            "the fire time is kept, so an overdue wake fires on the successor"
        );
        let same_name = store.get_scheduled_job(&contested.id).unwrap().unwrap();
        assert_eq!(
            (same_name.wake_session_id, same_name.enabled),
            (Some(b), true),
            "a wake keeps its id: b's wake of the same name does not retire it"
        );
        assert_eq!(wake_owner(&store, held.id), Some(b));
        assert_eq!(wake_owner(&store, daemon.id), Some(a));
        assert_eq!(wake_owner(&store, guard.id), Some(a));
        ob::assert_second_transfer_is_empty(&store, a, b);
    }

    /// #8515: a wake is its id, never its name: two enabled one-shots that share a name keep their own messages and times through a rotation.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn two_one_shots_sharing_a_name_both_follow_a_rotation_8515() {
        let store = Store::open_in_memory().unwrap();
        let (a, b) = (seat(&store), seat(&store));
        let arm = |message: &str, hour: u32| {
            let mut row = ob::wake_row(a, "resume", "6642-week-measure", None, None);
            row.message = message.into();
            row.next_fire_at =
                chrono::DateTime::parse_from_rfc3339(&format!("2027-06-01T{hour:02}:00:00Z"))
                    .unwrap()
                    .with_timezone(&chrono::Utc);
            store.insert_scheduled_job(&row).unwrap();
            row
        };
        let first = arm("measure week one", 10);
        let second = arm("measure week two", 11);

        let moved = ob::transfer(&store, a, b);

        assert_eq!(moved.wakes, 2);
        for armed in [&first, &second] {
            let carried = store.get_scheduled_job(&armed.id).unwrap().unwrap();
            assert_eq!((carried.wake_session_id, carried.enabled), (Some(b), true));
            assert_eq!(carried.message, armed.message);
            assert_eq!(carried.next_fire_at, armed.next_fire_at);
        }
    }

    /// #8194: a seat change leaves the displaced holder's unlinked program guard on its owner while an ordinary resume row follows.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn an_unlinked_program_guard_keeps_its_owner_while_ordinary_resume_follows_8194() {
        let store = Store::open_in_memory().unwrap();
        let (a, b) = (seat(&store), seat(&store));
        let guard = ob::guard_row(a);
        store.insert_scheduled_job(&guard).unwrap();
        let ordinary = ob::wake_row(a, "resume", "ordinary", Some(600), None);
        store.insert_scheduled_job(&ordinary).unwrap();

        assert_eq!(
            store.seat_change_carried_wake_ids(a).unwrap(),
            vec![ordinary.id],
            "the carried list never names the guard"
        );
        ob::transfer(&store, a, b);

        assert_eq!(wake_owner(&store, ordinary.id), Some(b));
        let kept = store.get_scheduled_job(&guard.id).unwrap().unwrap();
        assert!(kept.enabled);
        assert!(crate::store_support::schedule_wake_job::is_program_guard_sentinel(&kept, a));
    }

    /// #8312: settled job and deploy outcomes take the successor baseline and a fresh retry budget.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn carried_outcome_wakes_take_the_successor_baseline_and_retry_budget_8312() {
        use crate::store::manager_actions::fence::{
            CONTINUATION_TURN_CHANGED, continuation_fence_code,
        };
        use crate::store::scheduled_jobs::ContinuationRetryOutcome;
        let store = Store::open_in_memory().unwrap();
        let (a, b) = (seat(&store), seat(&store));
        let armed = ob::arm(&store, a, None);
        let outcomes: Vec<(&str, Uuid)> = armed
            .obligations
            .iter()
            .filter(|(label, _)| matches!(*label, "job outcome" | "deploy outcome"))
            .copied()
            .collect();
        assert_eq!(outcomes.len(), 2);
        for (_, id) in &outcomes {
            ob::plant_predecessor_delivery_state(&store, *id, a);
        }
        ob::user_turn(&store, b, 0, "successor bootstrap");
        ob::user_turn(&store, b, 1, "pre-appointment input");

        ob::transfer(&store, a, b);

        for (label, id) in &outcomes {
            ob::assert_successor_delivery_state(&store, *id, b, 1, label);
            store
                .capture_scheduled_continuation_fence(b, &[*id])
                .unwrap()
                .unwrap_or_else(|| panic!("{label}: pre-appointment input never defers"));
        }
        ob::user_turn(&store, b, 2, "post-move input");
        for (label, id) in &outcomes {
            let error = store
                .capture_scheduled_continuation_fence(b, &[*id])
                .expect_err(label);
            assert_eq!(
                continuation_fence_code(&error),
                Some(CONTINUATION_TURN_CHANGED),
                "{label}"
            );
            let retry = store
                .record_continuation_retry(
                    *id,
                    CONTINUATION_TURN_CHANGED,
                    Some(b),
                    chrono::Utc::now(),
                    true,
                )
                .unwrap();
            assert!(
                matches!(retry, ContinuationRetryOutcome::Backoff { attempts: 1, .. }),
                "{label}: the successor's first refusal starts a fresh budget, got {retry:?}"
            );
        }
    }

    /// #8313: an empty successor's first turn (sequence 0) defers every carried resume wake.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn an_empty_successors_first_turn_defers_every_carried_resume_wake_8313() {
        use crate::store::manager_actions::fence::{
            CONTINUATION_TURN_CHANGED, continuation_fence_code,
        };
        let store = Store::open_in_memory().unwrap();
        let (a, b) = (seat(&store), seat(&store));
        let armed = ob::arm(&store, a, None);
        let mut carried: Vec<(&str, Uuid)> = armed
            .obligations
            .iter()
            .filter(|(label, _)| *label != "terminal watch")
            .copied()
            .collect();
        carried.push(("backstop", armed.keepalive));

        ob::transfer(&store, a, b);

        for (label, id) in &carried {
            ob::assert_successor_delivery_state(&store, *id, b, -1, label);
        }
        ob::user_turn(&store, b, 0, "first operator turn");
        for (label, id) in &carried {
            let error = store
                .capture_scheduled_continuation_fence(b, &[*id])
                .expect_err(label);
            assert_eq!(
                continuation_fence_code(&error),
                Some(CONTINUATION_TURN_CHANGED),
                "{label}"
            );
        }
    }

    fn bind_invocation(store: &Store, session: Uuid, purpose: &str, admission: &str, status: &str) {
        let id = Uuid::new_v4();
        store
            .conn
            .execute(
                "INSERT INTO model_invocations (id,purpose,invocation_kind,foreground,paid_risk,admission_status,status,trigger_source,session_id,provider,model,created_at)
                 VALUES (?1,?2,'cli','foreground','paid',?3,?4,'test',?5,'Claude','claude-opus-5-5',?6)",
                rusqlite::params![
                    id.to_string(),
                    purpose,
                    admission,
                    status,
                    session.to_string(),
                    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true),
                ],
            )
            .unwrap();
        store
            .set_session_model_invocation(session, Some(id))
            .unwrap();
    }

    /// #8385: the carried-resume baseline of a successor still launching is 1, whatever else it has persisted.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn carried_resume_baseline_counts_a_launching_successors_synthetic_prompt_8385() {
        use rsi_common::types::SessionStatus;
        let launching = [
            ModelInvocationPurpose::SessionLaunchFresh,
            ModelInvocationPurpose::SessionRotateChild,
        ];
        for purpose in launching {
            let store = Store::open_in_memory().unwrap();
            let b = seat(&store);
            assert_eq!(carried_resume_baseline_on(&store.conn, b).unwrap(), -1);
            store
                .update_session_status(b, SessionStatus::Starting)
                .unwrap();
            bind_invocation(&store, b, purpose.as_str(), "admitted", "running");
            assert_eq!(
                carried_resume_baseline_on(&store.conn, b).unwrap(),
                1,
                "{purpose:?}"
            );
            ob::user_turn(&store, b, 0, "bootstrap");
            ob::user_turn(&store, b, 1, "synthetic prompt");
            ob::user_turn(&store, b, 2, "later");
            assert_eq!(
                carried_resume_baseline_on(&store.conn, b).unwrap(),
                Store::conversation_max_sequence_conn(&store.conn, b).unwrap(),
                "a persisted transcript wins over the launch floor"
            );
        }
    }

    /// #8385: an empty successor that is not launching keeps the -1 baseline.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn carried_resume_baseline_of_a_non_launching_empty_successor_is_unset_8385() {
        use rsi_common::types::SessionStatus;
        let store = Store::open_in_memory().unwrap();
        let idle = seat(&store);
        assert_eq!(carried_resume_baseline_on(&store.conn, idle).unwrap(), -1);

        let ordinary = seat(&store);
        store
            .update_session_status(ordinary, SessionStatus::Running)
            .unwrap();
        bind_invocation(&store, ordinary, "session", "admitted", "running");
        assert_eq!(
            carried_resume_baseline_on(&store.conn, ordinary).unwrap(),
            -1
        );

        let finished = seat(&store);
        store
            .update_session_status(finished, SessionStatus::Completed)
            .unwrap();
        bind_invocation(
            &store,
            finished,
            ModelInvocationPurpose::SessionLaunchFresh.as_str(),
            "admitted",
            "running",
        );
        assert_eq!(
            carried_resume_baseline_on(&store.conn, finished).unwrap(),
            -1
        );

        let refused = seat(&store);
        store
            .update_session_status(refused, SessionStatus::Starting)
            .unwrap();
        bind_invocation(
            &store,
            refused,
            ModelInvocationPurpose::SessionLaunchFresh.as_str(),
            "refused",
            "running",
        );
        assert_eq!(
            carried_resume_baseline_on(&store.conn, refused).unwrap(),
            -1
        );
    }

    /// #8314: a due-list snapshot taken before the seat rotated never dispatches the moved row as its old owner.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn a_stale_origin_snapshot_of_a_moved_resume_wake_is_refused_8314() {
        use crate::store::manager_actions::fence::{
            CONTINUATION_TIP_CHANGED, CONTINUATION_TURN_CHANGED, ContinuationAuthorityV1,
            continuation_fence_code,
        };
        let store = Store::open_in_memory().unwrap();
        let a = seat(&store);
        let wake = ob::wake_row(a, "resume", "pm-check-in", Some(600), None);
        store.insert_scheduled_job(&wake).unwrap();
        let snapshot = store.get_scheduled_job(&wake.id).unwrap().unwrap();
        assert_eq!(snapshot.wake_session_id, Some(a));

        let mut successor = crate::test_support::test_session(
            Uuid::new_v4(),
            std::path::PathBuf::from("/tmp/issue-8314"),
        );
        successor.continued_from = Some(a);
        successor.status = rsi_common::types::SessionStatus::Completed;
        store.insert_session(&successor).unwrap();
        let b = successor.id;
        ob::transfer(&store, a, b);
        ob::user_turn(&store, b, 0, "post-move operator turn");

        let error = store
            .capture_scheduled_continuation_fence(a, &[snapshot.id])
            .expect_err("a stale origin never captures the moved row");
        assert_eq!(
            continuation_fence_code(&error),
            Some(CONTINUATION_TIP_CHANGED)
        );
        let fence = store
            .capture_continuation_fence(a, ContinuationAuthorityV1::Automated)
            .unwrap()
            .expect("the origin resolves to its published successor");
        assert_eq!(fence.tip, b);
        let error = store
            .claim_continuation_effect(&fence, &[snapshot.id])
            .expect_err("the effect claim refuses the stale origin");
        assert_eq!(
            continuation_fence_code(&error),
            Some(CONTINUATION_TIP_CHANGED)
        );
        let error = store
            .capture_scheduled_continuation_fence(b, &[snapshot.id])
            .expect_err("the current owner's own scan sees its newer input");
        assert_eq!(
            continuation_fence_code(&error),
            Some(CONTINUATION_TURN_CHANGED)
        );
        assert_eq!(ob::wake_owner(&store, snapshot.id), (Some(b), true));
    }

    /// #8515: the receipt counts every wake that went live on the successor, whatever its name (#5737).
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn transfer_receipt_counts_every_wake_that_follows_the_seat_whatever_its_name_8515() {
        let store = Store::open_in_memory().unwrap();
        let (a, b) = (seat(&store), seat(&store));
        let unique = ob::wake_row(a, "resume", "unique-note", Some(600), None);
        let contested = ob::wake_row(a, "resume", "contested", Some(600), None);
        let twin_one = ob::wake_row(a, "resume", "twin", Some(600), None);
        let twin_two = ob::wake_row(a, "resume", "twin", Some(600), None);
        for row in [&unique, &contested, &twin_one, &twin_two] {
            store.insert_scheduled_job(row).unwrap();
        }
        let held = ob::wake_row(b, "resume", "contested", Some(600), None);
        store.insert_scheduled_job(&held).unwrap();

        let moved = ob::transfer(&store, a, b);

        assert_eq!(moved.wakes, 4);
        for row in [&unique, &contested, &twin_one, &twin_two, &held] {
            assert_eq!(ob::wake_owner(&store, row.id), (Some(b), true));
        }
    }
}
