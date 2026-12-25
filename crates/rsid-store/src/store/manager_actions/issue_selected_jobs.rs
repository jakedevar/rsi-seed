use super::issue_worker_evidence::CITED_JOB_PREFIX_MIN;
use crate::error::Result;
use crate::store::Store;
use rsi_common::agent_jobs::JobKind;
use rusqlite::params;
use std::collections::HashMap;
use uuid::Uuid;

/// Format: `?1` the job owner, `?2` one Issue id or NULL, `?3` open Issues only.
const OWNER_ISSUE_TEXTS_SQL: &str = concat!(
    "SELECT COALESCE(json_extract(e.result_json,'$.body'),''), e.occurred_at
       FROM issue_events e CROSS JOIN issues i ON i.id=e.issue_id
      WHERE e.actor_session_id=?1 AND e.idempotency_key IS NOT NULL
        AND e.operation IN ('created','legacy_create_adopted')
        AND (?2 IS NULL OR e.issue_id=?2)
        AND (NOT ?3 OR (i.status NOT IN ('Closed','Cancelled') AND i.archived_at IS NULL))
     UNION ALL
     SELECT h.body, h.created_at FROM issue_handoffs h CROSS JOIN issues i ON i.id=h.issue_id
      WHERE h.author_session_id=?1 AND NOT ",
    intake_evidence_key_sql!(),
    "
        AND (?2 IS NULL OR h.issue_id=?2)
        AND (NOT ?3 OR (i.status NOT IN ('Closed','Cancelled') AND i.archived_at IS NULL))"
);

/// Format: `?1` project, `?2` lowest and `?3` highest dashed id the prefix can name, `?4` note timestamp.
// #9229: a range on the unique `id` index; a scan walked every row's result_json overflow pages.
const JOBS_NAMED_BY_PREFIX_SQL: &str = "SELECT COUNT(*) FROM agent_jobs
     WHERE id>=?2 AND id<=?3 AND project_id=?1 AND created_at<=?4";

// #9229: stored ids are canonical lowercase `8-4-4-4-12`, so a hex prefix is the range from its zero fill to its f fill.
fn prefix_id_range(prefix: &str) -> (String, String) {
    let dashed = |fill: char| {
        let mut compact = prefix.to_string();
        while compact.len() < 32 {
            compact.push(fill);
        }
        format!(
            "{}-{}-{}-{}-{}",
            &compact[..8],
            &compact[8..12],
            &compact[12..16],
            &compact[16..20],
            &compact[20..32]
        )
    };
    (dashed('0'), dashed('f'))
}

// #9229: one sweep's answers: an owner's Issue texts and each prefix's job count are read from the store once, however many logs ask.
#[derive(Default)]
pub struct OpenIssueEvidencePass {
    texts: HashMap<(Uuid, Option<Uuid>, bool), Vec<(Vec<String>, String)>>,
    prefix_counts: HashMap<(Uuid, String, String), i64>,
    text_queries: usize,
    writes_seen: Option<(i64, i64)>,
}

impl OpenIssueEvidencePass {
    #[must_use]
    pub fn text_queries(&self) -> usize {
        self.text_queries
    }
}

const SELECTOR_SEPARATORS: &[char] = &[
    ' ', '\t', '\n', '\r', ':', '=', '#', '`', '"', '\'', '(', '*',
];

fn names_a_job_just_before(before: &str) -> bool {
    let mut head = before.trim_end_matches(SELECTOR_SEPARATORS);
    if let Some(rest) = head.strip_suffix("id") {
        head = rest.trim_end_matches(['_', '-', ' ', '\t']);
    }
    head.strip_suffix("job").is_some_and(|rest| {
        rest.chars()
            .next_back()
            .is_none_or(|before| !before.is_ascii_alphanumeric())
    })
}

