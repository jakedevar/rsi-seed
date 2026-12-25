// #8688: one strict typed accepted-receipt predicate, shared by the work ledger and landing admission.

use rusqlite::{Connection, OptionalExtension, params};

// #3218: the receipt binds its own completed invocation and custody generation, not the reviewer's current turn.
const ACCEPTED_RECEIPT_SQL: &str = "SELECT a.assignment_id,r.request_fingerprint,r.created_at
   FROM manager_review_assignments a
   JOIN manager_review_receipts r ON r.assignment_id=a.assignment_id
   JOIN sessions reviewer ON reviewer.id=a.reviewer_session_id
   JOIN model_invocations invocation ON invocation.id=a.reviewer_invocation_id
        AND invocation.session_id=reviewer.id
   JOIN sandbox_custody_roots custody ON custody.custody_id=a.reviewer_custody_id
  WHERE a.project_id=?1 AND a.epic_id=?2 AND a.work_key=?3
    AND a.spec_revision=?4 AND a.source_sha=?5
    AND a.superseded_by_assignment_id IS NULL AND a.state='submitted'
    AND r.source_sha=a.source_sha AND r.verdict='accepted'
    AND r.reviewer_session_id=a.reviewer_session_id
    AND r.reviewer_invocation_id=a.reviewer_invocation_id
    AND r.reviewer_custody_id=a.reviewer_custody_id
    AND r.reviewer_custody_generation=a.reviewer_custody_generation
    AND a.reviewer_session_id!=a.author_session_id
    AND reviewer.project_id=a.project_id AND reviewer.parent_id=a.epic_id
    AND reviewer.sandbox_custody_id=a.reviewer_custody_id
    AND reviewer.status IN ('Completed','Starting','Running','WaitingApproval')
    AND invocation.status='completed' AND invocation.completed_at IS NOT NULL
    AND custody.custody_id=a.reviewer_custody_id
    AND custody.generation=a.reviewer_custody_generation
    AND custody.source_commit=a.source_sha
    AND EXISTS(SELECT 1 FROM harness_manager_v2_operations operation
        WHERE operation.id=a.action_operation_id
          AND operation.target_session_id=a.reviewer_session_id
          AND operation.state='succeeded')
    AND NOT EXISTS(SELECT 1 FROM manager_review_findings finding
        WHERE finding.receipt_id=r.receipt_id AND finding.blocking=1)";

#[derive(Clone, Copy, Debug)]
pub struct ReviewKey<'a> {
    pub project_id: &'a str,
    pub epic_id: &'a str,
    pub work_key: &'a str,
    pub spec_revision: i64,
    pub source_sha: &'a str,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AcceptedReceipt {
    pub assignment_id: String,
    pub request_fingerprint: String,
    pub accepted_at: String,
}

/// # Errors
/// SQLite.
pub fn accepted_review_receipt(
    conn: &Connection,
    key: ReviewKey<'_>,
) -> rusqlite::Result<Option<AcceptedReceipt>> {
    conn.query_row(
        ACCEPTED_RECEIPT_SQL,
        params![
            key.project_id,
            key.epic_id,
            key.work_key,
            key.spec_revision,
            key.source_sha
        ],
        |row| {
            Ok(AcceptedReceipt {
                assignment_id: row.get(0)?,
                request_fingerprint: row.get(1)?,
                accepted_at: row.get(2)?,
            })
        },
    )
    .optional()
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: ReviewKey<'static> = ReviewKey {
        project_id: "p",
        epic_id: "e",
        work_key: "k",
        spec_revision: 1,
        source_sha: "s",
    };

    fn accepted() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE manager_review_assignments(assignment_id,project_id,epic_id,work_key,
                 spec_revision,source_sha,state,superseded_by_assignment_id,author_session_id,
                 reviewer_session_id,reviewer_invocation_id,reviewer_custody_id,
                 reviewer_custody_generation,action_operation_id);
             CREATE TABLE manager_review_receipts(receipt_id,assignment_id,source_sha,verdict,
                 reviewer_session_id,reviewer_invocation_id,reviewer_custody_id,
                 reviewer_custody_generation,request_fingerprint,created_at);
             CREATE TABLE manager_review_findings(receipt_id,blocking);
             CREATE TABLE sessions(id,project_id,parent_id,sandbox_custody_id,status);
             CREATE TABLE model_invocations(id,session_id,status,completed_at);
             CREATE TABLE sandbox_custody_roots(custody_id,generation,source_commit);
             CREATE TABLE harness_manager_v2_operations(id,target_session_id,state);
             INSERT INTO manager_review_assignments VALUES('a','p','e','k',1,'s','submitted',NULL,
                 'author','reviewer','invocation','custody',2,'operation');
             INSERT INTO manager_review_receipts VALUES('r','a','s','accepted','reviewer',
                 'invocation','custody',2,'fingerprint','at');
             INSERT INTO sessions VALUES('reviewer','p','e','custody','Completed');
             INSERT INTO model_invocations VALUES('invocation','reviewer','completed','at');
             INSERT INTO sandbox_custody_roots VALUES('custody',2,'s');
             INSERT INTO harness_manager_v2_operations VALUES('operation','reviewer','succeeded');",
        )
        .unwrap();
        conn
    }

    #[test]
    fn an_exact_completed_independent_receipt_is_accepted_8688() {
        let found = accepted_review_receipt(&accepted(), KEY).unwrap().unwrap();
        assert_eq!(found.assignment_id, "a");
        assert_eq!(found.request_fingerprint, "fingerprint");
    }

    #[test]
    fn every_broken_part_of_the_proof_is_refused_8688() {
        for change in [
            "UPDATE manager_review_assignments SET state='active'",
            "UPDATE manager_review_assignments SET superseded_by_assignment_id='b'",
            "UPDATE manager_review_assignments SET author_session_id='reviewer'",
            "UPDATE manager_review_receipts SET verdict='changes_requested'",
            "UPDATE manager_review_receipts SET verdict='blocked'",
            "UPDATE manager_review_receipts SET source_sha='other'",
            "UPDATE manager_review_receipts SET reviewer_invocation_id='other'",
            "UPDATE sessions SET sandbox_custody_id=NULL",
            "UPDATE sessions SET parent_id='other'",
            "UPDATE model_invocations SET status='running',completed_at=NULL",
            "UPDATE sandbox_custody_roots SET generation=3",
            "UPDATE sandbox_custody_roots SET source_commit='other'",
            "UPDATE harness_manager_v2_operations SET state='failed'",
            "INSERT INTO manager_review_findings VALUES('r',1)",
        ] {
            let conn = accepted();
            conn.execute_batch(change).unwrap();
            assert_eq!(
                accepted_review_receipt(&conn, KEY).unwrap(),
                None,
                "{change}"
            );
        }
    }
}
