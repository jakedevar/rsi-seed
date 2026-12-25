use super::{parse, timestamp};
use chrono::{DateTime, Utc};
use rsi_common::harness_manager_v2::canonical_git_oid;
use rsi_common::scorecard::{
    ROLLING_QA_WINDOW_NANOS, ScorecardQaGap as Gap, ScorecardQaProof, ScorecardQaSource as Source,
    ScorecardQaVerdict as Verdict, ScorecardRollingQa,
};
use rusqlite::{Connection, ErrorCode, Row, params};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::{Duration, Instant};
use uuid::Uuid;

const ROW_LIMIT: i64 = 4_096;
const PROGRESS_STEPS: i32 = 500;
const VM_LIMIT: i32 = 2_000_000;
const SQL_DEADLINE: Duration = Duration::from_millis(250);

const SEED_SQL: &str = "SELECT MAX(q.finished_at) FROM rolling_queue_entries q
    INDEXED BY rolling_queue_settled_project_finished
    WHERE q.project_id=?1 AND q.state IN ('published','refused') AND q.state='published' AND q.gate='rsi' AND q.finished_at<?2
      AND (char(10)||COALESCE(json_extract(q.outcome_json,'$.detail'),''))
          NOT GLOB ('*'||char(10)||'already_on_rolling*')
      AND COALESCE(json_extract(q.outcome_json,'$.detail'),'')
          NOT GLOB '*landed outside the queue*'
      AND COALESCE(json_extract(q.outcome_json,'$.detail'),'')
          NOT GLOB 'settled by restart reconcile*'
      AND NOT EXISTS (SELECT 1 FROM rolling_queue_events a
          WHERE a.entry_id=q.id AND a.kind='already_landed' AND a.at<=q.finished_at)";

const PUBLICATIONS_SQL: &str = "SELECT q.finished_at,
        json_extract(q.outcome_json,'$.landed_sha'),
        substr(COALESCE(json_extract(q.outcome_json,'$.detail'),''),1,1024),
        (SELECT COALESCE(json_extract(a.detail_json,'$.tip'),'') FROM rolling_queue_events a
         WHERE a.entry_id=q.id AND a.kind='already_landed' AND a.at<=q.finished_at
         ORDER BY a.id DESC LIMIT 1),
        (SELECT b.base_tip FROM rolling_queue_batches b
         WHERE b.id=q.batch_id AND json_extract(b.gate_summary_json,'$.already_on_rolling')=0
           AND json_extract(b.gate_summary_json,'$.published')=json_extract(q.outcome_json,'$.landed_sha')
           AND q.source_commit IN (SELECT value FROM json_each(b.gate_summary_json,'$.sources')))
    FROM rolling_queue_entries q INDEXED BY rolling_queue_settled_project_finished
    WHERE q.project_id=?1 AND q.state IN ('published','refused') AND q.state='published' AND q.gate='rsi'
      AND q.finished_at>=?2 AND q.finished_at<?3
    ORDER BY q.finished_at,q.sequence LIMIT ?4";

const ADVANCES_SQL: &str = "SELECT a.at
    FROM rolling_queue_batches b
    CROSS JOIN rolling_queue_events a INDEXED BY rolling_queue_events_by_batch ON a.batch_id=b.id
    WHERE b.project_id=?1 AND b.created_at<?3 AND (b.settled_at IS NULL OR b.settled_at>=?2)
      AND a.kind='regate_spent' AND a.at>=?2 AND a.at<?3
      AND EXISTS (SELECT 1 FROM json_each(b.member_ids_json) m
                   JOIN rolling_queue_entries q ON q.id=m.value
                   WHERE q.project_id=?1 AND q.gate='rsi')
    ORDER BY a.at,a.id LIMIT ?4";

