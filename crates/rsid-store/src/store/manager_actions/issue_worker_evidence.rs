use crate::error::Result;
use crate::store::Store;
use crate::store::harness_manager_v2::refused;
use rusqlite::{Connection, OptionalExtension, params};
use uuid::Uuid;

use super::ACTION_KIND;

/// The implementer sessions of one Issue the evidence is read from, newest first.
const EVIDENCE_WORKERS_MAX: usize = 4;
/// The fewest hex characters of a job id an Issue text may cite it by (#6324);
/// the same floor as the id-prefix resolution of the read verbs.
pub(super) const CITED_JOB_PREFIX_MIN: usize = 8;

/// Whether `text` cites the job `id` (hyphenated lowercase UUID) by its full
/// id or by a prefix of at least [`CITED_JOB_PREFIX_MIN`] hex characters, the
/// short form notices and handoffs print (#6324). A token is a maximal run of
/// hex digits and hyphens; a 40-hex token is a commit id, never a job prefix.
/// A prefix cites only what it is a prefix of: the read verb still resolves
/// it inside the caller's scope and refuses an ambiguous one.
pub(super) fn text_cites_job(text: &str, id: &str) -> bool {
    let compact = id.replace('-', "");
    cited_job_tokens(text)
        .iter()
        .any(|token| compact.starts_with(token.as_str()))
}

/// #8166: lowercase hyphen-free 8..=32 hex citation tokens; 32 is a full id.
fn cited_job_tokens(text: &str) -> Vec<String> {
    text.to_ascii_lowercase()
        .split(|c: char| !(c.is_ascii_hexdigit() || c == '-'))
        .map(|token| token.trim_matches('-').replace('-', ""))
        .filter(|token| (CITED_JOB_PREFIX_MIN..=32).contains(&token.len()))
        .collect()
}

