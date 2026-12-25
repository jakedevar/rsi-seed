//! Red scent (hub #7221, T3): per-test sightings on `scoped_test` receipts and
//! merge gates, and the export a scoped run reads next to its known-failure
//! snapshot. Facts only; the rule that reads them is `rsi_common::red_scent`
//! and the runner applies it. Deposits are best effort: a failed insert is
//! logged and never fails a settlement or a gate report.

use super::Store;
use crate::error::Result;
use chrono::{DateTime, SecondsFormat, Utc};
use rsi_common::agent_jobs::{AgentJobResultV1, AgentJobV1, JobParams, JobState, ScopedToolSource};
use rsi_common::red_scent::{
    RED_SCENT_MAX_SESSIONS, RED_SCENT_MAX_TESTS, RED_SCENT_WINDOW_SECS, RollingSighting,
    SOURCE_BASE_RUN, SOURCE_GATE_BASE_RED, SOURCE_WORKER_RECEIPT, ScentEntry,
};
use rusqlite::{Connection, params};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// Newest rows one export reads: bounds the work under the store lock.
const EXPORT_ROW_LIMIT: i64 = 20_000;
/// A libtest path longer than this is not an identity.
const MAX_TEST_ID: usize = 512;

/// One sighting to record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Sighting {
    pub test: String,
    pub source: &'static str,
    pub red: bool,
    /// The rolling commit, for a rolling-base sighting; `None` for a worker receipt.
    pub rolling_sha: Option<String>,
}

fn stamp(now: DateTime<Utc>) -> String {
    now.to_rfc3339_opts(SecondsFormat::Nanos, true)
}

fn valid_test(test: &str) -> bool {
    !test.is_empty() && test.len() <= MAX_TEST_ID && !test.contains(['\n', '\r', '\0'])
}

fn is_sha(text: &str) -> bool {
    text.len() == 40 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_rolling_ref(base: &str) -> bool {
    matches!(
        base,
        "origin/rolling" | "rolling" | "refs/remotes/origin/rolling"
    )
}

fn tests_of(value: &Value) -> BTreeSet<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            entry
                .get("test")
                .and_then(Value::as_str)
                .or_else(|| entry.as_str())
        })
        .filter(|test| valid_test(test))
        .map(str::to_owned)
        .collect()
}

/// The sightings one finished `scoped_test` receipt carries.
///
/// * Every failing test is a `worker_receipt` red (co-occurrence context only).
/// * Rolling-base sightings need all of: the job's base is the rolling ref, the
///   receipt's baseline replay is `complete`, and the runner named the base
///   commit it replayed (`baseline_comparison.base_commit`). A test red on the
///   base and not merely at the candidate's fork point is a `base_run` red; a
///   test the replay ran and found passing (or red only at the fork point) is a
///   `base_run` green.
#[must_use]
pub(crate) fn sightings_from_receipt(base_ref: &str, receipt: &Value) -> Vec<Sighting> {
    let mut out: Vec<Sighting> = tests_of(&receipt["failures"])
        .into_iter()
        .map(|test| Sighting {
            test,
            source: SOURCE_WORKER_RECEIPT,
            red: true,
            rolling_sha: None,
        })
        .collect();
    let comparison = &receipt["baseline_comparison"];
    let Some(sha) = comparison["base_commit"].as_str().filter(|s| is_sha(s)) else {
        return out;
    };
    if !is_rolling_ref(base_ref) || comparison["status"] != "complete" {
        return out;
    }
    let stale = tests_of(&receipt["stale_base_reds"]);
    let reds: BTreeSet<String> = tests_of(&receipt["baseline_reds"])
        .difference(&stale)
        .cloned()
        .collect();
    let mut green = tests_of(&comparison["checked"]);
    green.extend(stale);
    for test in &reds {
        out.push(Sighting {
            test: test.clone(),
            source: SOURCE_BASE_RUN,
            red: true,
            rolling_sha: Some(sha.to_owned()),
        });
    }
    for test in green.difference(&reds) {
        out.push(Sighting {
            test: test.clone(),
            source: SOURCE_BASE_RUN,
            red: false,
            rolling_sha: Some(sha.to_owned()),
        });
    }
    out
}

fn insert_in(
    conn: &Connection,
    project_id: Uuid,
    evidence_id: &str,
    session: Option<Uuid>,
    sighting: &Sighting,
    now: DateTime<Utc>,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO test_red_sightings
           (project_id, test_id, source, result, rolling_sha, session_id, evidence_id, observed_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            project_id.to_string(),
            sighting.test,
            sighting.source,
            if sighting.red { "red" } else { "green" },
            sighting.rolling_sha,
            session.map(|s| s.to_string()),
            evidence_id,
            stamp(now),
        ],
    )
    .map(|_| ())
}

