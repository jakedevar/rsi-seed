use super::Store;
use crate::error::Result;
use rsi_common::types::{NewSessionDiagnosticV1, SessionDiagnosticV1};
use rsid_store::store::session_diagnostics::SessionDiagnostics;
use uuid::Uuid;

#[rsid_store_ext::store_ext(SessionDiagnosticsStore)]
impl Store {
    pub fn insert_session_diagnostic(&self, diagnostic: &NewSessionDiagnosticV1) -> Result<i64> {
        SessionDiagnostics { conn: &self.conn }.insert_session_diagnostic(diagnostic)
    }

    pub fn list_session_diagnostics(
        &self,
        session_id: Uuid,
        after_id: Option<i64>,
        limit: u32,
    ) -> Result<Vec<SessionDiagnosticV1>> {
        SessionDiagnostics { conn: &self.conn }
            .list_session_diagnostics(session_id, after_id, limit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsi_common::types::SessionDiagnosticLevelV1;
    use rsid_store::test_support::make_test_session;

    #[test]
    fn session_diagnostics_are_bounded_and_page_in_stable_id_order() {
        let store = Store::open_in_memory().expect("open store");
        let session = make_test_session();
        store.insert_session(&session).expect("insert session");
        store
            .install_session_diagnostics_schema_for_test()
            .expect("install diagnostics schema");

        let make_diagnostic = |level, message: &str| NewSessionDiagnosticV1 {
            session_id: session.id,
            timestamp: chrono::DateTime::from_timestamp(1_767_312_000, 0).unwrap(),
            level,
            message: message.to_string(),
            fields: Some(serde_json::json!({"source": "provider"})),
        };
        let first_id = store
            .insert_session_diagnostic(&make_diagnostic(
                SessionDiagnosticLevelV1::Warn,
                "Provider emitted a diagnostic event",
            ))
            .expect("insert warning");
        let repeated_id = store
            .insert_session_diagnostic(&NewSessionDiagnosticV1 {
                timestamp: chrono::DateTime::from_timestamp(1_767_312_000, 0).unwrap()
                    + chrono::Duration::seconds(2),
                ..make_diagnostic(
                    SessionDiagnosticLevelV1::Warn,
                    "Provider emitted a diagnostic event",
                )
            })
            .expect("coalesce repeated warning");
        assert_eq!(
            repeated_id, first_id,
            "identical repeats retain the logical row id"
        );
        let second_id = store
            .insert_session_diagnostic(&make_diagnostic(
                SessionDiagnosticLevelV1::Error,
                "Provider reported a terminal error",
            ))
            .expect("insert error");

        let first_page = store
            .list_session_diagnostics(session.id, None, 1)
            .expect("read first page");
        assert_eq!(first_page.len(), 1);
        assert_eq!(first_page[0].id, first_id);
        assert_eq!(first_page[0].level, SessionDiagnosticLevelV1::Warn);
        assert_eq!(first_page[0].occurrence_count, 2);
        assert!(first_page[0].last_seen > first_page[0].timestamp);
        assert_eq!(
            first_page[0].fields,
            Some(serde_json::json!({"source": "provider"}))
        );

        let second_page = store
            .list_session_diagnostics(session.id, Some(first_id), 1)
            .expect("read second page");
        assert_eq!(second_page.len(), 1);
        assert_eq!(second_page[0].id, second_id);
        assert_eq!(second_page[0].level, SessionDiagnosticLevelV1::Error);
        assert!(
            store
                .list_session_diagnostics(session.id, Some(0), 1)
                .is_err()
        );
        assert!(
            store
                .list_session_diagnostics(session.id, None, 101)
                .is_err()
        );
        assert!(
            store
                .insert_session_diagnostic(&make_diagnostic(
                    SessionDiagnosticLevelV1::Warn,
                    &"x".repeat(
                        rsid_store::store::session_diagnostics::MAX_SESSION_DIAGNOSTIC_MESSAGE_BYTES
                            + 1
                    ),
                ))
                .is_err()
        );
        let malformed_fields = NewSessionDiagnosticV1 {
            session_id: session.id,
            timestamp: chrono::DateTime::from_timestamp(1_767_312_000, 0).unwrap(),
            level: SessionDiagnosticLevelV1::Warn,
            message: "Malformed diagnostic fields".to_string(),
            fields: Some(serde_json::json!(["expected object"])),
        };
        assert!(store.insert_session_diagnostic(&malformed_fields).is_err());
        let oversized_fields = NewSessionDiagnosticV1 {
            fields: Some(serde_json::json!({
                "payload": "x".repeat(rsid_store::store::session_diagnostics::MAX_SESSION_DIAGNOSTIC_FIELDS_BYTES)
            })),
            ..make_diagnostic(
                SessionDiagnosticLevelV1::Error,
                "Oversized diagnostic fields",
            )
        };
        assert!(store.insert_session_diagnostic(&oversized_fields).is_err());

        store
            .install_session_diagnostics_schema_for_test()
            .expect("migration schema installation is idempotent");
        assert_eq!(
            store
                .list_session_diagnostics(session.id, None, 10)
                .expect("read diagnostics after idempotent install")
                .len(),
            2
        );
    }

    #[test]
    fn session_diagnostics_retention_caps_each_session() {
        use rsid_store::store::session_diagnostics::{
            MAX_SESSION_DIAGNOSTIC_PAGE_SIZE, MAX_SESSION_DIAGNOSTICS_PER_SESSION,
        };

        let store = Store::open_in_memory().expect("open store");
        let session = make_test_session();
        store.insert_session(&session).expect("insert session");
        store.install_session_diagnostics_schema_for_test().unwrap();
        let start = chrono::DateTime::from_timestamp(1_767_312_000, 0).unwrap();
        for index in 0..=MAX_SESSION_DIAGNOSTICS_PER_SESSION {
            store
                .insert_session_diagnostic(&NewSessionDiagnosticV1 {
                    session_id: session.id,
                    timestamp: start + chrono::Duration::seconds(index as i64),
                    level: SessionDiagnosticLevelV1::Warn,
                    message: format!("distinct diagnostic {index}"),
                    fields: None,
                })
                .expect("insert bounded diagnostic");
        }
        let diagnostics = store
            .list_session_diagnostics(session.id, None, MAX_SESSION_DIAGNOSTIC_PAGE_SIZE)
            .unwrap();
        assert_eq!(diagnostics.len(), MAX_SESSION_DIAGNOSTIC_PAGE_SIZE as usize);
        let count: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM session_diagnostics WHERE session_id=?1",
                [session.id.to_string()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count as usize, MAX_SESSION_DIAGNOSTICS_PER_SESSION);
        assert_eq!(diagnostics[0].message, "distinct diagnostic 1");
    }

    #[test]
    fn session_diagnostics_retention_caps_global_rows_by_last_seen() {
        use rsid_store::store::session_diagnostics::MAX_SESSION_DIAGNOSTICS_GLOBAL;

        let store = Store::open_in_memory().expect("open store");
        store.install_session_diagnostics_schema_for_test().unwrap();
        let sessions: Vec<_> = (0..40)
            .map(|_| {
                let session = make_test_session();
                store.insert_session(&session).unwrap();
                session
            })
            .collect();
        store
            .conn
            .execute_batch("CREATE TEMP TABLE diagnostic_sessions (id TEXT NOT NULL);")
            .unwrap();
        {
            let mut statement = store
                .conn
                .prepare("INSERT INTO diagnostic_sessions(id) VALUES (?1)")
                .unwrap();
            for session in &sessions {
                statement.execute([session.id.to_string()]).unwrap();
            }
        }
        store
            .conn
            .execute(
                "WITH RECURSIVE seq(n) AS (
             SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < ?1
         )
         INSERT INTO session_diagnostics(session_id,timestamp,last_seen,level,message)
         SELECT (SELECT id FROM diagnostic_sessions WHERE rowid=((n-1)%40)+1),
                printf('2026-01-01T00:00:00.%09dZ', n),
                printf('2026-01-01T00:00:00.%09dZ', n),
                'WARN', printf('seed-%d', n)
         FROM seq",
                [MAX_SESSION_DIAGNOSTICS_GLOBAL as i64],
            )
            .expect("seed the full global retention window");

        store
            .insert_session_diagnostic(&NewSessionDiagnosticV1 {
                session_id: sessions[0].id,
                timestamp: chrono::DateTime::from_timestamp(1_767_312_000, 0).unwrap(),
                level: SessionDiagnosticLevelV1::Error,
                message: "newest diagnostic".to_string(),
                fields: None,
            })
            .expect("insert one row beyond the global cap");

        let total: i64 = store
            .conn
            .query_row("SELECT count(*) FROM session_diagnostics", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(total as usize, MAX_SESSION_DIAGNOSTICS_GLOBAL);
        let oldest_seed: Option<String> = store
            .conn
            .query_row(
                "SELECT message FROM session_diagnostics ORDER BY last_seen,id LIMIT 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(oldest_seed.as_deref(), Some("seed-2"));
        let newest_present: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM session_diagnostics WHERE message='newest diagnostic'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(newest_present, 1);
    }
}