impl Store {
    /// The sessions launched on `issue_id` as implementers (an Issue binding
    /// with no `review_of`), newest launch first.
    fn evidence_workers(conn: &Connection, project: Uuid, issue_id: Uuid) -> Result<Vec<Uuid>> {
        let mut statement = conn.prepare(
            "SELECT o.target_session_id FROM harness_manager_v2_operations o
             WHERE o.kind=?1 AND o.project_id=?2 AND o.state IN ('running','succeeded')
               AND o.target_session_id IS NOT NULL
               AND json_extract(o.payload_json,'$.issue_binding.issue_id')=?3
               AND json_extract(o.payload_json,'$.issue_binding.review_of') IS NULL
             GROUP BY 1 ORDER BY MAX(o.rowid) DESC LIMIT ?4",
        )?;
        let raw = statement
            .query_map(
                params![
                    ACTION_KIND,
                    project.to_string(),
                    issue_id.to_string(),
                    EVIDENCE_WORKERS_MAX as i64
                ],
                |row| row.get::<_, String>(0),
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        raw.iter()
            .map(|id| {
                Uuid::parse_str(id).map_err(|_| refused("manager_v2_invalid_stored_identity"))
            })
            .collect()
    }

    /// #604: whether the review worker `reader` may read (`AgentGetJob`, read
    /// only) the verification job `job_id`, owned by `owner`. True only when
    /// all of these hold, and every other case is false (the verb then answers
    /// `job_not_found`, so it is no oracle for foreign jobs):
    /// - `reader`'s latest Issue-bound launch carries `review_of` = N, naming an
    ///   Issue of its own project;
    /// - `owner` is one of the implementer sessions launched on Issue N (the
    ///   sessions [`Self::evidence_workers`] reads, the ones the review's
    ///   handoff was copied from);
    /// - the job is a `scoped_test` verification job of that owner; and
    /// - it is the owner's newest `scoped_test` job, or its id appears in
    ///   Issue N's body or newest [`BOUND_HANDOFF_SCAN_MAX`] handoff records,
    ///   in full or as a prefix of at least 8 hex characters (#6324).
    ///
    /// The id scan is a membership test; it never follows or runs anything.
    /// Observation only: ownership, cancel and wake authority are unchanged.
    pub(crate) fn review_worker_may_read_job(
        &self,
        reader: Uuid,
        job_id: Uuid,
        owner: Uuid,
    ) -> Result<bool> {
        let conn = &self.conn;
        let launch: Option<(String, Option<i64>)> = conn
            .query_row(
                "SELECT o.project_id, json_extract(o.payload_json,'$.issue_binding.review_of')
                 FROM harness_manager_v2_operations o
                 WHERE o.kind=?1 AND o.target_session_id=?2
                   AND o.state IN ('running','succeeded')
                 ORDER BY o.rowid DESC LIMIT 1",
                params![ACTION_KIND, reader.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((project, Some(reviewed))) = launch else {
            return Ok(false);
        };
        let Ok(project) = Uuid::parse_str(&project) else {
            return Ok(false);
        };
        let reviewed_issue: Option<(String, String)> = conn
            .query_row(
                "SELECT id, body FROM issues WHERE project_id=?1 AND display_number=?2",
                params![project.to_string(), reviewed],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((reviewed_id, body)) = reviewed_issue else {
            return Ok(false);
        };
        let Ok(reviewed_id) = Uuid::parse_str(&reviewed_id) else {
            return Ok(false);
        };
        if !Self::evidence_workers(conn, project, reviewed_id)?.contains(&owner) {
            return Ok(false);
        }
        let newest: Option<String> = conn
            .query_row(
                "SELECT id FROM agent_jobs
                 WHERE owner_session_id=?1 AND kind='test'
                   AND json_type(params_json,'$.scoped_test')='object'
                 ORDER BY sequence DESC LIMIT 1",
                params![owner.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        let id = job_id.to_string();
        if newest.as_deref() == Some(id.as_str()) {
            return Ok(true);
        }
        let verification: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM agent_jobs
             WHERE id=?1 AND owner_session_id=?2 AND kind='test'
               AND json_type(params_json,'$.scoped_test')='object')",
            params![id, owner.to_string()],
            |row| row.get(0),
        )?;
        if !verification {
            return Ok(false);
        }
        if text_cites_job(&body, &id) {
            return Ok(true);
        }
        let mut statement = conn.prepare(concat!(
            "SELECT body FROM issue_handoffs WHERE NOT ",
            intake_evidence_key_sql!(),
            " AND issue_id=?1 ORDER BY sequence DESC LIMIT ?2"
        ))?;
        let handoffs = statement
            .query_map(
                params![
                    reviewed_id.to_string(),
                    super::issue_worker::BOUND_HANDOFF_SCAN_MAX
                ],
                |row| row.get::<_, String>(0),
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(handoffs.iter().any(|handoff| text_cites_job(handoff, &id)))
    }
}

#[cfg(test)]
mod tests {
    use super::text_cites_job;

    const JOB: &str = "a465801b-0000-4000-8000-000000000001";

    /// #6324: an Issue text cites a job by its full id or by a prefix of at
    /// least 8 hex characters, in any case; anything shorter, a different
    /// id, or a commit-length token cites nothing.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn a_job_is_cited_by_its_full_id_or_an_eight_hex_prefix() {
        assert!(text_cites_job(&format!("verified by {JOB}."), JOB));
        assert!(text_cites_job(
            "laptop scoped_test f8851d82; RED a465801b",
            JOB
        ));
        assert!(text_cites_job("(A465801B)", JOB));
        assert!(text_cites_job("job a465801b-0000-4000 green", JOB));
        assert!(
            !text_cites_job("a46580100004000800000000000001", JOB),
            "mid-id token"
        );
        assert!(!text_cites_job("RED a465801", JOB), "7 hex is too short");
        assert!(!text_cites_job("a465801c", JOB), "another id");
        assert!(
            !text_cites_job("commit a465801b00000000000000000000000000000000", JOB),
            "a 40-hex token is a commit id"
        );
        assert!(!text_cites_job("", JOB));
    }
}
