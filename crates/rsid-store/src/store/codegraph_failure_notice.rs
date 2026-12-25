//! #2454: tell the workspace owner about a codegraph failure episode when it
//! starts, not after the day-old project health Issue (#2246).
//!
//! An *episode* is one unhealthy stretch of a workspace's graph: it begins at
//! the first real failed run after a good state and ends at the next success.
//! #7945: [`Store::record_codegraph_failure_notice`] routes one notice per cause of an episode:
//!
//! - the owning session's agent mail, for an RSI sandbox checkout whose owner is
//!   still live (the checkout is theirs and the project graph does not cover it);
//! - otherwise a manager-inbox notice (`ledger_change`, subject
//!   `codegraph_failure:<workspace>`, version = the episode start) when the
//!   project has a live appointed manager;
//! - otherwise nothing (the day-old Issue remains the backstop).
//!
//! Decisions:
//! - The notice is independent of the project health Issue. Closing that Issue
//!   acknowledges the episode it described; a later episode is a new failure and
//!   gets its own notice. The Issue itself is never reopened or touched here.
//! - Every route is idempotent on the episode, so a retry, a repeated sweep or a
//!   restarted daemon that sees the same episode records nothing new. Failures
//!   inside one episode (even with a changed error) add no further notice.
//!
//! #7945: the reported causes persist until a success, so a restart that restamps the start adds nothing.
//! #7945: a project whose codegraph indexing is off gets no notice.

use super::Store;
use crate::error::Result;
use chrono::{DateTime, SecondsFormat, Utc};
use rsi_common::agent_coordination::AgentSendMessageRequestV1;
pub use rsi_common::codegraph::codegraph_failure_cause;
use rsi_common::codegraph::next_codegraph_failure_marker;
use rsi_common::types::SessionStatus;
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use serde_json::{Value, json};
use uuid::Uuid;

/// `record_kind` of the notice.
pub const CODEGRAPH_FAILURE_NOTICE: &str = "codegraph_failure";
pub(crate) const CODEGRAPH_FAILURE_SUBJECT_PREFIX: &str = "codegraph_failure:";
/// Longest error text carried in a notice.
const MAX_ERROR_CHARS: usize = 600;
/// Format: `<prefix><workspace-id>` holds a failure marker JSON object.
const REPORTED_KEY_PREFIX: &str = "codegraph.failure_episode.v1/";

/// One failure episode of one workspace, as the index manager saw it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodegraphFailureReport {
    pub project_id: Uuid,
    pub workspace_id: Uuid,
    /// `primary`, `sandbox`, `worktree` or `detached`.
    pub checkout: String,
    /// The sandbox custody id of an RSI sandbox checkout.
    pub sandbox_custody_id: Option<Uuid>,
    /// `degraded` or `failed`.
    pub phase: String,
    /// First real failed run of the episode.
    pub episode_started_at: DateTime<Utc>,
    pub last_error: Option<String>,
    pub failed_runs: u64,
    pub last_success_at: Option<DateTime<Utc>>,
}

/// Where the notice went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodegraphFailureRoute {
    /// New agent mail to the owning session.
    OwnerMail(Uuid),
    /// New manager-inbox notice (the manager's watch job).
    ManagerNotice(Uuid),
    /// This episode was already recorded; nothing new was written.
    AlreadyRecorded,
    /// No live owner or manager to tell.
    Unrouted,
    /// #7945: the project's codegraph indexing is off.
    IndexingOff,
}

impl CodegraphFailureReport {
    /// The identity of the episode the notice is deduplicated on.
    #[must_use]
    pub fn episode_key(&self) -> String {
        self.episode_started_at
            .to_rfc3339_opts(SecondsFormat::Nanos, true)
    }

    fn error_text(&self) -> String {
        let error = self.last_error.as_deref().unwrap_or("none recorded");
        error.chars().take(MAX_ERROR_CHARS).collect()
    }

    /// The typed record the notice or mail carries.
    #[must_use]
    pub fn state(&self) -> Value {
        json!({
            "record_kind": CODEGRAPH_FAILURE_NOTICE,
            "project_id": self.project_id,
            "workspace_id": self.workspace_id,
            "checkout": self.checkout,
            "phase": self.phase,
            "episode_started_at": self.episode_key(),
            "failed_runs": self.failed_runs,
            "last_error": self.error_text(),
            "detail": self.detail(),
        })
    }