const QUEUE_VERDICTS_SQL: &str = "WITH events AS (
    SELECT a.id,a.kind,a.at,a.detail_json
    FROM rolling_queue_events a INDEXED BY rolling_queue_events_qa_finished
    CROSS JOIN rolling_queue_entries q ON q.id=a.entry_id
    WHERE a.kind='bounded_qa_finished' AND q.project_id=?1 AND q.gate='rsi' AND q.state='published'
    UNION ALL
    SELECT a.id,a.kind,a.at,a.detail_json
    FROM rolling_queue_entries q INDEXED BY rolling_queue_published_project_sequence
    CROSS JOIN rolling_queue_events a INDEXED BY rolling_queue_events_by_entry ON a.entry_id=q.id
    WHERE q.project_id=?1 AND q.gate='rsi' AND q.state='published'
      AND a.kind IN ('qa_sha_passed','bounded_qa_requested')
    )
    SELECT id,kind,at,json_extract(detail_json,'$.job_id'),json_extract(detail_json,'$.sha'),
           json_extract(detail_json,'$.passed'),json_extract(detail_json,'$.terminal'),
           json_extract(detail_json,'$.exit_code'),
           EXISTS (SELECT 1 FROM json_each(detail_json,'$.failing_tests') WHERE type='text' AND value<>'')
    FROM events
    WHERE COALESCE(json_extract(detail_json,'$.credited'),0)=0
      AND ((kind<>'bounded_qa_requested' AND json_extract(detail_json,'$.sha') IN (SELECT value FROM json_each(?2)))
           OR json_extract(detail_json,'$.job_id') IN (SELECT value FROM json_each(?3)))
    ORDER BY at,id LIMIT ?4";

const CLOUD_VERDICTS_SQL: &str = "SELECT id,finished_at,state,json_extract(params_json,'$.sha'),
        json_extract(result_json,'$.sweep.sha'),json_extract(result_json,'$.sweep.verdict'),
        COALESCE(json_array_length(result_json,'$.sweep.known_failures'),0)
            + COALESCE(json_array_length(result_json,'$.sweep.new_failures'),0)
            + COALESCE(json_extract(result_json,'$.sweep.failing_tests_omitted'),0)
    FROM agent_jobs
    WHERE project_id=?1 AND kind='cloud_sweep' AND state IN ('succeeded','failed')
      AND finished_at IS NOT NULL AND COALESCE(json_extract(params_json,'$.lane'),'qa')='qa'
      AND (json_extract(params_json,'$.sha') IN (SELECT value FROM json_each(?2))
           OR json_extract(result_json,'$.sweep.sha') IN (SELECT value FROM json_each(?2))
           OR id IN (SELECT value FROM json_each(?3)))
    ORDER BY finished_at,sequence LIMIT ?4";

#[derive(Debug)]
enum ReadError {
    Sql(rusqlite::Error),
    Gap(Gap),
}

impl From<rusqlite::Error> for ReadError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sql(error)
    }
}

impl ReadError {
    fn reason(self) -> Gap {
        match self {
            Self::Sql(rusqlite::Error::SqliteFailure(error, _))
                if error.code == ErrorCode::OperationInterrupted =>
            {
                Gap::SqlBudget
            }
            Self::Sql(_) => Gap::EvidenceUnavailable,
            Self::Gap(reason) => reason,
        }
    }
}

type ReadResult<T> = Result<T, ReadError>;

struct SqlBudget<'a>(&'a mut Connection);

impl<'a> SqlBudget<'a> {
    fn arm(conn: &'a mut Connection, step_limit: i32) -> rusqlite::Result<Self> {
        let started = Instant::now();
        let mut steps = 0;
        let mut interrupted = false;
        conn.progress_handler(
            PROGRESS_STEPS,
            Some(move || {
                if interrupted {
                    return false;
                }
                steps += PROGRESS_STEPS;
                interrupted = steps >= step_limit || started.elapsed() >= SQL_DEADLINE;
                interrupted
            }),
        )?;
        Ok(Self(conn))
    }
}

impl Drop for SqlBudget<'_> {
    fn drop(&mut self) {
        let _ = self.0.progress_handler(0, None::<fn() -> bool>);
    }
}

