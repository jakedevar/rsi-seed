use rusqlite::{Connection, OptionalExtension, params};
use uuid::Uuid;

// #8808: the durable identity of a daemon-armed watch, read from its row and never from its name.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AutomaticWatch {
    pub child: bool,
    pub mail: bool,
}

impl AutomaticWatch {
    #[must_use]
    pub const fn any(self) -> bool {
        self.child || self.mail
    }
}

/// # Errors
/// A database error. A missing row is not automatic.
pub fn automatic_watch_on(conn: &Connection, job_id: Uuid) -> rusqlite::Result<AutomaticWatch> {
    Ok(conn
        .query_row(
            "SELECT CASE WHEN json_valid(schedule_json)
                         THEN json_extract(schedule_json,'$.auto_child_watch') END IS 1,
                    CASE WHEN json_valid(schedule_json)
                         THEN json_extract(schedule_json,'$.auto_mail_watch') END IS 1
               FROM scheduled_jobs WHERE id=?1",
            [job_id.to_string()],
            |row| {
                Ok(AutomaticWatch {
                    child: row.get(0)?,
                    mail: row.get(1)?,
                })
            },
        )
        .optional()?
        .unwrap_or_default())
}

/// # Errors
/// A database error.
pub fn mark_reused_mail_watch_on(
    conn: &Connection,
    owner: Uuid,
    wake_mode: &str,
) -> rusqlite::Result<usize> {
    // #8808: a reused manual watch becomes the mail watch; a child watch stays one.
    conn.execute(
        "UPDATE scheduled_jobs SET schedule_json=json_set(schedule_json,'$.auto_mail_watch',1)
          WHERE enabled=1 AND wake_session_id=?1 AND wake_mode=?2
            AND CASE WHEN json_valid(schedule_json)
                     THEN json_extract(schedule_json,'$.auto_child_watch') IS NOT 1 END
            AND NOT EXISTS (SELECT 1 FROM harness_manager_watches WHERE job_id=scheduled_jobs.id)",
        params![owner.to_string(), wake_mode],
    )
}

/// # Errors
/// A database error.
pub fn claim_child_watch_on(
    conn: &Connection,
    owner: Uuid,
    watched: Uuid,
) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE scheduled_jobs SET schedule_json=json_set(schedule_json,'$.auto_child_watch',1)
          WHERE enabled=1 AND wake_session_id=?1 AND wake_mode='on_terminal:' || ?2
            AND json_valid(schedule_json)
            AND NOT EXISTS (SELECT 1 FROM harness_manager_watches WHERE job_id=scheduled_jobs.id)",
        params![owner.to_string(), watched.to_string()],
    )
}

/// #9043: mark a settled owner's automatic mail watch, which stays armed for its sender's failed-delivery notice (#782) and must never resume the owner.
///
/// # Errors
/// A database error.
pub fn mark_owner_settled_on(
    conn: &Connection,
    job_id: Uuid,
    reason: &str,
) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE scheduled_jobs
            SET schedule_json=json_set(schedule_json,'$.owner_settled',1,
                                       '$.owner_settled_reason',?2)
          WHERE id=?1 AND enabled=1 AND json_valid(schedule_json)
            AND json_extract(schedule_json,'$.auto_mail_watch')=1",
        params![job_id.to_string(), reason],
    )
}

/// #9043: whether `job_id` is an automatic mail watch whose owner settled.
///
/// # Errors
/// A database error.
pub fn owner_settled_on(conn: &Connection, job_id: Uuid) -> rusqlite::Result<bool> {
    Ok(conn
        .query_row(
            "SELECT CASE WHEN json_valid(schedule_json)
                         THEN json_extract(schedule_json,'$.owner_settled') END IS 1
               FROM scheduled_jobs WHERE id=?1",
            [job_id.to_string()],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(false))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn watches(rows: &[(Uuid, Uuid, &str)]) -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE scheduled_jobs(id TEXT, schedule_json TEXT, enabled INTEGER,
                 wake_session_id TEXT, wake_mode TEXT);
             CREATE TABLE harness_manager_watches(job_id TEXT);",
        )
        .unwrap();
        for (id, owner, schedule) in rows {
            conn.execute(
                "INSERT INTO scheduled_jobs VALUES (?1, ?2, 1, ?3, 'on_terminal:x')",
                params![id.to_string(), schedule, owner.to_string()],
            )
            .unwrap();
        }
        conn
    }

    #[test]
    fn a_mail_arm_claims_a_manual_watch_and_leaves_a_child_watch_8808() {
        let (manual, child, owner) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let conn = watches(&[
            (manual, owner, "{}"),
            (child, owner, r#"{"auto_child_watch":1}"#),
        ]);

        assert_eq!(
            mark_reused_mail_watch_on(&conn, owner, "on_terminal:x").unwrap(),
            1
        );

        let claimed = automatic_watch_on(&conn, manual).unwrap();
        assert_eq!((claimed.child, claimed.mail), (false, true));
        let kept = automatic_watch_on(&conn, child).unwrap();
        assert_eq!((kept.child, kept.mail), (true, false));
    }

    #[test]
    fn a_launch_claims_the_watch_but_not_a_manager_watch_8808() {
        let (manual, manager, owner) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let watched = Uuid::new_v4();
        let conn = watches(&[(manual, owner, "{}"), (manager, owner, "{}")]);
        conn.execute(
            "UPDATE scheduled_jobs SET wake_mode='on_terminal:' || ?1",
            [watched.to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO harness_manager_watches VALUES (?1)",
            [manager.to_string()],
        )
        .unwrap();

        assert_eq!(claim_child_watch_on(&conn, owner, watched).unwrap(), 1);

        assert!(automatic_watch_on(&conn, manual).unwrap().child);
        assert!(!automatic_watch_on(&conn, manager).unwrap().child);
    }

    #[test]
    fn only_an_enabled_mail_watch_is_marked_owner_settled_9043() {
        let (mail, plain, owner) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let conn = watches(&[
            (mail, owner, r#"{"auto_mail_watch":1}"#),
            (plain, owner, "{}"),
        ]);

        assert_eq!(
            mark_owner_settled_on(&conn, mail, "topology_settled").unwrap(),
            1
        );
        assert_eq!(mark_owner_settled_on(&conn, plain, "x").unwrap(), 0);

        assert!(owner_settled_on(&conn, mail).unwrap());
        assert!(!owner_settled_on(&conn, plain).unwrap());
        assert!(automatic_watch_on(&conn, mail).unwrap().mail);
    }
}
