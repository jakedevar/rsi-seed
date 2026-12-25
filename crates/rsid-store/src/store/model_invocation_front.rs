//! #7504: the front of a Harness model request, and the tools its response
//! called, on the call's ledger row.
//!
//! Observation only: admission, settlement, cost and routing never read these
//! columns. `rsi-diag harness-context` reports them per route and role.

use super::Store;
use crate::error::Result;
use rsi_common::model_request_front::{CallTelemetry, PreviousFront};
use rusqlite::{OptionalExtension, params};

const RECORD_FRONT_SQL: &str = "UPDATE model_invocations
     SET tool_count=?2, tool_spec_bytes=?3, front_fingerprint=?4,
         front_change=COALESCE(?5, front_change),
         front_tool_names_json=COALESCE(?6, front_tool_names_json)
     WHERE id=?1";

/// #7529: the session's last ordinary front. A step's own narrowing (wrap-up,
/// final-answer or length retry, hosted fallback) is not the front the next
/// turn returns to, so it is skipped; an unchanged row carries no names and
/// equals the named row before it.
const LAST_FRONT_SQL: &str = "SELECT front_fingerprint, front_tool_names_json, tool_spec_bytes
     FROM model_invocations
     WHERE session_id=?1 AND purpose='session.harness.turn'
       AND front_fingerprint IS NOT NULL AND front_tool_names_json IS NOT NULL
       AND front_change NOT IN
           ('wrap_up','final_answer_retry','length_retry','hosted_fallback')
     ORDER BY created_at DESC, rowid DESC LIMIT 1";

const RECORD_CALLED_TOOLS_SQL: &str =
    "UPDATE model_invocations SET called_tools_json=?2 WHERE id=?1";

impl Store {
    /// Record `telemetry` on the row of `invocation_id`. A missing row records
    /// nothing. An unchanged front keeps the change and tool names already
    /// recorded on the row, so the streaming fallback's re-observe of the same
    /// request does not erase them (#7529).
    ///
    /// # Errors
    ///
    /// Returns the SQL error of a failed statement.
    pub fn record_model_invocation_telemetry(
        &self,
        invocation_id: uuid::Uuid,
        telemetry: &CallTelemetry,
    ) -> Result<()> {
        let id = invocation_id.to_string();
        match telemetry {
            CallTelemetry::Front(front) => {
                let names = front
                    .tool_names
                    .as_ref()
                    .map(serde_json::to_string)
                    .transpose()?;
                self.conn.execute(
                    RECORD_FRONT_SQL,
                    params![
                        id,
                        i64::from(front.tool_count),
                        i64::try_from(front.tool_spec_bytes).unwrap_or(i64::MAX),
                        front.fingerprint,
                        front.change.map(|change| change.as_str()),
                        names,
                    ],
                )?;
            }
            CallTelemetry::CalledTools(names) => {
                let names = serde_json::to_string(names)?;
                self.conn
                    .execute(RECORD_CALLED_TOOLS_SQL, params![id, names])?;
            }
        }
        Ok(())
    }

    /// The last ordinary front `session_id` recorded, if any (#7529). Rows whose
    /// names do not parse are treated as absent.
    ///
    /// # Errors
    ///
    /// Returns the SQL error of a failed read.
    pub fn last_harness_front(&self, session_id: uuid::Uuid) -> Result<Option<PreviousFront>> {
        let row = self
            .conn
            .query_row(LAST_FRONT_SQL, [session_id.to_string()], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                ))
            })
            .optional()?;
        let Some((fingerprint, names, bytes)) = row else {
            return Ok(None);
        };
        Ok(serde_json::from_str(&names)
            .ok()
            .map(|tool_names| PreviousFront {
                fingerprint,
                tool_names,
                tool_spec_bytes: bytes.and_then(|bytes| u64::try_from(bytes).ok()),
            }))
    }
}

#[cfg(all(
    test,
    any(not(feature = "test-shard-mode"), feature = "test-shard-store-01")
))]
mod tests {
    use super::*;
    use rsi_common::model_request_front::{FrontChange, ModelRequestFront};
    use uuid::Uuid;

    type FrontRow = (
        Option<i64>,
        Option<i64>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );

    fn front_row(store: &Store, id: Uuid) -> FrontRow {
        store
            .conn
            .query_row(
                "SELECT tool_count, tool_spec_bytes, front_fingerprint, front_change,
                        front_tool_names_json, called_tools_json
                 FROM model_invocations WHERE id=?1",
                [id.to_string()],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )
            .unwrap()
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn recorded_telemetry_lands_on_its_invocation_row() {
        let store = Store::open_in_memory().unwrap();
        let id = Uuid::new_v4();
        store
            .conn
            .execute(
                "INSERT INTO model_invocations
                   (id,purpose,invocation_kind,foreground,paid_risk,admission_status,status,
                    trigger_source,provider,created_at)
                 VALUES (?1,'session.harness.turn','session_lifecycle','foreground','paid',
                         'admitted','running','test','Harness','2026-11-21T00:00:00.000000000Z')",
                [id.to_string()],
            )
            .unwrap();
        assert_eq!(front_row(&store, id), (None, None, None, None, None, None));

        let front = ModelRequestFront {
            tool_count: 2,
            tool_spec_bytes: 1234,
            fingerprint: "sha256:abc".to_string(),
            change: Some(FrontChange::WrapUp),
            tool_names: Some(vec!["shell".to_string(), "grep".to_string()]),
        };
        store
            .record_model_invocation_telemetry(id, &CallTelemetry::Front(front.clone()))
            .unwrap();
        store
            .record_model_invocation_telemetry(
                id,
                &CallTelemetry::CalledTools(vec!["grep".to_string()]),
            )
            .unwrap();
        assert_eq!(
            front_row(&store, id),
            (
                Some(2),
                Some(1234),
                Some("sha256:abc".to_string()),
                Some("wrap_up".to_string()),
                Some(r#"["shell","grep"]"#.to_string()),
                Some(r#"["grep"]"#.to_string()),
            )
        );

        let unchanged = ModelRequestFront {
            change: None,
            tool_names: None,
            ..front
        };
        store
            .record_model_invocation_telemetry(id, &CallTelemetry::Front(unchanged))
            .unwrap();
        // #7529: a re-observe of the same request (the hosted streaming
        // fallback) reads as unchanged; it keeps the change and tool names the
        // first write recorded.
        let (_, _, _, change, names, called) = front_row(&store, id);
        assert_eq!(
            (change, names, called),
            (
                Some("wrap_up".to_string()),
                Some(r#"["shell","grep"]"#.to_string()),
                Some(r#"["grep"]"#.to_string()),
            )
        );
    }

    /// #7529: the next turn compares against the session's last ordinary
    /// front: a later wrap-up row and another session's row are skipped.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn the_last_ordinary_front_of_the_session_is_read_back() {
        let store = Store::open_in_memory().unwrap();
        let session = Uuid::new_v4();
        assert_eq!(store.last_harness_front(session).unwrap(), None);
        let row = |session: Uuid, at: &str, change: Option<FrontChange>, names: &[&str]| {
            let id = Uuid::new_v4();
            store
                .conn
                .execute(
                    "INSERT INTO model_invocations
                       (id,purpose,invocation_kind,foreground,paid_risk,admission_status,
                        status,trigger_source,provider,session_id,created_at)
                     VALUES (?1,'session.harness.turn','session_lifecycle','foreground','paid',
                             'admitted','running','test','Harness',?2,?3)",
                    params![id.to_string(), session.to_string(), at],
                )
                .unwrap();
            let front = ModelRequestFront {
                tool_count: u32::try_from(names.len()).unwrap(),
                tool_spec_bytes: 10 * names.len() as u64,
                fingerprint: format!("sha256:{}", names.join("-")),
                change,
                tool_names: change.map(|_| names.iter().map(|n| (*n).to_string()).collect()),
            };
            store
                .record_model_invocation_telemetry(id, &CallTelemetry::Front(front))
                .unwrap();
        };
        row(
            session,
            "2026-11-21T00:00:01.000000000Z",
            Some(FrontChange::Initial),
            &["a"],
        );
        row(
            session,
            "2026-11-21T00:00:02.000000000Z",
            Some(FrontChange::ToolReveal),
            &["a", "b"],
        );
        row(session, "2026-11-21T00:00:03.000000000Z", None, &["a", "b"]);
        row(
            session,
            "2026-11-21T00:00:04.000000000Z",
            Some(FrontChange::WrapUp),
            &["b"],
        );
        row(
            Uuid::new_v4(),
            "2026-11-21T00:00:05.000000000Z",
            Some(FrontChange::Initial),
            &["z"],
        );
        assert_eq!(
            store.last_harness_front(session).unwrap(),
            Some(PreviousFront {
                fingerprint: "sha256:a-b".to_string(),
                tool_names: vec!["a".to_string(), "b".to_string()],
                tool_spec_bytes: Some(20),
            })
        );
    }
}