    fn detail(&self) -> String {
        format!(
            "[rsi daemon, #2454 codegraph_failure] The codegraph index of the {checkout} checkout \
             (workspace {workspace}, project {project}) is {phase} since {since}: {runs} failed \
             run(s), last error `{error}`. The daemon retries an unchanged failure on a growing \
             delay (up to 6 hours) and files the project health Issue only after 24 hours; this \
             cause is not reported again until the graph recovers and fails again. Live state: \
             GetCodegraphStatus; fix the cause, or if it is expected turn the project's \
             codegraph indexing off (AgentUpdateProject codegraph_indexing:false, or the TUI \
             project editor).",
            checkout = self.checkout,
            workspace = self.workspace_id,
            project = self.project_id,
            phase = self.phase,
            since = self.episode_key(),
            runs = self.failed_runs,
            error = self.error_text(),
        )
    }
}

impl Store {
    /// Route one failure-episode notice (see the module docs). Idempotent per
    /// `(workspace, episode)`.
    ///
    /// # Errors
    /// A persistence error; the caller retries on its next sweep.
    pub fn record_codegraph_failure_notice(
        &self,
        report: &CodegraphFailureReport,
    ) -> Result<CodegraphFailureRoute> {
        if self.codegraph_indexing_off(report.project_id)? {
            return Ok(CodegraphFailureRoute::IndexingOff);
        }
        let key = format!("{REPORTED_KEY_PREFIX}{}", report.workspace_id);
        let Some(marker) = next_codegraph_failure_marker(
            self.get_daemon_setting(&key)?.as_deref(),
            report.episode_key(),
            report.last_success_at,
            codegraph_failure_cause(&report.error_text()).to_owned(),
        )?
        else {
            return Ok(CodegraphFailureRoute::AlreadyRecorded);
        };
        if let Some(owner) = self.live_codegraph_owner(report)? {
            match self.send_codegraph_owner_mail(owner, report) {
                Ok(route) => {
                    self.set_daemon_setting(&key, &marker)?;
                    return Ok(route);
                }
                // A full queue or a changed target falls through to the manager.
                Err(error) => tracing::debug!(
                    %owner,
                    %error,
                    "codegraph failure owner mail refused; trying the manager"
                ),
            }
        }
        self.record_codegraph_failure_manager_notice(report, &key, &marker)
    }