fn read_rows<T>(
    conn: &Connection,
    sql: &str,
    args: impl rusqlite::Params,
    map: impl FnMut(&Row<'_>) -> rusqlite::Result<T>,
) -> ReadResult<Vec<T>> {
    let mut statement = conn.prepare(sql)?;
    let rows = statement.query_map(args, map)?;
    let mut result = Vec::new();
    for row in rows {
        if result.len() == ROW_LIMIT as usize {
            return Err(ReadError::Gap(Gap::RowLimit));
        }
        result.push(row?);
    }
    Ok(result)
}

fn read_time(at: String) -> ReadResult<DateTime<Utc>> {
    parse(&at).ok_or(ReadError::Gap(Gap::EvidenceUnavailable))
}

#[derive(Default)]
struct Publication {
    confirmed: BTreeSet<String>,
    observed: BTreeSet<String>,
    bases: BTreeSet<String>,
    gap: bool,
}

type Tips = BTreeMap<DateTime<Utc>, Option<String>>;

fn publications(
    conn: &Connection,
    project: &str,
    from: DateTime<Utc>,
    until: DateTime<Utc>,
) -> ReadResult<(Tips, bool)> {
    let from_text = timestamp(from);
    let from_seed: Option<String> =
        conn.query_row(SEED_SQL, params![project, from_text], |row| row.get(0))?;
    let seed = from_seed.as_deref().unwrap_or(&from_text);
    let until_text = timestamp(until);
    let args = params![project, seed, until_text, ROW_LIMIT + 1];
    let mut evidence = BTreeMap::<_, Publication>::new();
    for (at, sha, detail, already_landed, base) in read_rows(conn, PUBLICATIONS_SQL, args, |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, Option<String>>(4)?,
        ))
    })? {
        let publication = evidence.entry(read_time(at)?).or_default();
        let sha = sha.filter(|sha| canonical_git_oid(sha));
        let observed = if already_landed.is_some() {
            already_landed
        } else if detail
            .lines()
            .any(|line| line.starts_with("already_on_rolling"))
            || detail.contains("landed outside the queue")
            || detail.starts_with("settled by restart reconcile")
        {
            sha.clone()
        } else {
            None
        };
        if let Some(observed) = observed {
            publication.observed.insert(observed);
        } else if detail.contains("requeued_after_restart") {
            publication.gap = true;
        } else if let Some(sha) = sha {
            publication.confirmed.insert(sha);
            publication.bases.extend(base);
        } else {
            publication.gap = true;
        }
    }
    for at in read_rows(conn, ADVANCES_SQL, args, |row| row.get::<_, String>(0))? {
        evidence.entry(read_time(at)?).or_default().gap = true;
    }

    let mut tips = Tips::new();
    let mut previous = None::<(DateTime<Utc>, String)>;
    let mut gapped = false;
    for (at, mut publication) in evidence {
        let next = if publication.confirmed.len() == 1 {
            publication.confirmed.pop_first()
        } else {
            publication.gap |= publication.confirmed.len() > 1;
            None
        };
        publication.gap |= publication.observed.iter().any(|observed| {
            previous.as_ref().is_none_or(|(_, sha)| sha != observed)
                && next.as_ref() != Some(observed)
        });
        if let Some((_, sha)) = &previous {
            publication.gap |=
                next.as_ref() != Some(sha) && publication.bases.iter().any(|base| base != sha);
        }
        if publication.gap {
            let start = previous.take().map_or(at, |(confirmed_at, _)| confirmed_at);
            tips.insert(start, None);
            gapped |= at >= from || next.is_none();
        }
        if let Some(sha) = next
            && previous
                .as_ref()
                .is_none_or(|(_, previous_sha)| previous_sha != &sha)
        {
            tips.insert(at, Some(sha.clone()));
            previous = Some((at, sha));
        }
    }
    Ok((tips, gapped))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReceiptKind {
    BoundResult,
    PerShaPass,
    Request,
    Cloud,
}

struct Receipt {
    kind: ReceiptKind,
    event: Option<i64>,
    job: Option<Uuid>,
    at: DateTime<Utc>,
    sha: String,
    verdict: Option<Verdict>,
    conflicting_sha: Option<String>,
}

fn read_job(id: Option<String>) -> ReadResult<Option<Uuid>> {
    id.map(|id| Uuid::parse_str(&id).map_err(|_| ReadError::Gap(Gap::EvidenceUnavailable)))
        .transpose()
}