/// Settlement recording point: a finished `scoped_test` job's receipt, when the
/// daemon itself proved the tool was a trusted one (a candidate or sandbox tool
/// could write any receipt, so it deposits nothing).
pub(crate) fn note_scoped_receipt_in(
    conn: &Connection,
    job: &AgentJobV1,
    terminal: JobState,
    result: &AgentJobResultV1,
    now: DateTime<Utc>,
) {
    if !matches!(terminal, JobState::Succeeded | JobState::Failed) {
        return;
    }
    let JobParams::Test(test) = &job.params else {
        return;
    };
    let Some(scoped) = &test.scoped_test else {
        return;
    };
    let trusted = result.scoped_tool.as_ref().is_some_and(|tool| {
        matches!(
            tool.source,
            ScopedToolSource::Rolling | ScopedToolSource::Harness | ScopedToolSource::Installed
        )
    });
    let Some(receipt) = result.receipt.as_ref().filter(|_| trusted) else {
        return;
    };
    let project: Option<String> = conn
        .query_row(
            "SELECT project_id FROM agent_jobs WHERE id=?1",
            [job.id.to_string()],
            |row| row.get(0),
        )
        .ok()
        .flatten();
    let Some(project_id) = project.and_then(|p| Uuid::parse_str(&p).ok()) else {
        return;
    };
    let evidence = job.id.to_string();
    for sighting in sightings_from_receipt(&scoped.base, receipt) {
        if let Err(error) = insert_in(
            conn,
            project_id,
            &evidence,
            Some(job.owner_session_id),
            &sighting,
            now,
        ) {
            tracing::warn!(%error, job = %job.id, "red scent deposit failed");
            return;
        }
    }
}

/// Gate recording point: reds the merge gate's base run observed on the rolling
/// tip `base` (the lander's `base_red=` lines).
pub(crate) fn note_gate_base_reds_in(
    conn: &Connection,
    project_id: Uuid,
    entry_id: Uuid,
    base: Option<&str>,
    tests: &[&str],
    now: DateTime<Utc>,
) {
    let Some(base) = base.filter(|b| is_sha(b)) else {
        return;
    };
    for test in tests.iter().filter(|t| valid_test(t)) {
        let sighting = Sighting {
            test: (*test).to_owned(),
            source: SOURCE_GATE_BASE_RED,
            red: true,
            rolling_sha: Some(base.to_owned()),
        };
        if let Err(error) = insert_in(
            conn,
            project_id,
            &entry_id.to_string(),
            None,
            &sighting,
            now,
        ) {
            tracing::warn!(%error, entry = %entry_id, "red scent gate deposit failed");
            return;
        }
    }
}

impl Store {
    /// The red scent of every test sighted in the last window, for one project:
    /// the newest red and green on the rolling base, and how many sessions other
    /// than `exclude_session` showed it red in a worker receipt. At most
    /// [`RED_SCENT_MAX_TESTS`] tests, those red on rolling first.
    ///
    /// # Errors
    /// A persistence error.
    pub fn red_scent_export(
        &self,
        project_id: Uuid,
        exclude_session: Option<Uuid>,
        now: DateTime<Utc>,
    ) -> Result<BTreeMap<String, ScentEntry>> {
        let since = stamp(now - chrono::Duration::seconds(RED_SCENT_WINDOW_SECS));
        let mut statement = self.conn.prepare(
            "SELECT test_id, source, result, rolling_sha, session_id, observed_at
             FROM test_red_sightings
             WHERE project_id = ?1 AND observed_at >= ?2
             ORDER BY observed_at DESC, id DESC
             LIMIT ?3",
        )?;
        let rows = statement
            .query_map(
                params![project_id.to_string(), since, EXPORT_ROW_LIMIT],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, String>(5)?,
                    ))
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let exclude = exclude_session.map(|s| s.to_string());
        let mut entries = BTreeMap::<String, ScentEntry>::new();
        let mut sessions = BTreeMap::<String, BTreeSet<String>>::new();
        // Newest first: the first red (green) seen on rolling is the newest.
        for (test, source, result, sha, session, observed_at) in rows {
            let entry = entries.entry(test.clone()).or_default();
            *entry.counts.entry(source.clone()).or_default() += 1;
            if let (Some(sha), false) = (sha, source == SOURCE_WORKER_RECEIPT) {
                let sighting = RollingSighting {
                    sha,
                    observed_at,
                    source: source.clone(),
                };
                let slot = if result == "red" {
                    &mut entry.red_on_rolling
                } else {
                    &mut entry.green_on_rolling
                };
                slot.get_or_insert(sighting);
            } else if source == SOURCE_WORKER_RECEIPT {
                if let Some(session) = session.filter(|s| Some(s) != exclude.as_ref()) {
                    let seen = sessions.entry(test).or_default();
                    if seen.len() < RED_SCENT_MAX_SESSIONS {
                        seen.insert(session);
                    }
                }
            }
        }
        for (test, seen) in sessions {
            if let Some(entry) = entries.get_mut(&test) {
                entry.other_session_reds = u32::try_from(seen.len()).unwrap_or(u32::MAX);
            }
        }
        if entries.len() > RED_SCENT_MAX_TESTS {
            let mut ranked: Vec<_> = entries.into_iter().collect();
            ranked.sort_by_key(|(_, entry)| entry.red_on_rolling.is_none());
            ranked.truncate(RED_SCENT_MAX_TESTS);
            entries = ranked.into_iter().collect();
        }
        Ok(entries)
    }
}

#[cfg(all(
    test,
    any(not(feature = "test-shard-mode"), feature = "test-shard-store-04")
))]
#[path = "red_scent_tests.rs"]
mod tests;