// #8292: a full job id always selects; a shorter prefix only when the note labels it a job.
fn selected_job_tokens(text: &str) -> Vec<String> {
    let lower = text.to_ascii_lowercase();
    let mut tokens = Vec::new();
    let mut start = None;
    for (index, byte) in lower
        .bytes()
        .map(Some)
        .chain(std::iter::once(None))
        .enumerate()
    {
        if byte.is_some_and(|byte| byte.is_ascii_hexdigit() || byte == b'-') {
            start.get_or_insert(index);
            continue;
        }
        let Some(first) = start.take() else { continue };
        let token = lower[first..index].trim_matches('-').replace('-', "");
        let full = token.len() == 32;
        if (CITED_JOB_PREFIX_MIN..=32).contains(&token.len())
            && (full || names_a_job_just_before(&lower[..first]))
        {
            tokens.push(token);
        }
    }
    tokens
}

impl Store {
    // #8163: only a current assignment on an active Issue reads, never controls, evidence the owner selected there.
    pub(crate) fn assigned_worker_may_read_selected_job(
        &self,
        reader: Uuid,
        job_id: Uuid,
        launch_active: bool,
    ) -> Result<bool> {
        let worker = if launch_active {
            Self::live_issue_binding_for_worker_on(&self.conn, reader)?
                .map(|(project, issue, _)| (project, issue))
        } else {
            None
        };
        let assignments = [
            worker,
            Self::live_topology_issue_binding_on(&self.conn, reader)?,
        ];
        let Some(owner) = self.selectable_evidence_owner(job_id)? else {
            return Ok(false);
        };
        let job_project = self.agent_job_project(job_id)?;
        for (project, issue) in assignments.into_iter().flatten() {
            if job_project == Some(project)
                && self.owner_selected_job(
                    &mut OpenIssueEvidencePass::default(),
                    owner,
                    job_id,
                    Some(issue),
                    true,
                )?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    // #7485: the daemon keeps these logs, so an open Issue's original evidence stays whole.
    pub fn job_is_open_issue_evidence(&self, job_id: Uuid) -> Result<bool> {
        self.job_is_open_issue_evidence_in(job_id, &mut OpenIssueEvidencePass::default())
    }

    // #9229: one sweep shares `pass`, so its many logs read the Issue texts and prefix counts once.
    pub fn job_is_open_issue_evidence_in(
        &self,
        job_id: Uuid,
        pass: &mut OpenIssueEvidencePass,
    ) -> Result<bool> {
        let Some(owner) = self.selectable_evidence_owner(job_id)? else {
            return Ok(false);
        };
        self.owner_selected_job(pass, owner, job_id, None, true)
    }

    fn selectable_evidence_owner(&self, job_id: Uuid) -> Result<Option<Uuid>> {
        Ok(self
            .get_agent_job(job_id)?
            .filter(|row| matches!(row.job.kind, JobKind::Test | JobKind::Build))
            .map(|row| row.job.owner_session_id))
    }

    // #7485: only the owner's own filing body or handoff selects; others' citations grant nothing.
    fn owner_selected_job(
        &self,
        pass: &mut OpenIssueEvidencePass,
        owner: Uuid,
        job_id: Uuid,
        issue: Option<Uuid>,
        open_only: bool,
    ) -> Result<bool> {
        let Some(job) = self.get_agent_job(job_id)? else {
            return Ok(false);
        };
        let compact = job_id.simple().to_string();
        let project = self.agent_job_project(job_id)?;
        let created_at = job.job.created_at;
        // #9229: Issue events and handoffs only append, so a moved high mark means a note or status change landed since the cache was read.
        let events: i64 = self.conn.query_row(
            "SELECT COALESCE(MAX(rowid),0) FROM issue_events",
            [],
            |row| row.get(0),
        )?;
        let handoffs: i64 = self.conn.query_row(
            "SELECT COALESCE(MAX(rowid),0) FROM issue_handoffs",
            [],
            |row| row.get(0),
        )?;
        let writes = (events, handoffs);
        if pass.writes_seen != Some(writes) {
            pass.texts.clear();
            pass.prefix_counts.clear();
            pass.writes_seen = Some(writes);
        }
        let key = (owner, issue, open_only);
        if !pass.texts.contains_key(&key) {
            pass.text_queries += 1;
            let mut statement = self.conn.prepare(OWNER_ISSUE_TEXTS_SQL)?;
            let mut rows = statement.query(params![
                owner.to_string(),
                issue.map(|issue| issue.to_string()),
                open_only
            ])?;
            let mut texts = Vec::new();
            while let Some(row) = rows.next()? {
                let (text, noted_at): (String, String) = (row.get(0)?, row.get(1)?);
                texts.push((selected_job_tokens(&text), noted_at));
            }
            pass.texts.insert(key, texts);
        }
        for (tokens, noted_at) in &pass.texts[&key] {
            for token in tokens {
                if *token == compact {
                    return Ok(true);
                }
                if token.len() == compact.len() || !compact.starts_with(token.as_str()) {
                    continue;
                }
                let Some(project) = project else { continue };
                if created_at > *noted_at {
                    continue;
                }
                let count_key = (project, token.clone(), noted_at.clone());
                let named = match pass.prefix_counts.get(&count_key) {
                    Some(named) => *named,
                    None => {
                        let (low, high) = prefix_id_range(token);
                        let named: i64 = self.conn.query_row(
                            JOBS_NAMED_BY_PREFIX_SQL,
                            params![project.to_string(), low, high, noted_at],
                            |named| named.get(0),
                        )?;
                        pass.prefix_counts.insert(count_key, named);
                        named
                    }
                };
                if named == 1 {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn evidence_is_the_owners_own_test_or_build_job_named_on_an_open_issue_7485() {
        use crate::store::Store;
        use crate::store::manager_obligations::test_support::job;
        use crate::test_support::make_test_session;
        use rsi_common::types::{IssueStatus, NewIssue};
        use uuid::Uuid;

        let store = Store::open_in_memory().unwrap();
        let project = crate::store::d04_test_project_id();
        let [owner, other] = [(); 2].map(|()| {
            let mut session = make_test_session();
            session.project_id = Some(project);
            store.insert_session(&session).unwrap();
            session.id
        });
        let [selected, uncited, privileged, cited_by_other] = [(); 4].map(|()| {
            let mut new = job(owner);
            new.project_id = Some(project);
            store.insert_agent_job(&new, chrono::Utc::now()).unwrap();
            new.id
        });
        store
            .conn
            .execute(
                "UPDATE agent_jobs SET kind='cloud_sweep' WHERE id=?1",
                [privileged.to_string()],
            )
            .unwrap();
        let file = |author: Uuid, title: &str, body: String| {
            store
                .create_agent_issue_idempotent_with_key(
                    author,
                    Uuid::new_v4(),
                    &NewIssue {
                        project_id: project,
                        title: title.into(),
                        body,
                        priority: None,
                        labels: vec![],
                        created_by_session_id: Some(author),
                        assignee: None,
                        idea_id: None,
                        source_event_id: None,
                        source_finding_ref: None,
                    },
                    title,
                )
                .unwrap()
                .issue
                .id
        };
        let filed = file(
            owner,
            "owner filing",
            format!("red: {selected} {privileged}"),
        );
        file(other, "unrelated report", format!("saw {cited_by_other}"));
        let evidence = |id: Uuid| store.job_is_open_issue_evidence(id).unwrap();

        assert!(evidence(selected));
        assert!(!evidence(uncited));
        assert!(!evidence(privileged));
        assert!(!evidence(cited_by_other));

        store
            .update_issue_status(filed, IssueStatus::Closed)
            .unwrap();
        assert!(!evidence(selected));
        store.update_issue_status(filed, IssueStatus::Open).unwrap();
        assert!(evidence(selected));
    }
}

#[cfg(test)]
mod short_citation_tests {
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn a_short_citation_selects_only_the_one_job_it_named_when_written_8166() {
        use crate::store::Store;
        use crate::store::manager_obligations::test_support::job;
        use crate::test_support::make_test_session;
        use chrono::{Duration, Utc};
        use rsi_common::types::NewIssue;
        use uuid::Uuid;

        let store = Store::open_in_memory().unwrap();
        let project = crate::store::d04_test_project_id();
        let mut session = make_test_session();
        session.project_id = Some(project);
        store.insert_session(&session).unwrap();
        let owner = session.id;
        let insert = |id: &str, offset: Duration| {
            let id = Uuid::parse_str(id).unwrap();
            let mut new = job(owner);
            new.id = id;
            new.project_id = Some(project);
            new.unit_name = format!("seed-job-{id}");
            new.log_path = format!("/tmp/{id}.log");
            new.status_path = format!("/tmp/{id}.status");
            new.idempotency_key = Some(format!("k-{id}"));
            store.insert_agent_job(&new, Utc::now() + offset).unwrap();
            id
        };
        let early = Duration::hours(-1);
        let unique = insert("11111111-0000-4000-8000-000000000001", early);
        let twin_a = insert("22222222-0000-4000-8000-000000000001", early);
        let twin_b = insert("22222222-0000-4000-8000-000000000002", early);
        let later = insert("33333333-0000-4000-8000-000000000001", Duration::hours(1));
        let late_twin = insert("44444444-0000-4000-8000-000000000001", Duration::hours(1));
        let early_twin = insert("44444444-0000-4000-8000-000000000002", early);
        let file = |title: &str, body: String| {
            store
                .create_agent_issue_idempotent_with_key(
                    owner,
                    Uuid::new_v4(),
                    &NewIssue {
                        project_id: project,
                        title: title.into(),
                        body,
                        priority: None,
                        labels: vec![],
                        created_by_session_id: Some(owner),
                        assignee: None,
                        idea_id: None,
                        source_event_id: None,
                        source_finding_ref: None,
                    },
                    title,
                )
                .unwrap();
        };
        let evidence = |id: Uuid| store.job_is_open_issue_evidence(id).unwrap();

        file(
            "short citations",
            "green job 11111111, red job: 22222222, later job id 33333333, twin Job `44444444`"
                .into(),
        );
        assert!(evidence(unique), "a unique short id selects its job");
        assert!(!evidence(twin_a) && !evidence(twin_b), "ambiguous prefix");
        assert!(!evidence(later), "a job created after the note");
        assert!(
            evidence(early_twin) && !evidence(late_twin),
            "a later twin neither selects nor makes the earlier job ambiguous"
        );

        let commit_like = insert("55555555-0000-4000-8000-000000000001", early);
        file(
            "ordinary prose",
            "fixed in 55555555, see abbreviated commit 55555555 and job-queue 55555555".into(),
        );
        assert!(!evidence(commit_like), "a bare hex token is no selector");

        file(
            "full citations",
            format!("{twin_a} and {later} and {}", late_twin.simple()),
        );
        assert!(evidence(twin_a), "a full id always selects");
        assert!(evidence(later) && evidence(late_twin));
        assert!(!evidence(twin_b));
    }
}

#[cfg(test)]
mod selector_tests {
    use super::selected_job_tokens;

    const FULL: &str = "a465801b-0000-4000-8000-000000000001";

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn only_a_labelled_prefix_or_a_full_id_is_a_selector_8292() {
        assert_eq!(selected_job_tokens("job a465801b"), ["a465801b"]);
        assert_eq!(selected_job_tokens("Job: A465801B."), ["a465801b"]);
        assert_eq!(selected_job_tokens("job id `a465801b`"), ["a465801b"]);
        assert_eq!(
            selected_job_tokens("scoped_test job_id=a465801b"),
            ["a465801b"]
        );
        assert_eq!(
            selected_job_tokens(&format!("see {FULL}")),
            ["a465801b000040008000000000000001"]
        );
        assert!(selected_job_tokens("a465801b").is_empty());
        assert!(selected_job_tokens("commit a465801b").is_empty());
        assert!(selected_job_tokens("subjob a465801b").is_empty());
        assert!(selected_job_tokens("job 2 of a465801b").is_empty());
        assert!(selected_job_tokens("job a465801").is_empty(), "7 hex");
        assert!(
            selected_job_tokens("job a465801b00000000000000000000000000000000").is_empty(),
            "a 40-hex commit"
        );
    }
}

#[cfg(test)]
mod prefix_range_9229_tests {
    use super::{JOBS_NAMED_BY_PREFIX_SQL, OpenIssueEvidencePass, prefix_id_range};

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn a_hex_prefix_is_the_range_between_its_zero_and_f_fill_9229() {
        assert_eq!(
            prefix_id_range("a465801b"),
            (
                "a465801b-0000-0000-0000-000000000000".to_string(),
                "a465801b-ffff-ffff-ffff-ffffffffffff".to_string()
            )
        );
        assert_eq!(
            prefix_id_range("a465801b0000400"),
            (
                "a465801b-0000-4000-0000-000000000000".to_string(),
                "a465801b-0000-400f-ffff-ffffffffffff".to_string()
            )
        );
        let full = "a465801b000040008000000000000001";
        assert_eq!(
            prefix_id_range(full).0,
            "a465801b-0000-4000-8000-000000000001"
        );
        assert_eq!(prefix_id_range(full).0, prefix_id_range(full).1);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn the_prefix_lookup_searches_the_id_index_and_never_scans_the_table_9229() {
        use crate::store::Store;
        let store = Store::open_in_memory().unwrap();
        let plan: Vec<String> = store
            .conn
            .prepare(&format!("EXPLAIN QUERY PLAN {JOBS_NAMED_BY_PREFIX_SQL}"))
            .unwrap()
            .query_map(rusqlite::params!["p", "a", "b", "t"], |row| {
                row.get::<_, String>(3)
            })
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let plan = plan.join(" | ");
        assert!(
            plan.contains("SEARCH agent_jobs") && plan.contains("id>?"),
            "{plan}"
        );
        assert!(!plan.contains("SCAN"), "{plan}");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn one_pass_reads_an_owners_texts_once_and_agrees_with_a_fresh_read_per_log_9229() {
        use crate::store::Store;
        use crate::store::manager_obligations::test_support::job;
        use crate::test_support::make_test_session;
        use chrono::{DateTime, Utc};
        use rsi_common::types::NewIssue;
        use uuid::Uuid;

        let store = Store::open_in_memory().unwrap();
        let project = crate::store::d04_test_project_id();
        let foreign = Uuid::new_v4();
        let mut session = make_test_session();
        session.project_id = Some(project);
        store.insert_session(&session).unwrap();
        let owner = session.id;
        let created: DateTime<Utc> = "2020-01-01T00:00:00Z".parse().unwrap();
        let insert = |id: &str, project: Uuid| {
            let id = Uuid::parse_str(id).unwrap();
            let mut new = job(owner);
            new.id = id;
            new.project_id = Some(project);
            new.unit_name = format!("seed-job-{id}");
            new.log_path = format!("/tmp/{id}.log");
            new.status_path = format!("/tmp/{id}.status");
            new.idempotency_key = Some(format!("k-{id}"));
            store.insert_agent_job(&new, created).unwrap();
            id
        };
        let unique = insert("11111111-0000-4000-8000-000000000001", project);
        let twin_a = insert("22222222-0000-4000-8000-000000000001", project);
        let twin_b = insert("22222222-0000-4000-8000-000000000002", project);
        let shared_with_foreign = insert("33333333-0000-4000-8000-000000000001", project);
        let foreign_twin = insert("33333333-0000-4000-8000-000000000002", foreign);
        let uncited = insert("66666666-0000-4000-8000-000000000001", project);
        let long = insert("77777777-1111-4222-8333-444444444444", project);
        store
            .create_agent_issue_idempotent_with_key(
                owner,
                Uuid::new_v4(),
                &NewIssue {
                    project_id: project,
                    title: "cites".into(),
                    body: "job 11111111, job 22222222, job 33333333, job 77777777-1111-4222-8"
                        .into(),
                    priority: None,
                    labels: vec![],
                    created_by_session_id: Some(owner),
                    assignee: None,
                    idea_id: None,
                    source_event_id: None,
                    source_finding_ref: None,
                },
                "cites",
            )
            .unwrap();
        let all = [
            unique,
            twin_a,
            twin_b,
            shared_with_foreign,
            foreign_twin,
            uncited,
            long,
        ];
        let mut pass = OpenIssueEvidencePass::default();
        for id in all {
            assert_eq!(
                store.job_is_open_issue_evidence_in(id, &mut pass).unwrap(),
                store.job_is_open_issue_evidence(id).unwrap(),
                "{id}"
            );
        }
        let held: Vec<bool> = all
            .iter()
            .map(|id| store.job_is_open_issue_evidence(*id).unwrap())
            .collect();
        assert_eq!(held, [true, false, false, true, true, false, true]);
        assert_eq!(pass.text_queries(), 1);
    }
}

#[cfg(test)]
mod stale_pass_9229_tests {
    use super::OpenIssueEvidencePass;

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn a_note_written_between_two_checks_of_one_pass_still_selects_its_job_9229() {
        use crate::store::Store;
        use crate::store::manager_obligations::test_support::job;
        use crate::test_support::make_test_session;
        use chrono::Utc;
        use rsi_common::types::{IssueStatus, NewIssue};
        use uuid::Uuid;

        let store = Store::open_in_memory().unwrap();
        let project = crate::store::d04_test_project_id();
        let mut session = make_test_session();
        session.project_id = Some(project);
        store.insert_session(&session).unwrap();
        let owner = session.id;
        let [first, second] = [(); 2].map(|()| {
            let mut new = job(owner);
            new.project_id = Some(project);
            store.insert_agent_job(&new, Utc::now()).unwrap();
            new.id
        });
        let issue = store
            .create_agent_issue_idempotent_with_key(
                owner,
                Uuid::new_v4(),
                &NewIssue {
                    project_id: project,
                    title: "open".into(),
                    body: "nothing cited yet".into(),
                    priority: None,
                    labels: vec![],
                    created_by_session_id: Some(owner),
                    assignee: None,
                    idea_id: None,
                    source_event_id: None,
                    source_finding_ref: None,
                },
                "open",
            )
            .unwrap()
            .issue
            .id;

        let mut pass = OpenIssueEvidencePass::default();
        assert!(
            !store
                .job_is_open_issue_evidence_in(first, &mut pass)
                .unwrap()
        );
        store
            .conn
            .execute(
                "INSERT INTO issue_handoffs
                     (issue_id, sequence, project_id, author_session_id, idempotency_key, body, created_at)
                 VALUES (?1, 1, ?2, ?3, 'h1', ?4, ?5)",
                rusqlite::params![
                    issue.to_string(),
                    project.to_string(),
                    owner.to_string(),
                    format!("green {second}"),
                    crate::store::canonical_timestamp(Utc::now()),
                ],
            )
            .unwrap();
        assert!(
            store
                .job_is_open_issue_evidence_in(second, &mut pass)
                .unwrap(),
            "a handoff written after the first check is read by the second"
        );
        assert_eq!(pass.text_queries(), 2);

        assert!(
            store
                .job_is_open_issue_evidence_in(second, &mut pass)
                .unwrap()
        );
        assert_eq!(
            pass.text_queries(),
            2,
            "an unchanged store reads nothing more"
        );

        store
            .update_issue_status(issue, IssueStatus::Closed)
            .unwrap();
        assert!(
            !store
                .job_is_open_issue_evidence_in(second, &mut pass)
                .unwrap(),
            "a closed Issue is seen by the same pass"
        );
        store.update_issue_status(issue, IssueStatus::Open).unwrap();
        assert!(
            store
                .job_is_open_issue_evidence_in(second, &mut pass)
                .unwrap()
        );
    }
}