fn queue_receipts(
    conn: &Connection,
    project: &str,
    shas: &str,
    jobs: &str,
) -> ReadResult<Vec<Receipt>> {
    read_rows(
        conn,
        QUEUE_VERDICTS_SQL,
        params![project, shas, jobs, ROW_LIMIT + 1],
        |row| {
            Ok((
                row.get(0)?,
                row.get::<_, String>(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<bool>>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, Option<i32>>(7)?,
                row.get::<_, bool>(8)?,
            ))
        },
    )?
    .into_iter()
    .map(
        |(id, kind, at, job, sha, passed, terminal, exit_code, failed_test)| {
            let (kind, verdict) = match (kind.as_str(), passed, terminal.as_deref()) {
                ("bounded_qa_requested", _, _) => (ReceiptKind::Request, None),
                ("qa_sha_passed", Some(true), _) => (ReceiptKind::PerShaPass, Some(Verdict::Green)),
                (_, Some(true), None | Some("finished"))
                    if !failed_test && exit_code.is_none_or(|code| code == 0) =>
                {
                    (ReceiptKind::BoundResult, Some(Verdict::Green))
                }
                (_, Some(false), Some("finished")) if failed_test => {
                    (ReceiptKind::BoundResult, Some(Verdict::Red))
                }
                _ => (ReceiptKind::BoundResult, None),
            };
            Ok(Receipt {
                kind,
                event: Some(id),
                job: read_job(job)?,
                at: read_time(at)?,
                sha: sha.unwrap_or_default(),
                verdict,
                conflicting_sha: None,
            })
        },
    )
    .collect()
}

fn cloud_receipts(
    conn: &Connection,
    project: &str,
    shas: &str,
    jobs: &str,
) -> ReadResult<Vec<Receipt>> {
    read_rows(
        conn,
        CLOUD_VERDICTS_SQL,
        params![project, shas, jobs, ROW_LIMIT + 1],
        |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, u64>(6)?,
            ))
        },
    )?
    .into_iter()
    .filter_map(|(job, at, state, requested, tested, verdict, failures)| {
        let verdict = match (verdict.as_deref(), state.as_str(), failures) {
            (Some("RED"), _, _) | (Some("GREEN"), _, 1..) => Verdict::Red,
            (Some("GREEN"), "succeeded", 0) => Verdict::Green,
            _ => return None,
        };
        let sha = requested.unwrap_or_default();
        let conflicting_sha = (tested.as_ref() != Some(&sha)).then(|| tested.unwrap_or_default());
        Some((|| {
            Ok(Receipt {
                kind: ReceiptKind::Cloud,
                event: None,
                job: read_job(Some(job))?,
                at: read_time(at)?,
                sha,
                verdict: Some(verdict),
                conflicting_sha,
            })
        })())
    })
    .collect()
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Proof {
    source: Source,
    at: DateTime<Utc>,
    job: Option<Uuid>,
    verdict: Verdict,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum QaState {
    Pending,
    Proven(Proof),
    Conflicting,
}

type Verdicts = BTreeMap<DateTime<Utc>, BTreeMap<String, QaState>>;

fn record_verdict(verdicts: &mut Verdicts, sha: &str, at: DateTime<Utc>, state: QaState) {
    verdicts
        .entry(at)
        .or_default()
        .entry(sha.to_owned())
        .and_modify(|prior| {
            *prior = match (*prior, state) {
                (QaState::Proven(a), QaState::Proven(b)) if a.verdict == b.verdict => {
                    if proof_order(a) <= proof_order(b) {
                        *prior
                    } else {
                        state
                    }
                }
                _ => QaState::Conflicting,
            };
        })
        .or_insert(state);
}

fn proof_order(proof: Proof) -> (i64, Option<Uuid>) {
    let event = match proof.source {
        Source::QueueEvent(id) | Source::CloudSweepSettled(id) => id,
        Source::CloudSweep => i64::MAX,
    };
    (event, proof.job)
}

fn add_proof(verdicts: &mut Verdicts, receipt: &Receipt, verdict: Verdict) {
    let source = match receipt.event {
        Some(id) if receipt.verdict.is_none() => Source::CloudSweepSettled(id),
        Some(id) => Source::QueueEvent(id),
        None => Source::CloudSweep,
    };
    record_verdict(
        verdicts,
        &receipt.sha,
        receipt.at,
        QaState::Proven(Proof {
            source,
            at: receipt.at,
            job: receipt.job,
            verdict,
        }),
    );
}

fn reconcile_job(verdicts: &mut Verdicts, receipts: &[Receipt]) {
    let queue = receipts
        .iter()
        .filter(|receipt| {
            matches!(
                receipt.kind,
                ReceiptKind::BoundResult | ReceiptKind::PerShaPass
            )
        })
        .min_by_key(|receipt| {
            (
                receipt.kind != ReceiptKind::BoundResult,
                receipt.at,
                receipt.event,
            )
        });
    let cloud = receipts
        .iter()
        .find(|receipt| receipt.kind == ReceiptKind::Cloud);
    let requested = receipts
        .iter()
        .any(|receipt| receipt.kind == ReceiptKind::Request);
    let Some(authority) = queue.or(cloud.filter(|_| !requested)) else {
        return;
    };
    let outcome = authority.verdict.or_else(|| {
        cloud
            .and_then(|receipt| receipt.verdict)
            .filter(|verdict| *verdict == Verdict::Red)
    });
    let conflict = receipts.iter().any(|receipt| {
        receipt.sha != authority.sha
            || receipt.conflicting_sha.is_some()
            || receipt
                .verdict
                .zip(outcome)
                .is_some_and(|(left, right)| left != right)
    });
    if conflict {
        for sha in receipts.iter().flat_map(|receipt| {
            std::iter::once(&receipt.sha).chain(receipt.conflicting_sha.as_ref())
        }) {
            if canonical_git_oid(sha) {
                record_verdict(verdicts, sha, authority.at, QaState::Conflicting);
            }
        }
    } else if let Some(verdict) = outcome {
        add_proof(verdicts, authority, verdict);
    }
}

fn json_list<T: Ord + serde::Serialize>(items: impl Iterator<Item = T>) -> String {
    serde_json::to_string(&items.collect::<BTreeSet<_>>())
        .expect("scorecard evidence keys serialize")
}

fn verdicts(conn: &Connection, project: &str, tips: &Tips) -> ReadResult<Verdicts> {
    let mut verdicts = Verdicts::new();
    if tips.values().all(Option::is_none) {
        return Ok(verdicts);
    }
    let shas = json_list(tips.values().filter_map(Option::as_ref));
    let mut queue = queue_receipts(conn, project, &shas, "[]")?;
    let queue_jobs = json_list(queue.iter().filter_map(|receipt| receipt.job));
    let cloud = cloud_receipts(conn, project, &shas, &queue_jobs)?;
    let all_jobs = json_list(queue.iter().chain(&cloud).filter_map(|receipt| receipt.job));
    if all_jobs != "[]" {
        queue.extend(queue_receipts(conn, project, "[]", &all_jobs)?);
        queue.sort_unstable_by_key(|receipt| receipt.event);
        queue.dedup_by_key(|receipt| receipt.event);
    }
    let mut groups = HashMap::<_, Vec<_>>::new();
    for receipt in queue.into_iter().chain(cloud) {
        if let Some(job) = receipt.job {
            groups.entry(job).or_default().push(receipt);
        } else if let Some(verdict) = receipt.verdict {
            add_proof(&mut verdicts, &receipt, verdict);
        }
    }
    for receipts in groups.values() {
        reconcile_job(&mut verdicts, receipts);
    }
    Ok(verdicts)
}

fn accumulate(
    coverage: &mut ScorecardRollingQa,
    from: DateTime<Utc>,
    until: DateTime<Utc>,
    active: Option<&str>,
    by_sha: &HashMap<String, QaState>,
    reasons: &mut BTreeSet<Gap>,
) {
    if until <= from {
        return;
    }
    let nanos = (until - from)
        .num_nanoseconds()
        .expect("seven-day interval") as u64;
    let Some(sha) = active else {
        coverage.unknown_nanos += nanos;
        return;
    };
    match by_sha.get(sha).copied().unwrap_or(QaState::Pending) {
        QaState::Pending => coverage.pending_nanos += nanos,
        QaState::Conflicting => {
            coverage.unknown_nanos += nanos;
            reasons.insert(Gap::ConflictingVerdicts);
        }
        QaState::Proven(proof) => {
            match proof.verdict {
                Verdict::Green => coverage.green_nanos += nanos,
                Verdict::Red => coverage.red_nanos += nanos,
            }
            if let Some(last) = coverage.proofs.last_mut()
                && last.until == from
                && last.tested_sha == sha
                && last.source == proof.source
                && last.job_id == proof.job
                && last.verdict_at == proof.at
                && last.verdict == proof.verdict
            {
                last.until = until;
            } else {
                coverage.proofs.push(ScorecardQaProof {
                    from,
                    until,
                    tested_sha: sha.to_owned(),
                    verdict_at: proof.at,
                    verdict: proof.verdict,
                    job_id: proof.job,
                    source: proof.source,
                });
            }
        }
    }
}

fn measure(
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    observed_until: DateTime<Utc>,
    mut tips: Tips,
    mut verdicts: Verdicts,
    publication_gap: bool,
) -> ScorecardRollingQa {
    let mut coverage = ScorecardRollingQa {
        window_nanos: ROLLING_QA_WINDOW_NANOS,
        ..Default::default()
    };
    let mut reasons = BTreeSet::new();
    if publication_gap {
        reasons.insert(Gap::PublicationHistory);
    }
    if tips
        .range(..=from)
        .next_back()
        .and_then(|(_, sha)| sha.as_ref())
        .is_none()
    {
        reasons.insert(Gap::OpeningTipUnknown);
    }
    if observed_until < to {
        reasons.insert(Gap::FutureWindow);
    }
    let boundaries: BTreeSet<_> = tips
        .keys()
        .chain(verdicts.keys())
        .copied()
        .filter(|at| *at < observed_until)
        .collect();
    let mut active = None;
    let mut by_sha = HashMap::new();
    let mut start = from;
    for at in boundaries {
        accumulate(
            &mut coverage,
            start,
            at,
            active.as_deref(),
            &by_sha,
            &mut reasons,
        );
        if let Some(next) = tips.remove(&at) {
            active = next;
        }
        if let Some(results) = verdicts.remove(&at) {
            by_sha.extend(results);
        }
        start = from.max(at);
    }
    accumulate(
        &mut coverage,
        start,
        observed_until,
        active.as_deref(),
        &by_sha,
        &mut reasons,
    );
    accumulate(
        &mut coverage,
        observed_until,
        to,
        None,
        &by_sha,
        &mut reasons,
    );
    if coverage.proofs.is_empty() {
        reasons.insert(Gap::NoVerifiedVerdict);
    }
    coverage.reasons = reasons.into_iter().collect();
    coverage
}

fn read_evidence(
    conn: &mut Connection,
    project: Uuid,
    from: DateTime<Utc>,
    until: DateTime<Utc>,
    vm_limit: i32,
) -> ReadResult<(Tips, Verdicts, bool)> {
    let project = project.to_string();
    let budget = SqlBudget::arm(conn, vm_limit)?;
    let tx = budget.0.unchecked_transaction()?;
    let (tips, gap) = publications(&tx, &project, from, until)?;
    let results = verdicts(&tx, &project, &tips)?;
    tx.rollback()?;
    Ok((tips, results, gap))
}

fn unavailable(reason: Gap) -> ScorecardRollingQa {
    ScorecardRollingQa {
        window_nanos: ROLLING_QA_WINDOW_NANOS,
        unknown_nanos: ROLLING_QA_WINDOW_NANOS,
        reasons: vec![reason],
        ..Default::default()
    }
}

pub(super) fn read(
    conn: &mut Connection,
    project: Uuid,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    now: DateTime<Utc>,
) -> ScorecardRollingQa {
    let observed_until = to.min(now);
    if observed_until <= from {
        return unavailable(Gap::FutureWindow);
    }
    match read_evidence(conn, project, from, observed_until, VM_LIMIT) {
        Ok((tips, verdicts, gap)) => measure(from, to, observed_until, tips, verdicts, gap),
        Err(error) => unavailable(error.reason()),
    }
}

#[cfg(test)]
mod tests;
