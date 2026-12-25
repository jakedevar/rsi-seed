use crate::error::Result;
use rsi_common::review_policy_paths::PRE_LAND_REVIEW_LABELS;
use rusqlite::{Connection, params};
use uuid::Uuid;

// #8695: every Issue the filing session or its rotation predecessors worked for, whether or not that binding is still live.
const SOURCE_ISSUE_LABELS_SQL: &str = "
WITH RECURSIVE lineage(id) AS (
  SELECT ?1
  UNION
  SELECT s.continued_from FROM lineage l JOIN sessions s ON s.id=l.id
   WHERE s.continued_from IS NOT NULL
),
launches(project_id, issue_id, review_of) AS (
  SELECT o.project_id,
         json_extract(o.payload_json,'$.issue_binding.issue_id'),
         json_extract(o.payload_json,'$.issue_binding.review_of')
    FROM lineage l CROSS JOIN harness_manager_v2_operations o
      ON o.target_session_id=l.id AND o.kind='lifecycle_action'
)
SELECT i.labels FROM launches b CROSS JOIN issues i
  ON i.id=b.issue_id AND i.project_id=b.project_id
UNION ALL
SELECT i.labels FROM launches b CROSS JOIN issues i
  ON i.project_id=b.project_id AND i.display_number=b.review_of
UNION ALL
SELECT i.labels FROM lineage l
  JOIN topology_node_attempts a ON a.session_id=l.id
  JOIN topology_executions e ON e.id=a.execution_id
  JOIN issues i ON i.project_id=e.project_id
   AND i.display_number=json_extract(e.input_json,'$.issue.display_number')
 WHERE json_extract(e.input_json,'$.issue.project_id')=e.project_id
UNION ALL
SELECT i.labels FROM sessions s JOIN issues i ON i.project_id=s.project_id
 WHERE s.id=?1 AND i.display_number=?2";

const ISSUE_EXISTS_SQL: &str = "SELECT EXISTS(SELECT 1 FROM issues WHERE id=?1)";

// #8695: an agent-filed Issue carries its source Issues' pre-land review labels, so auto-dispatch never sees it without them.
pub fn filed_review_labels(
    conn: &Connection,
    caller: Uuid,
    id: Uuid,
    submitted: &[String],
    recorded: Option<Vec<String>>,
    source_issue: Option<u32>,
) -> Result<Vec<String>> {
    // #8695: a retry repeats what its create recorded, whatever the source Issue says now.
    if let Some(recorded) = recorded {
        let repeats = recorded.strip_prefix(submitted).is_some_and(|added| {
            added
                .iter()
                .all(|label| PRE_LAND_REVIEW_LABELS.contains(&label.as_str()))
        });
        return Ok(if repeats {
            recorded
        } else {
            submitted.to_vec()
        });
    }
    let mut labels = submitted.to_vec();
    if conn.query_row(ISSUE_EXISTS_SQL, [id.to_string()], |row| {
        row.get::<_, bool>(0)
    })? {
        return Ok(labels);
    }
    let mut statement = conn.prepare(SOURCE_ISSUE_LABELS_SQL)?;
    let sources = statement
        .query_map(params![caller.to_string(), source_issue], |row| {
            row.get::<_, String>(0)
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut declared = Vec::new();
    for source in sources {
        declared.extend(serde_json::from_str::<Vec<String>>(&source)?);
    }
    let carries = |labels: &[String], wanted: &str| {
        labels
            .iter()
            .any(|label| label.trim().eq_ignore_ascii_case(wanted))
    };
    labels.extend(
        PRE_LAND_REVIEW_LABELS
            .into_iter()
            .filter(|label| carries(&declared, label) && !carries(submitted, label))
            .map(str::to_owned),
    );
    Ok(labels)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn owned(labels: &[&str]) -> Vec<String> {
        labels.iter().map(|label| (*label).to_owned()).collect()
    }

    fn database(caller: Uuid) -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE sessions(id TEXT, project_id TEXT, continued_from TEXT);
             CREATE TABLE issues(id TEXT, project_id TEXT, display_number INTEGER, labels TEXT);
             CREATE TABLE harness_manager_v2_operations(
                 project_id TEXT, target_session_id TEXT, kind TEXT, payload_json TEXT);
             CREATE TABLE topology_node_attempts(session_id TEXT, execution_id TEXT);
             CREATE TABLE topology_executions(id TEXT, project_id TEXT, input_json TEXT);
             INSERT INTO issues VALUES('source','p',7,'[\" Security \",\"bug\",\"migration\"]');",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sessions VALUES(?1,'p',NULL)",
            [caller.to_string()],
        )
        .unwrap();
        conn
    }

    #[test]
    fn a_source_issue_adds_only_the_review_labels_the_filing_lacks_8695() {
        let caller = Uuid::new_v4();
        let conn = database(caller);
        let file = |id: Uuid, submitted: &[&str], source: Option<u32>| {
            filed_review_labels(&conn, caller, id, &owned(submitted), None, source).unwrap()
        };
        let id = Uuid::new_v4();
        assert_eq!(file(id, &["MIGRATION"], Some(7)), ["MIGRATION", "security"]);
        assert_eq!(file(id, &["bug"], None), ["bug"]);
        conn.execute("INSERT INTO issues VALUES(?1,'p',8,'[]')", [id.to_string()])
            .unwrap();
        assert_eq!(file(id, &["bug"], Some(7)), ["bug"]);
    }

    #[test]
    fn a_retry_repeats_the_recorded_labels_without_reading_any_source_8695() {
        let conn = Connection::open_in_memory().unwrap();
        for (recorded, expected) in [
            (&["bug", "security"][..], &["bug", "security"][..]),
            (&["bug", "other"][..], &["bug"][..]),
            (&["security"][..], &["bug"][..]),
        ] {
            let labels = filed_review_labels(
                &conn,
                Uuid::new_v4(),
                Uuid::new_v4(),
                &owned(&["bug"]),
                Some(owned(recorded)),
                Some(7),
            )
            .unwrap();
            assert_eq!(labels, expected);
        }
    }
}