    /// The live owning session of a sandbox checkout, when there is one.
    fn live_codegraph_owner(&self, report: &CodegraphFailureReport) -> Result<Option<Uuid>> {
        let Some(custody_id) = report.sandbox_custody_id else {
            return Ok(None);
        };
        let owner: Option<String> = self
            .conn
            .query_row(
                "SELECT owner_session_id FROM sandbox_custody_roots
                 WHERE custody_id=?1 AND state='live'",
                [custody_id.to_string()],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        let Some(owner) = owner.and_then(|id| Uuid::parse_str(&id).ok()) else {
            return Ok(None);
        };
        let live = self.get_session(owner)?.is_some_and(|session| {
            matches!(
                session.status,
                SessionStatus::Starting | SessionStatus::Running | SessionStatus::WaitingApproval
            )
        });
        Ok(live.then_some(owner))
    }

    fn send_codegraph_owner_mail(
        &self,
        owner: Uuid,
        report: &CodegraphFailureReport,
    ) -> Result<CodegraphFailureRoute> {
        let idempotency_key = format!(
            "codegraph-failure:{}:{}",
            report.workspace_id,
            report.episode_key()
        );
        // The text carries the run count and latest error, which grow within an
        // episode; dedupe on the key, not on the replay fingerprint.
        if self.agent_message_key_accepted(owner, &idempotency_key)? {
            return Ok(CodegraphFailureRoute::AlreadyRecorded);
        }
        let outcome = self.accept_agent_message(
            owner,
            None,
            &AgentSendMessageRequestV1 {
                target_session_id: owner,
                message: report.detail(),
                idempotency_key,
                // Default expiry: a fixed `expires_at` would differ per call and
                // make a replay an idempotency conflict.
                expires_at: None,
            },
        )?;
        Ok(match outcome {
            super::agent_coordination::AcceptAgentMessageOutcome::Accepted(receipt) => {
                CodegraphFailureRoute::OwnerMail(receipt.message_id)
            }
            super::agent_coordination::AcceptAgentMessageOutcome::Replayed(_) => {
                CodegraphFailureRoute::AlreadyRecorded
            }
        })
    }

    fn record_codegraph_failure_manager_notice(
        &self,
        report: &CodegraphFailureReport,
        marker_key: &str,
        marker: &str,
    ) -> Result<CodegraphFailureRoute> {
        let project_id = report.project_id;
        let Some(config) = self.get_harness_manager_notice_config(project_id)? else {
            return Ok(CodegraphFailureRoute::Unrouted);
        };
        if config.current_session_id.is_none()
            || config.is_revoked()
            || self
                .get_harness_manager_policy(project_id)?
                .is_none_or(|policy| policy.revoked)
        {
            return Ok(CodegraphFailureRoute::Unrouted);
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let (job_id, _, _) = self.manager_action_watch_identity(&config);
        let subject = format!("{CODEGRAPH_FAILURE_SUBJECT_PREFIX}{}", report.workspace_id);
        let version = report.episode_key();
        let exists: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM harness_manager_notices
             WHERE job_id=?1 AND kind='ledger_change' AND subject_id=?2 AND subject_version=?3)",
            params![job_id.to_string(), subject, version],
            |row| row.get(0),
        )?;
        let route = if exists {
            CodegraphFailureRoute::AlreadyRecorded
        } else {
            self.ensure_manager_action_watch(&config, &format!("{subject}:{version}"))?; // sql-dynamic-ok: watch signature, not SQL
            self.insert_ledger_notice(
                &config,
                job_id,
                subject,
                version,
                &report.state(),
                &super::harness_manager_v2::now(),
            )?;
            self.refresh_manager_notice_job(job_id)?;
            CodegraphFailureRoute::ManagerNotice(job_id)
        };
        self.set_daemon_setting(marker_key, marker)?;
        tx.commit()?;
        Ok(route)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::manager_coordinator::tests::fixture;
    use crate::test_support::make_test_session;
    use chrono::Duration;
    use rsi_common::harness_manager_v2::{ManagerCapabilityV2, ManagerPolicyV2};

    fn fixed_time() -> DateTime<Utc> {
        DateTime::from_timestamp(1_767_225_600, 0).unwrap()
    }

    fn policy() -> ManagerPolicyV2 {
        ManagerPolicyV2 {
            capabilities: vec![ManagerCapabilityV2::WorkPlan],
            ..Default::default()
        }
    }

    fn report(
        project_id: Uuid,
        checkout: &str,
        custody: Option<Uuid>,
        started: DateTime<Utc>,
        error: &str,
    ) -> CodegraphFailureReport {
        CodegraphFailureReport {
            project_id,
            workspace_id: Uuid::from_u128(7),
            checkout: checkout.into(),
            sandbox_custody_id: custody,
            phase: "failed".into(),
            episode_started_at: started,
            last_error: Some(error.into()),
            failed_runs: 1,
            last_success_at: None,
        }
    }

    fn manager_notices(store: &Store, subject: &str) -> Vec<(String, String)> {
        let mut stmt = store
            .conn
            .prepare(
                "SELECT subject_version,state_json FROM harness_manager_notices
                 WHERE kind='ledger_change' AND subject_id=?1 ORDER BY sequence",
            )
            .unwrap();
        stmt.query_map([subject], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap()
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn primary_episode_notifies_the_manager_once_and_again_after_recovery_2454() {
        let store = Store::open_in_memory().unwrap();
        let (config, _) = fixture(&store, policy());
        let first = fixed_time();
        let one = report(
            config.project_id,
            "primary",
            None,
            first,
            "source path is a symlink",
        );

        let route = store.record_codegraph_failure_notice(&one).unwrap();
        assert!(
            matches!(route, CodegraphFailureRoute::ManagerNotice(_)),
            "{route:?}"
        );
        // Retries and a changed error in the same episode add nothing.
        assert_eq!(
            store.record_codegraph_failure_notice(&one).unwrap(),
            CodegraphFailureRoute::AlreadyRecorded
        );
        let mut same_episode = one.clone();
        same_episode.last_error = Some("codegraph source changed during indexing".into());
        same_episode.failed_runs = 9;
        assert_eq!(
            store
                .record_codegraph_failure_notice(&same_episode)
                .unwrap(),
            CodegraphFailureRoute::AlreadyRecorded
        );
        let subject = format!("{CODEGRAPH_FAILURE_NOTICE}:{}", one.workspace_id);
        let rows = manager_notices(&store, &subject);
        assert_eq!(rows.len(), 1);
        let state: Value = serde_json::from_str(&rows[0].1).unwrap();
        assert_eq!(state["record_kind"], CODEGRAPH_FAILURE_NOTICE);
        assert_eq!(state["checkout"], "primary");
        assert_eq!(state["last_error"], "source path is a symlink");
        assert_eq!(state["workspace_id"], one.workspace_id.to_string());

        // The graph recovered and failed again: a new episode, a new notice.
        let mut later = report(
            config.project_id,
            "primary",
            None,
            first + Duration::minutes(2),
            "source path is a symlink",
        );
        later.last_success_at = Some(first + Duration::minutes(1));
        let route = store.record_codegraph_failure_notice(&later).unwrap();
        assert!(
            matches!(route, CodegraphFailureRoute::ManagerNotice(_)),
            "{route:?}"
        );
        assert_eq!(manager_notices(&store, &subject).len(), 2);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn codegraph_wake_names_a_readable_notice_even_after_settlement_5731() {
        use rsi_common::harness_manager::{AgentManagerInboxFieldsV1, AgentManagerInboxRequestV1};

        let store = Store::open_in_memory().unwrap();
        let (config, _) = fixture(&store, policy());
        let started = fixed_time();
        for (offset, fields, notice_kind) in [
            (0, AgentManagerInboxFieldsV1::Compact, None),
            (
                1,
                AgentManagerInboxFieldsV1::Full,
                Some("ledger_change".into()),
            ),
        ] {
            let mut failure = report(
                config.project_id,
                "primary",
                None,
                started + Duration::hours(offset),
                "index worker stopped",
            );
            failure.last_success_at =
                (offset > 0).then(|| started + Duration::hours(offset) - Duration::minutes(30));
            let CodegraphFailureRoute::ManagerNotice(job_id) =
                store.record_codegraph_failure_notice(&failure).unwrap()
            else {
                panic!("expected a manager notice");
            };
            let wake = store.get_scheduled_job(&job_id).unwrap().unwrap();
            assert!(wake.enabled);
            let subject = format!("{CODEGRAPH_FAILURE_SUBJECT_PREFIX}{}", failure.workspace_id);
            let line = wake
                .message
                .lines()
                .find(|line| line.contains(&format!("subject={subject}")))
                .unwrap();
            assert!(line.contains(&format!("version={}", failure.episode_key())));
            let notice_id: Uuid = line.split("notice_id=").nth(1).unwrap().parse().unwrap();
            assert!(
                wake.message
                    .contains("\"read_notice_ids\":[\"<notice_id>\"]")
            );

            let inbox = store
                .manager_inbox(
                    config.manager_session_id,
                    &AgentManagerInboxRequestV1 {
                        fields,
                        notice_kind,
                        ..Default::default()
                    },
                )
                .unwrap();
            let notice = inbox
                .notices
                .iter()
                .find(|n| n.notice_id == notice_id)
                .unwrap();
            assert_eq!(notice.subject_id, subject);
            assert_eq!(notice.state["record_kind"], CODEGRAPH_FAILURE_NOTICE);
            assert_eq!(notice.settled_at, notice.retrieved_at);

            let reread = store
                .manager_inbox(
                    config.manager_session_id,
                    &AgentManagerInboxRequestV1 {
                        fields: AgentManagerInboxFieldsV1::Full,
                        read_notice_ids: vec![notice_id],
                        ..Default::default()
                    },
                )
                .unwrap();
            assert_eq!(reread.notices.len(), 1);
            assert_eq!(reread.notices[0].notice_id, notice_id);
            assert_eq!(
                reread.notices[0].state["last_error"],
                "index worker stopped"
            );
            assert_eq!(reread.notices[0].settled_at, notice.settled_at);
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn codegraph_notice_is_readable_after_manager_replacement_5731() {
        use rsi_common::harness_manager::ConfigureHarnessManagerRequestV1;

        let store = Store::open_in_memory().unwrap();
        let (config, lead) = fixture(&store, policy());
        let failure = report(
            config.project_id,
            "primary",
            None,
            Utc::now(),
            "index failed",
        );
        store.record_codegraph_failure_notice(&failure).unwrap();
        let mut successor = make_test_session();
        successor.project_id = Some(config.project_id);
        successor.status = SessionStatus::Running;
        store.insert_session(&successor).unwrap();
        store
            .configure_harness_manager(&ConfigureHarnessManagerRequestV1 {
                project_id: config.project_id,
                session_id: successor.id,
                epic_ids: Some(vec![lead.parent_id.unwrap()]),
                group_ids: Vec::new(),
                expected_row_version: config.row_version,
            })
            .unwrap();
        let inbox = store
            .manager_inbox(successor.id, &Default::default())
            .unwrap();
        let subject = format!("{CODEGRAPH_FAILURE_SUBJECT_PREFIX}{}", failure.workspace_id);
        let notice = inbox
            .notices
            .iter()
            .find(|n| n.subject_id == subject)
            .unwrap();
        assert_eq!(notice.recipient_session_id, successor.id);
        assert_eq!(notice.state["last_error"], "index failed");
        assert_eq!(
            notice.state["carried_over"]["from_manager_session_id"],
            config.manager_session_id.to_string()
        );
        assert_eq!(notice.settled_at, notice.retrieved_at);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn sandbox_episode_mails_its_live_owner_once_2454() {
        let store = Store::open_in_memory().unwrap();
        let mut session = make_test_session();
        session.status = SessionStatus::Running;
        store.insert_session(&session).unwrap();
        let custody = Uuid::new_v4();
        let now = Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true);
        store
            .conn
            .execute(
                "INSERT INTO sandbox_custody_roots
                 (custody_id,allocation_id,canonical_repo_dir,sandbox_root,sandbox_branch,
                  repository_identity,source_commit,state,owner_session_id,generation,
                  event_sequence,validation_state,created_at,updated_at)
                 VALUES (?1,?1,'/tmp/repo','/tmp/box','rsi/test','repo',
                         '0000000000000000000000000000000000000000',
                         'live',?2,1,1,'unverified',?3,?3)",
                params![custody.to_string(), session.id.to_string(), now],
            )
            .unwrap();
        let project = session.project_id.unwrap();
        let started = Utc::now();
        let one = report(
            project,
            "sandbox",
            Some(custody),
            started,
            "index worker stopped",
        );

        let route = store.record_codegraph_failure_notice(&one).unwrap();
        let CodegraphFailureRoute::OwnerMail(message) = route else {
            panic!("expected owner mail, got {route:?}");
        };
        assert_eq!(
            store.record_codegraph_failure_notice(&one).unwrap(),
            CodegraphFailureRoute::AlreadyRecorded
        );
        let mut grown = one.clone();
        grown.failed_runs = 12;
        grown.last_error = Some("a different error".into());
        assert_eq!(
            store.record_codegraph_failure_notice(&grown).unwrap(),
            CodegraphFailureRoute::AlreadyRecorded,
            "a later retry of the same episode never mails twice"
        );
        let (target, payload): (String, String) = store
            .conn
            .query_row(
                "SELECT target_session_id,payload FROM agent_messages WHERE id=?1",
                [message.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(target, session.id.to_string());
        assert!(payload.contains("index worker stopped"), "{payload}");
        assert!(payload.contains(&one.workspace_id.to_string()), "{payload}");

        // A later episode of the same sandbox is a new mail.
        let again = report(
            project,
            "sandbox",
            Some(custody),
            started + Duration::hours(1),
            "x",
        );
        assert!(matches!(
            store.record_codegraph_failure_notice(&again).unwrap(),
            CodegraphFailureRoute::OwnerMail(_)
        ));
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn an_unchanged_cause_continues_its_episode_across_restarts_7945() {
        let store = Store::open_in_memory().unwrap();
        let (config, _) = fixture(&store, policy());
        let project = config.project_id;
        let first = fixed_time();
        let subject = format!("{CODEGRAPH_FAILURE_SUBJECT_PREFIX}{}", Uuid::from_u128(7));
        let limit = "codegraph discovery limit exceeded: file count";
        let restamped = |hours: i64, error: &str| {
            report(
                project,
                "primary",
                None,
                first + Duration::hours(hours),
                error,
            )
        };
        assert!(matches!(
            store
                .record_codegraph_failure_notice(&restamped(0, limit))
                .unwrap(),
            CodegraphFailureRoute::ManagerNotice(_)
        ));
        for hours in [9, 24, 39, 54] {
            assert_eq!(
                store
                    .record_codegraph_failure_notice(&restamped(hours, limit))
                    .unwrap(),
                CodegraphFailureRoute::AlreadyRecorded
            );
        }
        assert_eq!(manager_notices(&store, &subject).len(), 1);

        let changed = restamped(60, "source path is a symlink");
        assert!(matches!(
            store.record_codegraph_failure_notice(&changed).unwrap(),
            CodegraphFailureRoute::ManagerNotice(_)
        ));
        assert_eq!(
            store
                .record_codegraph_failure_notice(&restamped(69, limit))
                .unwrap(),
            CodegraphFailureRoute::AlreadyRecorded
        );
        assert_eq!(manager_notices(&store, &subject).len(), 2);

        let recovered = first + Duration::hours(70);
        for (hours, expected_notices) in [(71, 3), (80, 3)] {
            let mut again = restamped(hours, limit);
            again.last_success_at = Some(recovered);
            store.record_codegraph_failure_notice(&again).unwrap();
            assert_eq!(manager_notices(&store, &subject).len(), expected_notices);
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn failed_marker_write_rolls_back_manager_notice_before_reopen() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("seed.db");
        let store = Store::open(&path).unwrap();
        let (config, _) = fixture(&store, policy());
        let mut failure = report(
            config.project_id,
            "primary",
            None,
            fixed_time(),
            "codegraph discovery limit exceeded: file count",
        );
        let subject = format!("{CODEGRAPH_FAILURE_SUBJECT_PREFIX}{}", failure.workspace_id);
        store
            .conn
            .execute_batch(
                "CREATE TEMP TRIGGER fail_codegraph_marker BEFORE INSERT ON daemon_settings
             WHEN NEW.key LIKE 'codegraph.failure_episode.v1/%'
             BEGIN SELECT RAISE(ABORT, 'injected marker write failure'); END;",
            )
            .unwrap();
        let error = store.record_codegraph_failure_notice(&failure).unwrap_err();
        assert!(error.to_string().contains("injected marker write failure"));
        drop(store);

        let store = Store::open(&path).unwrap();
        failure.episode_started_at += Duration::hours(9);
        assert!(matches!(
            store.record_codegraph_failure_notice(&failure).unwrap(),
            CodegraphFailureRoute::ManagerNotice(_)
        ));
        let versions: Vec<_> = manager_notices(&store, &subject)
            .into_iter()
            .map(|(version, _)| version)
            .collect();
        assert_eq!(versions, vec![failure.episode_key()]);
        drop(store);

        let store = Store::open(&path).unwrap();
        failure.episode_started_at += Duration::hours(9);
        assert_eq!(
            store.record_codegraph_failure_notice(&failure).unwrap(),
            CodegraphFailureRoute::AlreadyRecorded
        );
        assert_eq!(manager_notices(&store, &subject).len(), 1);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn write_budget_byte_counts_are_one_cause_7945() {
        let store = Store::open_in_memory().unwrap();
        let (config, _) = fixture(&store, policy());
        let first = fixed_time();
        let budget = |hours: i64, used: u64| {
            report(
                config.project_id,
                "primary",
                None,
                first + Duration::hours(hours),
                &format!("codegraph physical write budget exhausted ({used} of 20 bytes)"),
            )
        };
        store
            .record_codegraph_failure_notice(&budget(0, 10))
            .unwrap();
        assert_eq!(
            store
                .record_codegraph_failure_notice(&budget(9, 11))
                .unwrap(),
            CodegraphFailureRoute::AlreadyRecorded
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn a_project_with_indexing_off_raises_no_failure_notice_7945() {
        let store = Store::open_in_memory().unwrap();
        let (config, _) = fixture(&store, policy());
        let failure = report(
            config.project_id,
            "primary",
            None,
            Utc::now(),
            "codegraph discovery limit exceeded: file count",
        );
        store
            .set_daemon_setting(
                &rsi_common::project_codegraph_indexing::store_key(config.project_id),
                "false",
            )
            .unwrap();
        assert_eq!(
            store.record_codegraph_failure_notice(&failure).unwrap(),
            CodegraphFailureRoute::IndexingOff
        );
        let subject = format!("{CODEGRAPH_FAILURE_SUBJECT_PREFIX}{}", failure.workspace_id);
        assert_eq!(manager_notices(&store, &subject), Vec::new());

        store
            .set_daemon_setting(
                &rsi_common::project_codegraph_indexing::store_key(config.project_id),
                "true",
            )
            .unwrap();
        assert!(matches!(
            store.record_codegraph_failure_notice(&failure).unwrap(),
            CodegraphFailureRoute::ManagerNotice(_)
        ));
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-03"))]
    #[test]
    fn episode_without_owner_or_manager_is_unrouted_2454() {
        let store = Store::open_in_memory().unwrap();
        let one = report(
            Uuid::new_v4(),
            "sandbox",
            Some(Uuid::new_v4()),
            Utc::now(),
            "e",
        );
        assert_eq!(
            store.record_codegraph_failure_notice(&one).unwrap(),
            CodegraphFailureRoute::Unrouted
        );
    }
}
