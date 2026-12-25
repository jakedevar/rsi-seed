use super::registry::TURN_BOUND_BACKGROUND_PURPOSES;
use rsi_common::model_control::ModelInvocationPurpose;
use rusqlite::{Connection, OptionalExtension, params};
use uuid::Uuid;

pub const fn role_provider_keys(purpose: ModelInvocationPurpose) -> &'static [&'static str] {
    match purpose {
        ModelInvocationPurpose::SessionTitle => &["title_model_provider"],
        ModelInvocationPurpose::SessionSummary => &[
            "session_summary_model_provider",
            "memory_model_fallback_provider",
        ],
        ModelInvocationPurpose::StallClassifier => &["stall_classifier_model_provider"],
        ModelInvocationPurpose::MemoryObservationExtract => &["memory_model_fallback_provider"],
        ModelInvocationPurpose::DreamConsolidation => &["dream_model_provider"],
        _ => &[],
    }
}

pub fn saved_role_pick(
    conn: &Connection,
    purpose: ModelInvocationPurpose,
    provider: Option<&str>,
) -> rusqlite::Result<bool> {
    let Some(provider) = provider else {
        return Ok(false);
    };
    for key in role_provider_keys(purpose) {
        let saved: Option<String> = conn
            .query_row(
                "SELECT value FROM daemon_settings WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()?;
        if saved.is_some_and(|value| {
            value
                .trim()
                .trim_matches('"')
                .eq_ignore_ascii_case(provider)
        }) {
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn turn_bound_background(
    conn: &Connection,
    purpose: ModelInvocationPurpose,
    parent: Option<Uuid>,
    session: Option<Uuid>,
) -> rusqlite::Result<bool> {
    let (Some(parent), Some(session)) = (parent, session) else {
        return Ok(false);
    };
    if !TURN_BOUND_BACKGROUND_PURPOSES.contains(&purpose) {
        return Ok(false);
    }
    Ok(conn
        .query_row(
            "SELECT 1 FROM model_invocations WHERE id = ?1 AND session_id = ?2
               AND admission_status = 'admitted' AND foreground = 'foreground'",
            params![parent.to_string(), session.to_string()],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conn_with(rows: &[(&str, &str)]) -> Connection {
        let conn = Connection::open_in_memory().expect("db");
        conn.execute_batch("CREATE TABLE daemon_settings (key TEXT PRIMARY KEY, value TEXT)")
            .expect("table");
        for (key, value) in rows {
            conn.execute(
                "INSERT INTO daemon_settings VALUES (?1, ?2)",
                params![key, value],
            )
            .expect("row");
        }
        conn
    }

    #[test]
    fn a_saved_provider_pick_authorizes_its_role_and_an_unset_role_does_not() {
        let conn = conn_with(&[
            ("title_model_provider", "Claude"),
            ("session_summary_model_provider", "\"Codex\""),
            ("stall_classifier_model_provider", "Codex"),
        ]);
        for (purpose, provider) in [
            (ModelInvocationPurpose::SessionTitle, "claude"),
            (ModelInvocationPurpose::SessionSummary, "Codex"),
            (ModelInvocationPurpose::StallClassifier, "Codex"),
        ] {
            assert!(
                saved_role_pick(&conn, purpose, Some(provider)).expect("read"),
                "{purpose}"
            );
        }
        for (purpose, provider) in [
            (ModelInvocationPurpose::SessionTitle, "Codex"),
            (ModelInvocationPurpose::DreamConsolidation, "Claude"),
            (ModelInvocationPurpose::PromptCompile, "Claude"),
        ] {
            assert!(
                !saved_role_pick(&conn, purpose, Some(provider)).expect("read"),
                "{purpose}"
            );
        }
        assert!(!saved_role_pick(&conn, ModelInvocationPurpose::SessionTitle, None).expect("read"));
    }
}
