//! Turn metrics, context snapshots, and model segment persistence operations.

use super::Store;
use crate::error::{DaemonError, Result};
use rsi_common::types::{ModelSegment, TurnMetric};
use rsid_store::store::row_mappers::{ModelSegmentRow, TurnMetricRow};
use rusqlite::params;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TurnMetricTopUp {
    pub output_tokens: u64,
    pub thinking_tokens: u64,
    pub cache_creation_tokens: u64,
    pub cache_creation_5m_tokens: u64,
    pub cache_creation_1h_tokens: u64,
}

#[rsid_store_ext::store_ext(MetricsStore)]
impl Store {
    /// Insert a turn metric. Returns the assigned auto-increment ID.
    pub fn insert_turn_metric(&self, metric: &TurnMetric) -> Result<i64> {
        let tools_json = metric
            .tools_used
            .as_ref()
            .map(|t| serde_json::to_string(t))
            .transpose()
            .map_err(|e| DaemonError::Store(format!("failed to serialize tools_used: {}", e)))?;

        self.conn.execute(
            "INSERT INTO turn_metrics (session_id, turn_number, input_tokens,
             cache_creation_tokens, cache_read_tokens, output_tokens,
             stop_reason, tools_used, tool_count, created_at, model,
             thinking_tokens, cache_creation_1h_tokens, cache_creation_5m_tokens, service_tier)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
            params![
                metric.session_id.to_string(),
                metric.turn_number,
                metric.input_tokens as i64,
                metric.cache_creation_tokens as i64,
                metric.cache_read_tokens as i64,
                metric.output_tokens as i64,
                metric.stop_reason,
                tools_json,
                metric.tool_count as i32,
                metric.created_at.to_rfc3339(),
                metric.model,
                metric.thinking_tokens as i64,
                metric.cache_creation_1h_tokens as i64,
                metric.cache_creation_5m_tokens as i64,
                metric.service_tier,
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// # Errors
    /// Returns the SQL error of a failed update.
    pub fn add_result_output_to_turn_metric(
        &self,
        session_id: Uuid,
        turn_number: i32,
        top_up: TurnMetricTopUp,
    ) -> Result<bool> {
        let tokens = |value: u64| i64::try_from(value).unwrap_or(i64::MAX);
        let updated = self.conn.execute(
            "UPDATE turn_metrics
             SET output_tokens = output_tokens + ?3,
                 thinking_tokens = COALESCE(thinking_tokens, 0) + ?4,
                 cache_creation_tokens = COALESCE(cache_creation_tokens, 0) + ?5,
                 cache_creation_5m_tokens = COALESCE(cache_creation_5m_tokens, 0)
                     + CASE WHEN COALESCE(cache_creation_5m_tokens, 0)
                                 + COALESCE(cache_creation_1h_tokens, 0) + ?6 + ?7
                                 <= COALESCE(cache_creation_tokens, 0) + ?5
                            THEN ?6 ELSE 0 END,
                 cache_creation_1h_tokens = COALESCE(cache_creation_1h_tokens, 0)
                     + CASE WHEN COALESCE(cache_creation_5m_tokens, 0)
                                 + COALESCE(cache_creation_1h_tokens, 0) + ?6 + ?7
                                 <= COALESCE(cache_creation_tokens, 0) + ?5
                            THEN ?7 ELSE 0 END
             WHERE id = (SELECT MAX(id) FROM turn_metrics
                         WHERE session_id = ?1 AND turn_number = ?2)",
            params![
                session_id.to_string(),
                turn_number,
                tokens(top_up.output_tokens),
                tokens(top_up.thinking_tokens),
                tokens(top_up.cache_creation_tokens),
                tokens(top_up.cache_creation_5m_tokens),
                tokens(top_up.cache_creation_1h_tokens),
            ],
        )?;
        Ok(updated > 0)
    }

    /// Load all turn metrics for a session, ordered by turn number.
    pub fn load_turn_metrics(&self, session_id: Uuid) -> Result<Vec<TurnMetric>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, session_id, turn_number, input_tokens, cache_creation_tokens,
                    cache_read_tokens, output_tokens, stop_reason, tools_used, tool_count, created_at, model,
                    thinking_tokens, cache_creation_1h_tokens, cache_creation_5m_tokens, service_tier
             FROM turn_metrics WHERE session_id = ?1 ORDER BY turn_number ASC",
        )?;

        let rows = stmt
            .query_map(params![session_id.to_string()], |row| {
                Ok(TurnMetricRow {
                    id: row.get(0)?,
                    session_id_str: row.get(1)?,
                    turn_number: row.get(2)?,
                    input_tokens: row.get(3)?,
                    cache_creation_tokens: row.get(4)?,
                    cache_read_tokens: row.get(5)?,
                    output_tokens: row.get(6)?,
                    stop_reason: row.get(7)?,
                    tools_used_json: row.get(8)?,
                    tool_count: row.get(9)?,
                    created_at_str: row.get(10)?,
                    model: row.get(11)?,
                    thinking_tokens: row.get(12)?,
                    cache_creation_1h_tokens: row.get(13)?,
                    cache_creation_5m_tokens: row.get(14)?,
                    service_tier: row.get(15)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        rows.into_iter().map(|row| row.into_turn_metric()).collect()
    }

    /// Insert a context usage snapshot for crash recovery.
    pub fn insert_context_snapshot(&self, session_id: Uuid, tokens_used: u64) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO context_snapshots (session_id, tokens_used, created_at)
             VALUES (?1, ?2, ?3)",
            params![
                session_id.to_string(),
                tokens_used as i64,
                chrono::Utc::now().to_rfc3339(),
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Load the latest context snapshot for a session.
    /// Returns (tokens_used,) or None if no snapshots exist.
    pub fn load_latest_context_snapshot(&self, session_id: Uuid) -> Result<Option<u64>> {
        let result = self.conn.query_row(
            "SELECT tokens_used FROM context_snapshots
             WHERE session_id = ?1 ORDER BY created_at DESC LIMIT 1",
            params![session_id.to_string()],
            |row| row.get::<_, i64>(0),
        );
        match result {
            Ok(tokens) => Ok(Some(tokens as u64)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Load all model segments for a session, ordered by from_sequence ASC.
    pub fn load_model_segments(&self, session_id: Uuid) -> Result<Vec<ModelSegment>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, session_id, model_id, from_sequence, to_sequence, created_at
             FROM model_segments
             WHERE session_id = ?1
             ORDER BY from_sequence ASC",
        )?;

        let rows = stmt
            .query_map(params![session_id.to_string()], |row| {
                Ok(ModelSegmentRow {
                    id: row.get(0)?,
                    session_id_str: row.get(1)?,
                    model_id: row.get(2)?,
                    from_sequence: row.get(3)?,
                    to_sequence: row.get(4)?,
                    created_at_str: row.get(5)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;

        rows.into_iter()
            .map(|row| row.into_model_segment())
            .collect()
    }

    /// Get the model for a specific event sequence number.
    /// Returns None if no segment covers that sequence.
    pub fn get_model_at_sequence(&self, session_id: Uuid, sequence: i32) -> Result<Option<String>> {
        let result = self.conn.query_row(
            "SELECT model_id FROM model_segments
             WHERE session_id = ?1
               AND from_sequence <= ?2
               AND (to_sequence IS NULL OR to_sequence >= ?2)
             LIMIT 1",
            params![session_id.to_string(), sequence],
            |row| row.get(0),
        );

        match result {
            Ok(model) => Ok(Some(model)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Record a new model segment, closing the previous active segment.
    /// Returns the new segment ID.
    pub fn create_model_segment(
        &self,
        session_id: Uuid,
        model_id: &str,
        from_sequence: i32,
    ) -> Result<i64> {
        let tx = self.conn.unchecked_transaction()?;

        // Close previous active segment by setting to_sequence = from_sequence - 1
        tx.execute(
            "UPDATE model_segments
             SET to_sequence = ?1
             WHERE session_id = ?2 AND to_sequence IS NULL",
            params![from_sequence - 1, session_id.to_string()],
        )?;

        // Insert new active segment
        let now = chrono::Utc::now().to_rfc3339();
        tx.execute(
            "INSERT INTO model_segments (session_id, model_id, from_sequence, to_sequence, created_at)
             VALUES (?1, ?2, ?3, NULL, ?4)",
            params![session_id.to_string(), model_id, from_sequence, now],
        )?;

        let new_id = tx.last_insert_rowid();
        tx.commit()?;
        Ok(new_id)
    }
}

#[cfg(test)]
mod tests {
    use super::{MetricsStore, Store, TurnMetric, TurnMetricTopUp, Uuid};
    use crate::prelude::SessionDiagnosticsStore;
    use rsi_common::types::{NewSessionDiagnosticV1, SessionDiagnosticLevelV1};
    use rsid_store::test_support::{make_test_event, make_test_session};
    fn row(session_id: Uuid) -> TurnMetric {
        TurnMetric {
            id: 0,
            session_id,
            turn_number: 1,
            input_tokens: 40,
            cache_creation_tokens: 0,
            cache_read_tokens: 0,
            output_tokens: 3,
            stop_reason: None,
            tools_used: None,
            tool_count: 0,
            created_at: chrono::Utc::now(),
            model: Some("us.anthropic.claude-opus-5-5-v1:0".to_string()),
            thinking_tokens: 0,
            cache_creation_1h_tokens: 0,
            cache_creation_5m_tokens: 0,
            service_tier: None,
        }
    }
    #[test]
    fn result_output_amends_only_the_newest_launch_row_of_that_turn_7763() {
        let store = Store::open_in_memory().unwrap();
        let session = rsid_store::test_support::test_session(Uuid::new_v4(), "/tmp/test".into());
        store.insert_session(&session).unwrap();
        let first_launch = store.insert_turn_metric(&row(session.id)).unwrap();
        let resume = store.insert_turn_metric(&row(session.id)).unwrap();

        assert!(
            store
                .add_result_output_to_turn_metric(
                    session.id,
                    1,
                    TurnMetricTopUp {
                        output_tokens: 897,
                        thinking_tokens: 120,
                        cache_creation_tokens: 2_000,
                        cache_creation_5m_tokens: 500,
                        cache_creation_1h_tokens: 1_500,
                    },
                )
                .unwrap()
        );
        assert!(
            !store
                .add_result_output_to_turn_metric(
                    session.id,
                    7,
                    TurnMetricTopUp {
                        output_tokens: 1,
                        ..TurnMetricTopUp::default()
                    },
                )
                .unwrap(),
            "no row of that turn: nothing to amend"
        );

        let rows = store.load_turn_metrics(session.id).unwrap();
        let by_id = |id: i64| rows.iter().find(|m| m.id == id).unwrap();
        assert_eq!(by_id(first_launch).output_tokens, 3);
        assert_eq!(by_id(resume).output_tokens, 900);
        assert_eq!(by_id(resume).thinking_tokens, 120);
        assert_eq!(
            (
                by_id(resume).cache_creation_tokens,
                by_id(resume).cache_creation_5m_tokens,
                by_id(resume).cache_creation_1h_tokens,
            ),
            (2_000, 500, 1_500)
        );
        assert_eq!(by_id(first_launch).cache_creation_1h_tokens, 0);

        assert!(
            store
                .add_result_output_to_turn_metric(
                    session.id,
                    1,
                    TurnMetricTopUp {
                        cache_creation_tokens: 100,
                        cache_creation_1h_tokens: 400,
                        ..TurnMetricTopUp::default()
                    },
                )
                .unwrap()
        );
        let rows = store.load_turn_metrics(session.id).unwrap();
        let resumed = rows.iter().find(|m| m.id == resume).unwrap();
        assert_eq!(
            (
                resumed.cache_creation_tokens,
                resumed.cache_creation_5m_tokens,
                resumed.cache_creation_1h_tokens,
            ),
            (2_100, 500, 1_500),
            "a split the row's total cannot hold stays unclassified"
        );
        for metric in &rows {
            assert!(
                metric.cache_creation_5m_tokens + metric.cache_creation_1h_tokens
                    <= metric.cache_creation_tokens
            );
        }
    }

    #[test]
    fn turn_metric_carries_the_cache_ttl_split() {
        let store =
            Store::open_in_memory_via_migrations_for_test().expect("blank store migrates to head");
        let session = make_test_session();
        store.insert_session(&session).expect("session inserts");

        let metric = TurnMetric {
            id: 0,
            session_id: session.id,
            turn_number: 1,
            input_tokens: 100,
            cache_creation_tokens: 7411,
            cache_read_tokens: 20,
            output_tokens: 50,
            stop_reason: Some("end_turn".to_string()),
            tools_used: None,
            tool_count: 0,
            created_at: chrono::Utc::now(),
            model: Some("claude-opus-5".to_string()),
            thinking_tokens: 640,
            cache_creation_1h_tokens: 7411,
            cache_creation_5m_tokens: 0,
            service_tier: Some("standard".to_string()),
        };
        store
            .insert_turn_metric(&metric)
            .expect("turn metric inserts");

        let loaded = store.load_turn_metrics(session.id).expect("metrics load");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].thinking_tokens, 640);
        assert_eq!(loaded[0].cache_creation_1h_tokens, 7411);
        assert_eq!(loaded[0].cache_creation_5m_tokens, 0);
        assert_eq!(loaded[0].service_tier.as_deref(), Some("standard"));
        // Pre-existing counters unchanged.
        assert_eq!(loaded[0].input_tokens, 100);
        assert_eq!(loaded[0].cache_creation_tokens, 7411);
        assert_eq!(loaded[0].output_tokens, 50);
    }

    #[test]
    fn session_execution_projection_purge_guard_preserves_retained_history() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("projection-purge.sqlite");
        let session = make_test_session();
        let original_projection;
        {
            let store = Store::open(&database).unwrap();
            store.insert_session(&session).unwrap();
            store.insert_event(&make_test_event(session.id, 1)).unwrap();
            store.insert_context_snapshot(session.id, 42_000).unwrap();
            store
                .install_session_diagnostics_schema_for_test()
                .expect("install diagnostics schema");
            store
                .insert_session_diagnostic(&NewSessionDiagnosticV1 {
                    session_id: session.id,
                    timestamp: chrono::Utc::now(),
                    level: SessionDiagnosticLevelV1::Warn,
                    message: "test diagnostic for purge".to_string(),
                    fields: None,
                })
                .expect("insert diagnostic");
            store
                .create_model_segment(session.id, "claude-sonnet-5", 0)
                .unwrap();
            let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
            store
                .conn
                .execute(
                    "INSERT INTO turn_metrics(session_id,turn_number,created_at)
                 VALUES(?1,1,?2)",
                    rusqlite::params![session.id.to_string(), &now],
                )
                .unwrap();
            store
                .conn
                .execute(
                    "INSERT INTO approvals(id,session_id,tool_name,tool_input,status,created_at)
                 VALUES(?1,?2,'Bash','{}','pending',?3)",
                    rusqlite::params![Uuid::new_v4().to_string(), session.id.to_string(), &now],
                )
                .unwrap();
            store
                .conn
                .execute(
                    "INSERT INTO offloaded_content
                    (session_id,event_sequence,content_hash,original_content,byte_size,created_at)
                 VALUES(?1,1,'sha256:test','payload',7,?2)",
                    rusqlite::params![session.id.to_string(), &now],
                )
                .unwrap();

            original_projection = store
            .conn
            .query_row(
                "SELECT schema_version,projection_version,canonical_repo_dir,custody_id,custody_generation
                 FROM session_execution_projections WHERE session_id=?1",
                [session.id.to_string()],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, Option<i64>>(4)?,
                    ))
                },
            )
            .unwrap();
            let projection_delete = store
                .conn
                .execute(
                    "DELETE FROM session_execution_projections WHERE session_id=?1",
                    [session.id.to_string()],
                )
                .unwrap_err();
            assert!(
                projection_delete
                    .to_string()
                    .contains("sandbox custody projections are retained history")
            );
            let raw_parent_delete = store
                .conn
                .execute("DELETE FROM sessions WHERE id=?1", [session.id.to_string()])
                .unwrap_err();
            assert!(
                raw_parent_delete
                    .to_string()
                    .contains("session purge requires retained terminal execution projection")
            );

            store.purge_session(session.id).unwrap();
            assert!(store.get_session(session.id).unwrap().is_none());
            for table in [
                "model_segments",
                "turn_metrics",
                "approvals",
                "offloaded_content",
                "context_snapshots",
                "conversation_events",
                "session_diagnostics",
            ] {
                assert_eq!(
                    store
                        .conn
                        .query_row(
                            &format!("SELECT count(*) FROM {table} WHERE session_id=?1"),
                            [session.id.to_string()],
                            |row| row.get::<_, i64>(0),
                        )
                        .unwrap(),
                    0,
                    "purge retained ordinary child data in {table}"
                );
            }
        }

        let reopened = Store::open(&database).expect("reopen retained projection");
        let retained = reopened
            .conn
            .query_row(
                "SELECT schema_version,projection_version,canonical_repo_dir,custody_id,
                    custody_generation,execution_state,freshness,effective_cwd,
                    validated_at,error_code,updated_at
             FROM session_execution_projections WHERE session_id=?1",
                [session.id.to_string()],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, Option<i64>>(4)?,
                        row.get::<_, String>(5)?,
                        row.get::<_, String>(6)?,
                        row.get::<_, Option<String>>(7)?,
                        row.get::<_, Option<String>>(8)?,
                        row.get::<_, Option<String>>(9)?,
                        row.get::<_, String>(10)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(
            (
                &retained.0,
                &retained.1,
                &retained.2,
                &retained.3,
                &retained.4
            ),
            (
                &original_projection.0,
                &original_projection.1,
                &original_projection.2,
                &original_projection.3,
                &original_projection.4,
            )
        );
        assert_eq!(retained.5, "historical_purged");
        assert_eq!(retained.6, "verified");
        assert!(retained.7.is_none());
        assert_eq!(retained.8.as_ref().map(String::len), Some(30));
        assert!(retained.9.is_none());
        assert_eq!(retained.10.len(), 30);
        assert!(
            reopened
                .conn
                .execute(
                    "DELETE FROM session_execution_projections WHERE session_id=?1",
                    [session.id.to_string()],
                )
                .is_err()
        );
    }
}
