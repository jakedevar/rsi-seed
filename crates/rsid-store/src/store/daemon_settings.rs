//! Daemon-owned global settings persisted in SQLite (RSI-026).
//!
//! Key-value store for settings that survive daemon restarts and are
//! authoritative across TUI restarts. Mutations are synchronous against
//! the Store connection (not the store_worker queue) because settings
//! cycle once per user keystroke, not in the session write hot path.
//!
//! Schema: `daemon_settings(key TEXT PRIMARY KEY, value TEXT NOT NULL,
//! updated_at TEXT NOT NULL)`. See migration V48 in `mod.rs`.

use crate::error::{DaemonError, Result};
use chrono::{SecondsFormat, Utc};
use rsi_common::manager_daemon_settings::{SettingProvenanceV1, is_manager_setting_key};
use rsi_common::types::Session;
use rsid_config::runtime_values::daemon_setting_text_to_json;
use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use std::path::Path;

use super::Store;
use super::row_mappers::{
    capability_class_to_str, sandbox_cleanup_state_to_str, sandbox_kind_to_str,
    session_kind_to_str, session_provider_to_str, session_status_to_str,
};
use super::sessions::persisted_context_budget;

/// Closed results for Store-owned C5 state changes.  Callers must not infer
/// whether a failure was a missing source, a concurrent conflict, or a
/// retryable SQLite failure from an error string.
#[derive(Debug)]
pub enum C5TransitionError {
    MissingSource {
        session_id: uuid::Uuid,
    },
    Conflict {
        operation: &'static str,
        session_id: uuid::Uuid,
    },
    ReclaimPrepared {
        session_id: uuid::Uuid,
    },
    InvalidJournal {
        key: String,
        source: C5JournalError,
    },
    Retryable {
        operation: &'static str,
        source: DaemonError,
    },
}

impl std::fmt::Display for C5TransitionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingSource { session_id } => {
                write!(f, "c5 missing source session: {session_id}")
            }
            Self::Conflict {
                operation,
                session_id,
            } => {
                write!(f, "c5 transition conflict during {operation}: {session_id}")
            }
            Self::ReclaimPrepared { session_id } => {
                write!(f, "c5 retry awaits prepared target reclaim: {session_id}")
            }
            Self::InvalidJournal { key, source } => {
                write!(f, "c5 invalid journal at {key}: {source}")
            }
            Self::Retryable { operation, source } => {
                write!(f, "c5 retryable store failure during {operation}: {source}")
            }
        }
    }
}

impl std::error::Error for C5TransitionError {}

impl C5TransitionError {
    /// Store failures and a live reclaim gate leave the retry owner eligible
    /// for guarded rearm. A missing source, stale compare, or malformed witness
    /// is settled/user-intent state and must never resurrect a retry timer.
    pub fn is_retryable_admission_failure(&self) -> bool {
        matches!(self, Self::Retryable { .. } | Self::ReclaimPrepared { .. })
    }
}

impl From<C5TransitionError> for DaemonError {
    fn from(error: C5TransitionError) -> Self {
        match error {
            C5TransitionError::ReclaimPrepared { session_id } => {
                crate::error::sandbox_custody_error(rsi_common::types::SandboxCustodyErrorV1 {
                    version: 1,
                    code: rsi_common::types::SandboxCustodyErrorCodeV1::ReclaimPrepared,
                    session_id: Some(session_id),
                    transition: rsi_common::types::SandboxCustodyTransitionV1::Retry,
                    retryable: true,
                    recovery: rsi_common::types::SandboxCustodyRecoveryV1::RetryAfterReconcile,
                })
            }
            other => DaemonError::Store(other.to_string()),
        }
    }
}

pub type C5TransitionResult<T> = std::result::Result<T, C5TransitionError>;

pub use rsid_core::origin_authority::c5_marker::{
    AutofileCause, C5_AUTOFILE_PENDING_PREFIX, C5AutofilePending, C5JournalError,
    c5_autofile_pending_key, source_session_id_from_c5_pending_key,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum C5StageOutcome {
    Committed,
    SupersededByRotation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum C5SuppressionOutcome {
    Committed,
    AlreadyResolved,
}

/// Canonical key for the system-prompt-preset setting.
pub const KEY_SYSTEM_PROMPT_PRESET: &str = "system_prompt_preset";
pub const C5_AUTOFILE_ACTIVATION_KEY: &str = "c5.autofile.activation.v1";
pub const C5_AUTOFILE_PENDING_BATCH_SIZE: usize = 64;

fn now_nanos() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true)
}

// Test-only commit seam: SQLite triggers cannot reach a failure returned by
// `Transaction::commit`. It does not exist in production builds.
#[cfg(any(test, feature = "test-seam"))]
thread_local! {
    static C5_TEST_FAIL_COMMIT: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) };
}

#[cfg(any(test, feature = "test-seam"))]
pub fn c5_test_fail_next_commit(operation: &'static str) {
    C5_TEST_FAIL_COMMIT.with(|fault| fault.set(Some(operation)));
}

pub(crate) fn commit_c5_transaction(
    tx: rusqlite::Transaction<'_>,
    operation: &'static str,
) -> C5TransitionResult<()> {
    #[cfg(any(test, feature = "test-seam"))]
    if C5_TEST_FAIL_COMMIT.with(|fault| fault.take()) == Some(operation) {
        return Err(C5TransitionError::Retryable {
            operation,
            source: DaemonError::Store("c5 test injected commit failure".into()),
        });
    }
    tx.commit().map_err(|source| C5TransitionError::Retryable {
        operation,
        source: DaemonError::Database(source),
    })
}

/// Recovery is decided by the recovery path, never inferred from journal
/// strings during replay.
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RecoveryDisposition {
    PolicyDeclined,
    BudgetExhausted,
    RetryLaunchFailed,
    NoRecoverySource,
}

impl RecoveryDisposition {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PolicyDeclined => "policy-declined",
            Self::BudgetExhausted => "budget-exhausted",
            Self::RetryLaunchFailed => "retry-launch-failed",
            Self::NoRecoverySource => "no-recovery-source",
        }
    }
}

impl Store {
    /// Activation is deliberately established before session restore. Existing
    /// Failed rows have no journal row and are never backfilled.
    pub fn ensure_c5_autofile_activation(&self) -> Result<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO daemon_settings (key, value, updated_at) VALUES (?1, ?2, ?2)",
            params![C5_AUTOFILE_ACTIVATION_KEY, now_nanos()],
        )?;
        Ok(())
    }

    /// Atomic status transition plus first-write-wins pending journal stage.
    pub fn update_failed_and_stage_c5_autofile(
        &self,
        session_id: uuid::Uuid,
        cause: AutofileCause,
    ) -> C5TransitionResult<C5StageOutcome> {
        let now = now_nanos();
        let key = c5_autofile_pending_key(session_id);
        let stop_reason = format!("terminal_failure:{}", cause.as_str());
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )
        .map_err(|source| C5TransitionError::Retryable {
            operation: "stage_begin",
            source: DaemonError::Database(source),
        })?;
        if super::sessions::archived_rotation_predecessor_on(&tx, session_id).map_err(|source| {
            C5TransitionError::Retryable {
                operation: "stage_rotation_guard",
                source,
            }
        })? {
            return Ok(C5StageOutcome::SupersededByRotation);
        }
        let changed = tx
            .execute(
                "UPDATE sessions SET status = 'Failed', stop_reason = COALESCE(NULLIF(TRIM(stop_reason), ''), ?1), updated_at = ?2 WHERE id = ?3",
                params![stop_reason, now, session_id.to_string()],
            )
            .map_err(|source| C5TransitionError::Retryable {
                operation: "stage_failed_status",
                source: DaemonError::Database(source),
            })?;
        if changed != 1 {
            return Err(C5TransitionError::MissingSource { session_id });
        }
        let terminal_model_invocation_id: Option<String> = tx
            .query_row(
                "SELECT model_invocation_id FROM sessions WHERE id=?1",
                params![session_id.to_string()],
                |row| row.get(0),
            )
            .map_err(|source| C5TransitionError::Retryable {
                operation: "stage_terminal_invocation_read",
                source: DaemonError::Database(source),
            })?;
        let terminal_model_invocation_id = terminal_model_invocation_id
            .map(|value| {
                uuid::Uuid::parse_str(&value).map_err(|error| C5TransitionError::Retryable {
                    operation: "stage_terminal_invocation_parse",
                    source: DaemonError::Store(format!(
                        "invalid terminal model invocation UUID: {error}"
                    )),
                })
            })
            .transpose()?;
        let value = serde_json::to_string(&C5AutofilePending::new(
            session_id,
            cause,
            now.clone(),
            terminal_model_invocation_id,
        ))
        .map_err(|source| C5TransitionError::Retryable {
            operation: "stage_pending_encode",
            source: DaemonError::Json(source),
        })?;
        tx.execute(
            "INSERT OR IGNORE INTO daemon_settings (key, value, updated_at) VALUES (?1, ?2, ?3)",
            params![key, value, now_nanos()],
        )
        .map_err(|source| C5TransitionError::Retryable {
            operation: "stage_pending_insert",
            source: DaemonError::Database(source),
        })?;
        commit_c5_transaction(tx, "stage_commit")?;
        Ok(C5StageOutcome::Committed)
    }

    /// Enumerate only C5 journal keys, ordered by their indexed primary key.
    pub fn list_c5_autofile_pending(
        &self,
        after_key: Option<&str>,
        limit: usize,
    ) -> Result<Vec<(String, String)>> {
        let upper = format!("{C5_AUTOFILE_PENDING_PREFIX}\u{10ffff}");
        let after = after_key.unwrap_or(C5_AUTOFILE_PENDING_PREFIX);
        let mut stmt = self.conn.prepare(
            "SELECT key, value FROM daemon_settings WHERE key > ?1 AND key < ?2 ORDER BY key ASC LIMIT ?3",
        )?;
        let rows = stmt.query_map(
            params![
                after,
                upper,
                limit.min(C5_AUTOFILE_PENDING_BATCH_SIZE) as i64
            ],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )?;
        rows.map(|row| row.map_err(DaemonError::Database)).collect()
    }

    pub fn resolve_c5_autofile_pending(&self, key: &str) -> Result<()> {
        self.conn
            .execute("DELETE FROM daemon_settings WHERE key = ?1", params![key])?;
        Ok(())
    }

    /// Transaction-composable C5 marker suppression for settlement paths that
    /// must archive the Session, tombstone custody, and finalize a journal item
    /// in the same commit.
    pub fn resolve_c5_autofile_pending_tx(
        tx: &rusqlite::Transaction<'_>,
        session_id: uuid::Uuid,
    ) -> Result<usize> {
        tx.execute(
            "DELETE FROM daemon_settings WHERE key = ?1",
            params![c5_autofile_pending_key(session_id)],
        )
        .map_err(Into::into)
    }

    /// Atomically make archival durable user intent and remove any pending C5
    /// marker. Replay can therefore never observe Archived with a live marker.
    pub fn archive_and_resolve_c5_autofile_pending(
        &self,
        session_id: uuid::Uuid,
    ) -> C5TransitionResult<C5SuppressionOutcome> {
        let tx =
            self.conn
                .unchecked_transaction()
                .map_err(|source| C5TransitionError::Retryable {
                    operation: "archive_begin",
                    source: DaemonError::Database(source),
                })?;
        let changed = tx.execute(
            "UPDATE sessions SET status = 'Archived', pending_archive = 0,
                    retry_attempt = COALESCE(max_retries, retry_attempt), updated_at = ?1 WHERE id = ?2",
            params![now_nanos(), session_id.to_string()],
        ).map_err(|source| C5TransitionError::Retryable {
            operation: "archive_status",
            source: DaemonError::Database(source),
        })?;
        if changed != 1 {
            return Err(C5TransitionError::MissingSource { session_id });
        }
        tx.execute(
            "DELETE FROM daemon_settings WHERE key IN (?1,?2)",
            params![
                c5_autofile_pending_key(session_id),
                super::error_disposition::error_disposition_archived_key(session_id),
            ],
        )
        .map_err(|source| C5TransitionError::Retryable {
            operation: "archive_marker_delete",
            source: DaemonError::Database(source),
        })?;
        super::Store::cancel_queued_recovery_for_archive_on(&tx, session_id).map_err(|source| {
            C5TransitionError::Retryable {
                operation: "archive_recovery_cancel",
                source,
            }
        })?;
        commit_c5_transaction(tx, "archive_commit")?;
        Ok(C5SuppressionOutcome::Committed)
    }

    /// Resolve a pending failure and durably exhaust its retry budget together.
    /// This is the user-intent cancellation primitive; callers mirror the
    /// resulting retry values into memory only after this commits.
    pub fn suppress_c5_autofile_pending_and_exhaust_retry(
        &self,
        session_id: uuid::Uuid,
        max_retries: u8,
    ) -> Result<()> {
        self.acknowledge_c5_autofile_suppression_and_exhaust_retry(session_id, max_retries)
            .map(|_| ())
            .map_err(Into::into)
    }

    /// Typed acknowledgement used by later lifecycle ordering work.  The
    /// compatibility wrapper above preserves the current lifecycle surface.
    pub(crate) fn acknowledge_c5_autofile_suppression_and_exhaust_retry(
        &self,
        session_id: uuid::Uuid,
        max_retries: u8,
    ) -> C5TransitionResult<C5SuppressionOutcome> {
        let tx =
            self.conn
                .unchecked_transaction()
                .map_err(|source| C5TransitionError::Retryable {
                    operation: "suppress_begin",
                    source: DaemonError::Database(source),
                })?;
        let changed = tx.execute(
            "UPDATE sessions SET retry_attempt = ?1, max_retries = ?1, updated_at = ?2 WHERE id = ?3",
            params![max_retries, now_nanos(), session_id.to_string()],
        ).map_err(|source| C5TransitionError::Retryable {
            operation: "suppress_retry_state",
            source: DaemonError::Database(source),
        })?;
        if changed != 1 {
            return Err(C5TransitionError::MissingSource { session_id });
        }
        let marker_deleted = tx
            .execute(
                "DELETE FROM daemon_settings WHERE key = ?1",
                params![c5_autofile_pending_key(session_id)],
            )
            .map_err(|source| C5TransitionError::Retryable {
                operation: "suppress_marker_delete",
                source: DaemonError::Database(source),
            })?;
        commit_c5_transaction(tx, "suppress_commit")?;
        Ok(if marker_deleted == 0 {
            C5SuppressionOutcome::AlreadyResolved
        } else {
            C5SuppressionOutcome::Committed
        })
    }

    /// Admit a retry successor in the one transition that makes it a recovery
    /// owner.  Until this commits there is no child row, no exhausted parent,
    /// and no resolved parent marker; callers must not expose the child.
    pub fn admit_c5_retry_successor(
        &self,
        parent_session_id: uuid::Uuid,
        child: &Session,
        retry_attempt: u8,
        max_retries: u8,
        model_invocation_id: uuid::Uuid,
        expected_marker: &C5AutofilePending,
    ) -> C5TransitionResult<()> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate).map_err(
            |source| C5TransitionError::Retryable {
                operation: "retry_admission_begin",
                source: DaemonError::Database(source),
            },
        )?;
        if self
            .superseded_issue_recovery_notice(parent_session_id)
            .map_err(|source| C5TransitionError::Retryable {
                operation: "retry_admission_issue_fence",
                source,
            })?
            .is_some()
        {
            return Err(C5TransitionError::Conflict {
                operation: "retry_admission_issue_superseded",
                session_id: parent_session_id,
            });
        }
        if child.continued_from != Some(parent_session_id) {
            return Err(C5TransitionError::Conflict {
                operation: "retry_admission_lineage",
                session_id: child.id,
            });
        }
        if expected_marker.source_session_id != parent_session_id {
            return Err(C5TransitionError::Conflict {
                operation: "retry_admission_marker_source",
                session_id: parent_session_id,
            });
        }
        let marker_key = c5_autofile_pending_key(parent_session_id);
        let marker: Option<String> = tx
            .query_row(
                "SELECT value FROM daemon_settings WHERE key = ?1",
                params![marker_key],
                |row| row.get(0),
            )
            .optional()
            .map_err(|source| C5TransitionError::Retryable {
                operation: "retry_admission_marker_read",
                source: DaemonError::Database(source),
            })?;
        let Some(marker) = marker else {
            return Err(C5TransitionError::Conflict {
                operation: "retry_admission_marker_missing",
                session_id: parent_session_id,
            });
        };
        let marker = C5AutofilePending::parse(&marker).map_err(|source| {
            C5TransitionError::InvalidJournal {
                key: c5_autofile_pending_key(parent_session_id),
                source,
            }
        })?;
        if marker != *expected_marker {
            return Err(C5TransitionError::Conflict {
                operation: "retry_admission_marker_compare",
                session_id: parent_session_id,
            });
        }
        if let (Some(root), Some(branch)) = (&child.sandbox_root, &child.sandbox_branch) {
            let prepared = super::sandbox_custody::prepared_reclaim_for_successor_on(
                &tx,
                parent_session_id,
                root,
                branch,
            )
            .map_err(|source| C5TransitionError::Retryable {
                operation: "retry_admission_reclaim_gate",
                source,
            })?;
            if prepared {
                return Err(C5TransitionError::ReclaimPrepared {
                    session_id: parent_session_id,
                });
            }
        }
        let parent_changed = tx
            .execute(
                "UPDATE sessions SET retry_attempt = ?1, max_retries = ?2, updated_at = ?3
                 WHERE id = ?4 AND status = 'Failed' AND retry_attempt = ?5 AND max_retries = ?2",
                params![
                    max_retries,
                    max_retries,
                    now_nanos(),
                    parent_session_id.to_string(),
                    retry_attempt,
                ],
            )
            .map_err(|source| C5TransitionError::Retryable {
                operation: "retry_admission_parent_state",
                source: DaemonError::Database(source),
            })?;
        if parent_changed != 1 {
            return Err(C5TransitionError::Conflict {
                operation: "retry_admission_parent_compare",
                session_id: parent_session_id,
            });
        }
        let pending_question_json = child
            .pending_question
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|source| C5TransitionError::Retryable {
                operation: "retry_admission_pending_question",
                source: DaemonError::Store(format!("Invalid pending question JSON: {source}")),
            })?;
        let context_budget =
            persisted_context_budget(child.context_window, child.resolved_context_budget.as_ref())
                .map_err(|source| C5TransitionError::Retryable {
                    operation: "retry_admission_context_budget",
                    source,
                })?;
        tx.execute(
            "INSERT INTO sessions (id, claude_session_id, provider, query, working_dir, status,
             project_id, pinned_at, created_at, updated_at, cost_usd, duration_ms, num_turns, model,
             input_tokens, output_tokens, context_window,
             total_input_tokens, total_output_tokens, total_cache_creation_tokens, total_cache_read_tokens,
             stop_reason, session_kind, continued_from, handoff_filepath, rotation_depth,
             daemon_input_tokens, daemon_output_tokens, title, description, pipeline_artifact, workflow_id,
             git_branch, active_task, group_id, pending_archive, effort, retry_attempt, max_retries,
             issue_identifier, issue_url, issue_tracker_id, scheduled_job_id,
             rating, harness_version_hash, test_passed, clippy_passed, turn_count, retry_count,
             sandbox_kind, sandbox_root, sandbox_branch, sandbox_cleanup_state, parent_id,
             approval_wait_ms, lead_session_id, is_eval, capability_class,
             topology_node_id, topology_iteration, pending_question_json, work_time_ms,
             testing_needed_at, rotation_disabled_at,
             model_invocation_id, context_window_source, context_window_source_version,
             context_window_source_digest, context_window_observed_at,
             context_window_configured_tokens)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17,
                     ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29, ?30, ?31, ?32,
                     ?33, ?34, ?35, ?36, ?37, ?38, ?39, ?40, ?41, ?42, ?43,
                     ?44, ?45, ?46, ?47, ?48, ?49,
                     ?50, ?51, ?52, ?53, ?54, ?55, ?56, ?57, ?58, ?59, ?60, ?61, ?62, ?63,
                     ?64, ?65, ?66, ?67, ?68, ?69, ?70)",
            params![
                child.id.to_string(), child.claude_session_id,
                session_provider_to_str(child.provider), child.query,
                child.working_dir.to_string_lossy().to_string(), session_status_to_str(child.status),
                child.project_id.map(|id| id.to_string()), child.pinned_at.map(|dt| dt.to_rfc3339()),
                child.created_at.to_rfc3339(), child.updated_at.to_rfc3339(), child.cost_usd,
                child.duration_ms.map(|v| v as i64), child.num_turns.map(|v| v as i32), child.model,
                child.input_tokens.map(|v| v as i64), child.output_tokens.map(|v| v as i64),
                context_budget.context_window, child.total_input_tokens.map(|v| v as i64),
                child.total_output_tokens.map(|v| v as i64), child.total_cache_creation_tokens.map(|v| v as i64),
                child.total_cache_read_tokens.map(|v| v as i64), child.stop_reason.clone(),
                session_kind_to_str(child.session_kind), child.continued_from.map(|id| id.to_string()),
                child.handoff_filepath.clone(), child.rotation_depth as i64,
                child.daemon_input_tokens.map(|v| v as i64), child.daemon_output_tokens.map(|v| v as i64),
                child.title.as_deref(), child.description.as_deref(), child.pipeline_artifact.as_deref(),
                child.workflow_id.map(|id| id.to_string()), child.git_branch.as_deref(), child.active_task.as_deref(),
                child.group_id.map(|id| id.to_string()), child.pending_archive as i64, child.effort.as_deref(),
                retry_attempt, max_retries, child.issue_identifier.as_deref(), child.issue_url.as_deref(),
                child.issue_tracker_id.as_deref(), child.scheduled_job_id.map(|id| id.to_string()), child.rating,
                child.harness_version_hash.as_deref(), child.test_passed.map(i64::from), child.clippy_passed.map(i64::from),
                child.turn_count.map(|v| v as i64), child.retry_count.map(|v| v as i64),
                child.sandbox_kind.map(sandbox_kind_to_str), child.sandbox_root.as_ref().map(|p| p.to_string_lossy().to_string()),
                child.sandbox_branch.as_deref(), child.sandbox_cleanup_state.map(sandbox_cleanup_state_to_str),
                child.parent_id.map(|id| id.to_string()), child.approval_wait_ms.map(|v| v as i64),
                child.lead_session_id.map(|id| id.to_string()), i64::from(child.is_eval),
                child.capability_class.map(capability_class_to_str), child.topology_node_id.as_deref(),
                child.topology_iteration as i64, pending_question_json.as_deref(), child.work_time_ms.map(|v| v as i64),
                child.testing_needed_at.map(|dt| dt.to_rfc3339()),
                child.rotation_disabled_at.map(|dt| dt.to_rfc3339()),
                model_invocation_id.to_string(),
                context_budget.source, context_budget.source_version, context_budget.source_digest,
                context_budget.observed_at,
                context_budget.configured_tokens,
            ],
        )
        .map_err(|source| C5TransitionError::Retryable {
            operation: "retry_admission_child_insert",
            source: DaemonError::Database(source),
        })?;
        let marker_deleted = tx
            .execute(
                "DELETE FROM daemon_settings WHERE key = ?1",
                params![c5_autofile_pending_key(parent_session_id)],
            )
            .map_err(|source| C5TransitionError::Retryable {
                operation: "retry_admission_marker_delete",
                source: DaemonError::Database(source),
            })?;
        if marker_deleted != 1 {
            return Err(C5TransitionError::Conflict {
                operation: "retry_admission_marker_delete",
                session_id: parent_session_id,
            });
        }
        commit_c5_transaction(tx, "retry_admission_commit")
    }

    pub fn get_c5_autofile_pending(&self, key: &str) -> Result<Option<C5AutofilePending>> {
        self.get_daemon_setting(key)?
            .map(|raw| C5AutofilePending::parse(&raw).map_err(Into::into))
            .transpose()
    }

    /// Read a `daemon_settings` value by key. Returns `None` if the row
    /// does not exist (caller decides the default).
    pub fn get_daemon_setting(&self, key: &str) -> Result<Option<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT value FROM daemon_settings WHERE key = ?1")?;
        let mut rows = stmt.query(params![key])?;
        if let Some(row) = rows.next()? {
            Ok(Some(row.get::<_, String>(0)?))
        } else {
            Ok(None)
        }
    }

    /// Read every settings key beginning with `prefix`, ordered lexically.
    /// Callers parse and validate each value; this accessor never invents a
    /// default.
    pub fn list_daemon_settings_with_prefix(&self, prefix: &str) -> Result<Vec<(String, String)>> {
        let mut statement = self.conn.prepare(
            "SELECT key, value FROM daemon_settings WHERE key >= ?1 AND key < ?2 ORDER BY key",
        )?;
        let mut upper = prefix.to_owned();
        upper.push('\u{10ffff}');
        let rows = statement
            .query_map(params![prefix, upper], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// #8701: the providers the operator switched off, read from the persisted `provider_launch.<provider>` rows.
    pub fn providers_switched_off(&self) -> Result<Vec<rsi_common::types::SessionProvider>> {
        let rows = self
            .list_daemon_settings_with_prefix(rsi_common::provider_launch_switch::FIELD_PREFIX)?;
        Ok(rsi_common::provider_launch_switch::switched_off_from_rows(
            rows.iter()
                .map(|(key, value)| (key.as_str(), value.as_str())),
        ))
    }

    /// UPSERT a `daemon_settings` row. Caller MUST pre-validate `value` —
    /// this is a raw write. Timestamp is `chrono::Utc::now().to_rfc3339()`
    /// per the daemon's timestamp convention (CLAUDE.md "Database Rules").
    pub fn set_daemon_setting(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO daemon_settings (key, value, updated_at) \
             VALUES (?1, ?2, ?3) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, \
                                            updated_at = excluded.updated_at",
            params![key, value, Utc::now().to_rfc3339()],
        )?;
        Ok(())
    }

    pub fn record_initiative_provenance(
        &self,
        initiative_id: uuid::Uuid,
        provenance: &rsi_common::initiatives::InitiativeProvenanceV1,
    ) -> Result<()> {
        self.set_daemon_setting(
            &rsi_common::initiatives::InitiativeProvenanceV1::settings_key(initiative_id),
            &serde_json::to_string(provenance)?,
        )
    }

    pub fn initiative_provenance(
        &self,
        initiative_id: uuid::Uuid,
    ) -> Result<Option<rsi_common::initiatives::InitiativeProvenanceV1>> {
        self.get_daemon_setting(
            &rsi_common::initiatives::InitiativeProvenanceV1::settings_key(initiative_id),
        )?
        .map(|raw| {
            serde_json::from_str(&raw).map_err(|error| {
                DaemonError::Store(format!("initiative provenance row is invalid: {error}"))
            })
        })
        .transpose()
    }

    pub fn setting_provenance(
        &self,
    ) -> Result<
        std::collections::BTreeMap<
            String,
            rsi_common::manager_daemon_settings::SettingProvenanceV1,
        >,
    > {
        use rsi_common::manager_daemon_settings::SETTING_PROVENANCE_PREFIX;
        Ok(self
            .list_daemon_settings_with_prefix(SETTING_PROVENANCE_PREFIX)?
            .into_iter()
            .filter_map(|(key, value)| {
                let key = key.strip_prefix(SETTING_PROVENANCE_PREFIX)?.to_string();
                Some((key, serde_json::from_str(&value).ok()?))
            })
            .collect())
    }

    /// Offline recovery's unique-key audit, committed with the caller's
    /// lifecycle and accounting settlement. INSERT refuses a repeated UUID;
    /// this storage makes no database immutability guarantee.
    pub fn insert_recovery_absence_attestation_in_tx(
        tx: &rusqlite::Transaction<'_>,
        id: uuid::Uuid,
        audit: &serde_json::Value,
        at: &str,
    ) -> Result<()> {
        tx.execute(
            "INSERT INTO daemon_settings(key,value,updated_at) VALUES(?1,?2,?3)",
            params![
                format!("recovery_absence_attestation:{id}"),
                serde_json::to_string(audit)?,
                at
            ],
        )?;
        Ok(())
    }
}

pub fn upsert_daemon_setting_on(
    connection: &rusqlite::Connection,
    key: &str,
    value: &str,
    updated_at: &str,
) -> rusqlite::Result<usize> {
    connection.execute(
        "INSERT INTO daemon_settings (key,value,updated_at) VALUES (?1,?2,?3)
         ON CONFLICT(key) DO UPDATE SET value=excluded.value,updated_at=excluded.updated_at",
        params![key, value, updated_at],
    )
}

fn daemon_setting_json_to_text(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Persist the current canonical value for a durable RuntimeConfig field.
/// Returns `Ok(false)` when the field is runtime-mutable but intentionally
/// not durable.
pub fn persist_runtime_config_field(
    store: &Store,
    runtime_config: &crate::config::RuntimeConfig,
    field: &str,
) -> Result<bool> {
    persist_runtime_config_field_with_provenance(store, runtime_config, field, None)
}

/// #8670: the setting rows and the provenance stamp commit in one transaction.
pub fn persist_runtime_config_field_with_provenance(
    store: &Store,
    runtime_config: &crate::config::RuntimeConfig,
    field: &str,
    provenance: Option<&SettingProvenanceV1>,
) -> Result<bool> {
    let Some(value) = runtime_config.persisted_field_value(field) else {
        return Ok(false);
    };
    persist_field_rows(store, field, &value, provenance)?;
    Ok(true)
}

fn persist_field_rows(
    store: &Store,
    field: &str,
    value: &serde_json::Value,
    provenance: Option<&SettingProvenanceV1>,
) -> Result<()> {
    let text = daemon_setting_json_to_text(value);
    let tx = store.conn.unchecked_transaction()?;
    let updated_at = Utc::now().to_rfc3339();
    upsert_daemon_setting_on(&tx, field, &text, &updated_at)?;
    if let Some(alias) = crate::config::bedrock_fallback_alias(field) {
        upsert_daemon_setting_on(&tx, alias, &text, &updated_at)?;
    }
    if let Some(provenance) = provenance
        && is_manager_setting_key(field)
    {
        stamp_provenance_on(&tx, field, provenance, &updated_at)?;
    }
    tx.commit()?;
    Ok(())
}

fn stamp_provenance_on(
    connection: &rusqlite::Connection,
    key: &str,
    provenance: &SettingProvenanceV1,
    updated_at: &str,
) -> Result<()> {
    upsert_daemon_setting_on(
        connection,
        &SettingProvenanceV1::settings_key(key),
        &serde_json::to_string(provenance)?,
        updated_at,
    )?;
    Ok(())
}

/// Persist an already validated canonical value. This is the durable half of
/// the 69A prepare -> persist -> publish transaction; it deliberately does not
/// read mutable runtime state.
pub fn persist_runtime_config_value(
    store: &Store,
    field: &str,
    value: &serde_json::Value,
) -> Result<bool> {
    persist_runtime_config_value_with_provenance(store, field, value, None)
}

pub fn persist_runtime_config_value_with_provenance(
    store: &Store,
    field: &str,
    value: &serde_json::Value,
    provenance: Option<&SettingProvenanceV1>,
) -> Result<bool> {
    if !crate::config::is_persisted_runtime_config_field(field) {
        return Ok(false);
    }
    persist_field_rows(store, field, value, provenance)?;
    Ok(true)
}

/// Persist one validated target-cache config update before publishing it.
///
/// The watermarks are a single invariant-bearing value even though the
/// existing settings table stores them in two rows.  A first one-sided RPC
/// update must therefore seed the unchanged counterpart in the same SQLite
/// transaction; otherwise restart would reject the incomplete pair and lose
/// an update that the daemon already acknowledged.
pub fn persist_sandbox_build_cache_config_update(
    store: &Store,
    field: &str,
    config: rsi_common::sandbox_storage::SandboxBuildCacheReclaimConfig,
) -> Result<bool> {
    persist_sandbox_build_cache_config_update_with_provenance(store, field, config, None)
}

pub fn persist_sandbox_build_cache_config_update_with_provenance(
    store: &Store,
    field: &str,
    config: rsi_common::sandbox_storage::SandboxBuildCacheReclaimConfig,
    provenance: Option<&SettingProvenanceV1>,
) -> Result<bool> {
    const HIGH: &str = "sandbox_build_cache_reclaim_high_watermark_pct";
    const LOW: &str = "sandbox_build_cache_reclaim_low_watermark_pct";

    if field != HIGH && field != LOW {
        let value = match field {
            "sandbox_build_cache_reclaim_enabled" => serde_json::json!(config.enabled),
            "sandbox_build_cache_reclaim_ttl_secs" => serde_json::json!(config.ttl_secs),
            "sandbox_build_cache_reclaim_interval_secs" => {
                serde_json::json!(config.interval_secs)
            }
            "sandbox_build_cache_reclaim_max_candidates" => {
                serde_json::json!(config.max_candidates)
            }
            _ => return Ok(false),
        };
        return persist_runtime_config_value_with_provenance(store, field, &value, provenance);
    }

    let tx = store.conn.unchecked_transaction()?;
    let updated_at = now_nanos();
    for (key, value) in [
        (HIGH, config.high_watermark_pct.to_string()),
        (LOW, config.low_watermark_pct.to_string()),
    ] {
        tx.execute(
            "INSERT INTO daemon_settings (key, value, updated_at) \
             VALUES (?1, ?2, ?3) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, \
                                            updated_at = excluded.updated_at",
            params![key, value, updated_at],
        )?;
    }
    if let Some(provenance) = provenance
        && is_manager_setting_key(field)
    {
        stamp_provenance_on(&tx, field, provenance, &updated_at)?;
    }
    tx.commit()?;
    Ok(true)
}

/// The durable value of one 69A field in `config`, in the form the single
/// field RPC persists it.
fn sandbox_build_cache_field_value(
    field: &str,
    config: &rsi_common::sandbox_storage::SandboxBuildCacheReclaimConfig,
) -> Option<serde_json::Value> {
    Some(match field {
        "sandbox_build_cache_reclaim_enabled" => serde_json::json!(config.enabled),
        "sandbox_build_cache_reclaim_ttl_secs" => serde_json::json!(config.ttl_secs),
        "sandbox_build_cache_reclaim_interval_secs" => {
            serde_json::json!(config.interval_secs)
        }
        "sandbox_build_cache_reclaim_high_watermark_pct" => {
            serde_json::json!(config.high_watermark_pct)
        }
        "sandbox_build_cache_reclaim_low_watermark_pct" => {
            serde_json::json!(config.low_watermark_pct)
        }
        "sandbox_build_cache_reclaim_max_candidates" => {
            serde_json::json!(config.max_candidates)
        }
        _ => return None,
    })
}

/// The rows a batch of 69A updates writes: every named field with its value in
/// the final `config`. The watermarks are one invariant-bearing pair, so naming
/// either writes both (as [`persist_sandbox_build_cache_config_update`] does).
#[must_use]
pub fn sandbox_build_cache_batch_rows(
    fields: &[&str],
    config: &rsi_common::sandbox_storage::SandboxBuildCacheReclaimConfig,
) -> Vec<(String, serde_json::Value)> {
    const HIGH: &str = "sandbox_build_cache_reclaim_high_watermark_pct";
    const LOW: &str = "sandbox_build_cache_reclaim_low_watermark_pct";
    let mut named: Vec<&str> = fields.to_vec();
    if named.iter().any(|field| *field == HIGH || *field == LOW) {
        for pair in [HIGH, LOW] {
            if !named.contains(&pair) {
                named.push(pair);
            }
        }
    }
    named
        .into_iter()
        .filter_map(|field| {
            sandbox_build_cache_field_value(field, config).map(|value| (field.to_string(), value))
        })
        .collect()
}

/// Persist a batch of already validated canonical values in ONE transaction:
/// either every durable row lands or none does. A field that is runtime-only
/// (not durable) is skipped. Returns the number of rows written.
///
/// # Errors
/// Returns the store error of the first failing write; the transaction is
/// rolled back on drop.
pub fn persist_runtime_config_batch(
    store: &Store,
    rows: &[(String, serde_json::Value)],
) -> Result<usize> {
    persist_runtime_config_batch_with_provenance(store, rows, &BatchProvenance::None)
}

/// #8670: the provenance rows a batch replaces; `None` records a key that had no row yet.
pub type PreviousStamps = std::collections::BTreeMap<String, Option<SettingProvenanceV1>>;

/// #8670: what a batch writes to the provenance row of each manager-adjustable key it persists.
pub enum BatchProvenance<'a> {
    None,
    Stamp(&'a SettingProvenanceV1, &'a [&'a str]),
    Restore(&'a PreviousStamps),
}

/// #8670: persists the batch, stamping only the keys in `named` (a watermark written for restart safety keeps its stamp), and records the stamps it replaces in `previous`.
///
/// # Errors
/// Returns the store error of the provenance read or the batch write.
pub fn persist_runtime_config_batch_stamped(
    store: &Store,
    rows: &[(String, serde_json::Value)],
    stamp: Option<(&SettingProvenanceV1, &[&str])>,
    previous: &mut PreviousStamps,
) -> Result<usize> {
    previous.clear();
    let Some((stamp, named)) = stamp else {
        return persist_runtime_config_batch_with_provenance(store, rows, &BatchProvenance::None);
    };
    let prior = store.setting_provenance()?;
    for field in named {
        if is_manager_setting_key(field) {
            previous.insert((*field).to_string(), prior.get(*field).cloned());
        }
    }
    persist_runtime_config_batch_with_provenance(store, rows, &BatchProvenance::Stamp(stamp, named))
}

/// #8670: undoes [`persist_runtime_config_batch_stamped`], putting each replaced stamp back and removing one that had no prior row.
pub fn restore_runtime_config_batch(
    store: &Store,
    rows: &[(String, serde_json::Value)],
    previous: &PreviousStamps,
) -> Result<usize> {
    persist_runtime_config_batch_with_provenance(store, rows, &BatchProvenance::Restore(previous))
}

pub fn persist_runtime_config_batch_with_provenance(
    store: &Store,
    rows: &[(String, serde_json::Value)],
    provenance: &BatchProvenance<'_>,
) -> Result<usize> {
    let tx = store.conn.unchecked_transaction()?;
    let updated_at = now_nanos();
    let mut written = 0usize;
    for (field, value) in rows {
        if !crate::config::is_persisted_runtime_config_field(field) {
            continue;
        }
        tx.execute(
            "INSERT INTO daemon_settings (key, value, updated_at) \
             VALUES (?1, ?2, ?3) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, \
                                            updated_at = excluded.updated_at",
            params![field, daemon_setting_json_to_text(value), updated_at],
        )?;
        written += 1;
        if let Some(alias) = crate::config::bedrock_fallback_alias(field) {
            tx.execute(
                "INSERT INTO daemon_settings (key, value, updated_at) \
                 VALUES (?1, ?2, ?3) \
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value, \
                                                updated_at = excluded.updated_at",
                params![alias, daemon_setting_json_to_text(value), updated_at],
            )?;
        }
        if is_manager_setting_key(field) {
            match provenance {
                BatchProvenance::None => {}
                BatchProvenance::Stamp(stamp, named) => {
                    if named.contains(&field.as_str()) {
                        stamp_provenance_on(&tx, field, stamp, &updated_at)?;
                    }
                }
                BatchProvenance::Restore(previous) => match previous.get(field) {
                    Some(Some(stamp)) => stamp_provenance_on(&tx, field, stamp, &updated_at)?,
                    Some(None) => {
                        tx.execute(
                            "DELETE FROM daemon_settings WHERE key = ?1",
                            params![SettingProvenanceV1::settings_key(field)],
                        )?;
                    }
                    None => {}
                },
            }
        }
    }
    tx.commit()?;
    Ok(written)
}

/// Replay a memory high/max pair together so either legitimate update order
/// survives restart and a corrupt pair cannot be half-published.
fn complete_scope_memory_pair(
    default_high: u64,
    default_max: u64,
    saved_high: Option<u64>,
    saved_max: Option<u64>,
) -> (u64, u64) {
    match (saved_high, saved_max) {
        (Some(high), Some(max)) => (high, max),
        (Some(high), None) => (high, default_max.max(high.saturating_add(1))),
        (None, Some(max)) => (default_high.min(max.saturating_sub(1)), max),
        (None, None) => (default_high, default_max),
    }
}

fn apply_persisted_scope_memory_pair(
    store: &Store,
    runtime_config: &crate::config::RuntimeConfig,
    high_field: &str,
    max_field: &str,
) -> Result<usize> {
    let high_raw = store.get_daemon_setting(high_field)?;
    let max_raw = store.get_daemon_setting(max_field)?;
    if high_raw.is_none() && max_raw.is_none() {
        return Ok(0);
    }
    let defaults = runtime_config.to_json();
    let saved_high = high_raw
        .as_deref()
        .and_then(|raw| daemon_setting_text_to_json(high_field, raw).as_u64());
    let saved_max = max_raw
        .as_deref()
        .and_then(|raw| daemon_setting_text_to_json(max_field, raw).as_u64());
    let pair = if (high_raw.is_some() && saved_high.is_none())
        || (max_raw.is_some() && saved_max.is_none())
    {
        None
    } else {
        Some(complete_scope_memory_pair(
            defaults[high_field]
                .as_u64()
                .expect("numeric scope default"),
            defaults[max_field].as_u64().expect("numeric scope default"),
            saved_high,
            saved_max,
        ))
    };
    let valid = pair.filter(|(high, max)| {
        (crate::config::SEEDD_SCOPE_MEMORY_LIMIT_MIB_MIN
            ..=crate::config::SEEDD_SCOPE_MEMORY_LIMIT_MIB_MAX)
            .contains(high)
            && (crate::config::SEEDD_SCOPE_MEMORY_LIMIT_MIB_MIN
                ..=crate::config::SEEDD_SCOPE_MEMORY_LIMIT_MIB_MAX)
                .contains(max)
            && high < max
    });
    let Some((high, max)) = valid else {
        tracing::warn!(
            high_field,
            max_field,
            high = ?high_raw,
            max = ?max_raw,
            "Ignoring invalid persisted systemd scope memory pair"
        );
        return Ok(0);
    };

    // Both target values have been validated. Choose an order that keeps the
    // invariant true at each atomic field write, including pairs entirely
    // above or below the defaults. Boot replay has no concurrent readers.
    let current_max = defaults[max_field]
        .as_u64()
        .expect("scope default is numeric");
    let ordered = if high >= current_max {
        [(max_field, max), (high_field, high)]
    } else {
        [(high_field, high), (max_field, max)]
    };
    for (field, value) in ordered {
        runtime_config
            .update_field(field, &serde_json::json!(value))
            .expect("validated scope memory pair replays in invariant-preserving order");
    }
    Ok(usize::from(high_raw.is_some()) + usize::from(max_raw.is_some()))
}

/// Re-apply durable RuntimeConfig rows from SQLite to a freshly-created
/// `RuntimeConfig`. Invalid rows are ignored with a warning so a corrupt
/// setting cannot prevent the daemon from booting.
pub fn apply_persisted_runtime_config(
    store: &Store,
    runtime_config: &crate::config::RuntimeConfig,
) -> Result<usize> {
    let mut applied = 0;
    let high_field = "sandbox_build_cache_reclaim_high_watermark_pct";
    let low_field = "sandbox_build_cache_reclaim_low_watermark_pct";
    let high_raw = store.get_daemon_setting(high_field)?;
    let low_raw = store.get_daemon_setting(low_field)?;
    match (high_raw.as_deref(), low_raw.as_deref()) {
        (None, None) => {}
        (Some(high), Some(low)) => {
            let mut snapshot = runtime_config.sandbox_build_cache_reclaim_snapshot();
            let parsed = serde_json::from_str::<u8>(high)
                .ok()
                .zip(serde_json::from_str::<u8>(low).ok())
                .and_then(|(high, low)| {
                    snapshot.high_watermark_pct = high;
                    snapshot.low_watermark_pct = low;
                    snapshot.validate().ok()
                });
            if let Some(snapshot) = parsed {
                runtime_config.publish_sandbox_build_cache_config(snapshot);
                applied += 2;
            } else {
                tracing::warn!(
                    high = %high,
                    low = %low,
                    "Ignoring invalid persisted target-cache watermark pair"
                );
            }
        }
        (high, low) => tracing::warn!(
            high = ?high,
            low = ?low,
            "Ignoring incomplete persisted target-cache watermark pair"
        ),
    }
    for (high, max) in [
        ("rsid_scope_memory_high_mib", "rsid_scope_memory_max_mib"),
        (
            "worker_scope_memory_high_mib",
            "worker_scope_memory_max_mib",
        ),
    ] {
        applied += apply_persisted_scope_memory_pair(store, runtime_config, high, max)?;
    }
    for field in crate::config::PERSISTED_RUNTIME_CONFIG_FIELDS {
        if *field == high_field
            || *field == low_field
            || matches!(
                *field,
                "rsid_scope_memory_high_mib"
                    | "rsid_scope_memory_max_mib"
                    | "worker_scope_memory_high_mib"
                    | "worker_scope_memory_max_mib"
            )
        {
            continue;
        }
        let Some(raw) = store.get_daemon_setting(field)? else {
            continue;
        };
        let value = daemon_setting_text_to_json(field, &raw);
        match runtime_config.update_field(field, &value) {
            Ok(true) => applied += 1,
            Ok(false) => tracing::warn!(
                field = %field,
                "Persisted daemon setting field is no longer recognized"
            ),
            Err(e) => tracing::warn!(
                field = %field,
                raw = %raw,
                error = %e,
                "Ignoring invalid persisted daemon setting"
            ),
        }
    }
    let mut routes = store.conn.prepare(
        "SELECT key, value FROM daemon_settings WHERE key LIKE 'api_route.openrouter.%' OR key LIKE 'api_route.bedrock.%' OR key LIKE 'coordinator_context_cap.%' OR key LIKE 'worker_context_cap.%'",
    )?;
    let rows = routes.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    for row in rows {
        let (field, raw) = row?;
        if crate::config::is_persisted_runtime_config_field(&field) {
            if runtime_config
                .update_field(&field, &daemon_setting_text_to_json(&field, &raw))
                .is_ok()
            {
                applied += 1;
            }
        }
    }
    // Not counted in `applied`: that is the number of persisted rows applied, and
    // a fresh-install default is resolved at boot, never persisted (#6598).
    let defaulted = apply_fresh_install_role_defaults(store, runtime_config)?;
    if defaulted > 0 {
        tracing::debug!(defaulted, "Resolved fresh-install helper role defaults");
    }
    Ok(applied)
}

/// The helper Model Roles whose fresh-install default is not Local `gemma4`
/// (#6598): the persisted `(model key, provider key)` pair of each. The
/// Session summarizer follows Memory until picked, so it has no pair of its own.
const FRESH_DEFAULT_ROLE_KEYS: [(&str, &str); 3] = [
    ("title_model_local", "title_model_provider"),
    (
        "prompt_compile_model_local",
        "prompt_compile_model_provider",
    ),
    ("memory_model_fallback", "memory_model_fallback_provider"),
];

/// #6598: a role with no saved pick (neither its model nor its provider row is
/// stored) runs on the cheapest Claude model the launch policy allows, or is
/// unset when the host allows none. A saved pick is never changed. The default
/// is not persisted, so it is resolved again at every boot against the live
/// launch policy. Returns how many roles it set.
pub fn apply_fresh_install_role_defaults(
    store: &Store,
    runtime_config: &crate::config::RuntimeConfig,
) -> Result<usize> {
    use rsi_common::model_role_defaults::resolve_fresh_role_default;
    let default = resolve_fresh_role_default(&|provider, model| {
        runtime_config
            .launch_model_refusal(provider, Some(model))
            .is_none()
    });
    let (provider, model) = default.stored();
    let mut set = 0;
    for (model_key, provider_key) in FRESH_DEFAULT_ROLE_KEYS {
        if store.get_daemon_setting(model_key)?.is_some()
            || store.get_daemon_setting(provider_key)?.is_some()
        {
            continue;
        }
        match model_key {
            "title_model_local" => {
                *runtime_config.title_model_local.write() = model.clone();
                rsid_core::helper_off::publish(
                    rsid_core::helper_off::Helper::Title,
                    rsid_core::helper_off::is_off(&model),
                );
                *runtime_config.title_model_provider.write() = provider;
            }
            "prompt_compile_model_local" => {
                *runtime_config.prompt_compile_model_local.write() = model.clone();
                rsid_core::helper_off::publish(
                    rsid_core::helper_off::Helper::PromptCompile,
                    rsid_core::helper_off::is_off(&model),
                );
                *runtime_config.prompt_compile_model_provider.write() = provider;
            }
            _ => {
                *runtime_config.memory_model_fallback.write() = model.clone();
                rsid_core::helper_off::publish(
                    rsid_core::helper_off::Helper::Memory,
                    rsid_core::helper_off::is_off(&model),
                );
                *runtime_config.memory_model_fallback_provider.write() = provider;
            }
        }
        set += 1;
    }
    Ok(set)
}

/// One-time migration: if `daemon_settings` has no row for
/// `system_prompt_preset`, seed it from `~/.rsi-seed/state.json`'s legacy
/// `settings.system_prompt_preset` field. If state.json is absent or the
/// field is missing/Default, seed `"default"`. Idempotent — survives
/// daemon restarts (subsequent calls return early after the row exists).
///
/// Returns the resulting (now-persisted) canonical slug for the seed
/// value, suitable for handing to `RuntimeConfig::from_config`.
pub fn maybe_import_legacy_system_prompt_preset(
    store: &Store,
    state_json_path: &Path,
) -> Result<String> {
    // Idempotency: if the row exists, return it.
    if let Some(existing) = store.get_daemon_setting(KEY_SYSTEM_PROMPT_PRESET)? {
        tracing::info!(
            value = %existing,
            "system_prompt_preset already in daemon_settings (RSI-026)"
        );
        return Ok(existing);
    }

    // Attempt legacy import from state.json. Failures are non-fatal —
    // we always seed at least "default" so the row exists after boot.
    let mut seed: String = "default".into();
    if state_json_path.exists() {
        match std::fs::read_to_string(state_json_path) {
            Ok(raw) => match serde_json::from_str::<serde_json::Value>(&raw) {
                Ok(json) => {
                    if let Some(preset) = json
                        .get("settings")
                        .and_then(|s| s.get("system_prompt_preset"))
                        .and_then(|p| p.as_str())
                    {
                        if let Some(canonical) =
                            crate::config::normalize_system_prompt_preset(preset)
                        {
                            seed = canonical.to_string();
                            tracing::info!(
                                value = %seed,
                                "Imported legacy system_prompt_preset from state.json (RSI-026)"
                            );
                        } else {
                            tracing::warn!(
                                raw = %preset,
                                "Unknown system_prompt_preset in state.json — seeding default"
                            );
                        }
                    }
                }
                Err(e) => tracing::warn!(
                    error = %e,
                    "state.json parse failed during preset import (RSI-026)"
                ),
            },
            Err(e) => tracing::warn!(
                error = %e,
                "state.json read failed during preset import (RSI-026)"
            ),
        }
    } else {
        tracing::debug!("state.json absent during preset import (clean install)");
    }

    store.set_daemon_setting(KEY_SYSTEM_PROMPT_PRESET, &seed)?;
    Ok(seed)
}

/// Import the four former TUI-owned memory settings only where no daemon row
/// exists. A missing or unreadable state file leaves daemon defaults intact.
///
/// # Errors
/// Returns a store error if a settings row cannot be read or inserted.
pub fn maybe_import_legacy_memory_settings(store: &Store, state_json_path: &Path) -> Result<()> {
    const FIELDS: [(&str, &str); 4] = [
        ("memory_enabled", "memory_enabled"),
        ("dream_enabled", "dream_enabled"),
        ("dream_observation_threshold", "observation_threshold"),
        ("dream_cooldown_secs", "dream_cooldown_secs"),
    ];
    if FIELDS
        .iter()
        .map(|(field, _)| store.get_daemon_setting(field))
        .collect::<Result<Vec<_>>>()?
        .iter()
        .all(Option::is_some)
    {
        return Ok(());
    }
    let raw = match std::fs::read_to_string(state_json_path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            tracing::warn!(%error, "Could not read state.json for memory settings import");
            return Ok(());
        }
    };
    let json: serde_json::Value = match serde_json::from_str(&raw) {
        Ok(json) => json,
        Err(error) => {
            tracing::warn!(%error, "Could not parse state.json for memory settings import");
            return Ok(());
        }
    };
    let Some(settings) = json.get("settings") else {
        return Ok(());
    };
    let validator = crate::config::RuntimeConfig::from_config(&crate::config::Config::default());
    for (field, legacy_field) in FIELDS {
        if store.get_daemon_setting(field)?.is_some() {
            continue;
        }
        let Some(value) = settings.get(legacy_field) else {
            continue;
        };
        if !matches!(validator.stage_field(field, value), Ok(true)) {
            tracing::warn!(%field, "Invalid legacy memory setting; keeping daemon default");
            continue;
        }
        store.conn.execute(
            "INSERT OR IGNORE INTO daemon_settings (key, value, updated_at) VALUES (?1, ?2, ?3)",
            params![field, daemon_setting_json_to_text(value), now_nanos()],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsi_common::types::SessionProvider;
    use std::io::Write;
    use tempfile::tempdir;

    fn open_store(dir: &std::path::Path) -> Store {
        Store::open_test_fixture(&dir.join("seed.db")).expect("Store::open")
    }

    #[allow(clippy::unwrap_used)]
    fn legacy_memory_state(path: &Path, memory: bool, dream: bool, threshold: u64, cooldown: u64) {
        std::fs::write(
            path,
            serde_json::json!({"settings": {
                "memory_enabled": memory,
                "dream_enabled": dream,
                "observation_threshold": threshold,
                "dream_cooldown_secs": cooldown
            }})
            .to_string(),
        )
        .unwrap();
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    #[allow(clippy::unwrap_used)]
    fn legacy_memory_import_keeps_existing_rows_when_state_json_differs() {
        let tmp = tempdir().unwrap();
        let store = open_store(tmp.path());
        let path = tmp.path().join("state.json");
        legacy_memory_state(&path, true, true, 25, 60);
        for (field, value) in [
            ("memory_enabled", "false"),
            ("dream_enabled", "false"),
            ("dream_observation_threshold", "50"),
            ("dream_cooldown_secs", "28800"),
        ] {
            store.set_daemon_setting(field, value).unwrap();
        }
        maybe_import_legacy_memory_settings(&store, &path).unwrap();
        for (field, value) in [
            ("memory_enabled", "false"),
            ("dream_enabled", "false"),
            ("dream_observation_threshold", "50"),
            ("dream_cooldown_secs", "28800"),
        ] {
            assert_eq!(
                store.get_daemon_setting(field).unwrap().as_deref(),
                Some(value)
            );
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    #[allow(clippy::unwrap_used)]
    fn legacy_memory_import_seeds_rows_from_state_json_when_absent() {
        let tmp = tempdir().unwrap();
        let store = open_store(tmp.path());
        let path = tmp.path().join("state.json");
        legacy_memory_state(&path, false, true, 25, 60);
        maybe_import_legacy_memory_settings(&store, &path).unwrap();
        for (field, value) in [
            ("memory_enabled", "false"),
            ("dream_enabled", "true"),
            ("dream_observation_threshold", "25"),
            ("dream_cooldown_secs", "60"),
        ] {
            assert_eq!(
                store.get_daemon_setting(field).unwrap().as_deref(),
                Some(value)
            );
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    #[allow(clippy::unwrap_used)]
    fn legacy_memory_import_is_idempotent() {
        let tmp = tempdir().unwrap();
        let store = open_store(tmp.path());
        let path = tmp.path().join("state.json");
        legacy_memory_state(&path, false, true, 25, 60);
        maybe_import_legacy_memory_settings(&store, &path).unwrap();
        legacy_memory_state(&path, true, false, 50, 120);
        maybe_import_legacy_memory_settings(&store, &path).unwrap();
        assert_eq!(
            store
                .get_daemon_setting("memory_enabled")
                .unwrap()
                .as_deref(),
            Some("false")
        );
        assert_eq!(
            store
                .get_daemon_setting("dream_enabled")
                .unwrap()
                .as_deref(),
            Some("true")
        );
        assert_eq!(
            store
                .get_daemon_setting("dream_observation_threshold")
                .unwrap()
                .as_deref(),
            Some("25")
        );
        assert_eq!(
            store
                .get_daemon_setting("dream_cooldown_secs")
                .unwrap()
                .as_deref(),
            Some("60")
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    #[allow(clippy::unwrap_used)]
    fn legacy_memory_import_writes_nothing_without_state_json_value() {
        for contents in [
            None,
            Some("invalid{"),
            Some("{\"settings\":{}}"),
            Some("{\"settings\":{\"memory_enabled\":\"wrong\"}}"),
        ] {
            let tmp = tempdir().unwrap();
            let store = open_store(tmp.path());
            let path = tmp.path().join("state.json");
            if let Some(contents) = contents {
                std::fs::write(&path, contents).unwrap();
            }
            maybe_import_legacy_memory_settings(&store, &path).unwrap();
            for field in [
                "memory_enabled",
                "dream_enabled",
                "dream_observation_threshold",
                "dream_cooldown_secs",
            ] {
                assert_eq!(store.get_daemon_setting(field).unwrap(), None);
            }
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn daemon_settings_get_missing_returns_none() {
        let tmp = tempdir().unwrap();
        let store = open_store(tmp.path());
        let v = store
            .get_daemon_setting("nonexistent_key")
            .expect("get_daemon_setting");
        assert!(v.is_none());
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn daemon_settings_upsert_roundtrip() {
        let tmp = tempdir().unwrap();
        let store = open_store(tmp.path());

        // First write.
        store
            .set_daemon_setting("test_key", "first_value")
            .expect("first set");
        let v1 = store.get_daemon_setting("test_key").unwrap();
        assert_eq!(v1.as_deref(), Some("first_value"));

        // Fetch the first updated_at timestamp.
        let ts1: String = store
            .conn
            .query_row(
                "SELECT updated_at FROM daemon_settings WHERE key = ?1",
                params!["test_key"],
                |row| row.get(0),
            )
            .expect("read updated_at");

        // Sleep briefly so the second write produces a strictly later RFC3339
        // timestamp (chrono::Utc::now is nanosecond-resolution but we want to
        // exercise the ON CONFLICT path without depending on sub-ms ticks).
        std::thread::sleep(std::time::Duration::from_millis(10));

        // Second write — UPSERT must overwrite both columns.
        store
            .set_daemon_setting("test_key", "second_value")
            .expect("second set");
        let v2 = store.get_daemon_setting("test_key").unwrap();
        assert_eq!(v2.as_deref(), Some("second_value"));

        let ts2: String = store
            .conn
            .query_row(
                "SELECT updated_at FROM daemon_settings WHERE key = ?1",
                params!["test_key"],
                |row| row.get(0),
            )
            .expect("read updated_at");
        assert!(ts2 > ts1, "updated_at should advance: ts1={ts1}, ts2={ts2}");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn runtime_config_field_persistence_roundtrip() {
        let tmp = tempdir().unwrap();
        let store = open_store(tmp.path());
        let config = crate::config::Config::from_env();
        let rc = crate::config::RuntimeConfig::from_config(&config);

        rc.update_field(
            "codex_sandbox_mode",
            &serde_json::json!("danger-full-access"),
        )
        .unwrap();
        let persisted = persist_runtime_config_field(&store, &rc, "codex_sandbox_mode")
            .expect("persist_runtime_config_field");
        assert!(persisted);
        assert_eq!(
            store
                .get_daemon_setting("codex_sandbox_mode")
                .unwrap()
                .as_deref(),
            Some("danger-full-access")
        );

        let restarted = crate::config::RuntimeConfig::from_config(&config);
        let applied = apply_persisted_runtime_config(&store, &restarted)
            .expect("apply_persisted_runtime_config");
        assert_eq!(applied, 1);
        assert_eq!(
            restarted
                .to_json()
                .get("codex_sandbox_mode")
                .and_then(|v| v.as_str()),
            Some("danger-full-access")
        );
    }

    /// Issue #1628: `editing_mode` starts `unset`, persists, and survives a
    /// restart as the chosen mode.
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn editing_mode_persistence_roundtrip() {
        let tmp = tempdir().unwrap();
        let store = open_store(tmp.path());
        let config = crate::config::Config::from_env();
        let rc = crate::config::RuntimeConfig::from_config(&config);
        assert_eq!(rc.to_json()["editing_mode"], "unset");

        rc.update_field("editing_mode", &serde_json::json!("standard"))
            .unwrap();
        assert!(persist_runtime_config_field(&store, &rc, "editing_mode").unwrap());
        assert_eq!(
            store.get_daemon_setting("editing_mode").unwrap().as_deref(),
            Some("standard")
        );

        let restarted = crate::config::RuntimeConfig::from_config(&config);
        apply_persisted_runtime_config(&store, &restarted).unwrap();
        assert_eq!(restarted.to_json()["editing_mode"], "standard");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn remote_media_retention_keeps_by_default_and_survives_a_restart() {
        use rsid_core::remote_media_retention_setting as setting;
        let tmp = tempdir().unwrap();
        let store = open_store(tmp.path());
        let config = crate::config::Config::from_env();

        let fresh = crate::config::RuntimeConfig::from_config(&config);
        apply_persisted_runtime_config(&store, &fresh).unwrap();
        assert_eq!(fresh.to_json()[setting::FIELD], 0);
        assert_eq!(store.get_daemon_setting(setting::FIELD).unwrap(), None);

        let restarted = crate::config::RuntimeConfig::from_config(&config);
        apply_persisted_runtime_config(&store, &restarted).unwrap();
        assert_eq!(
            restarted.to_json()[setting::FIELD],
            0,
            "keep is unchanged across a restart"
        );

        restarted
            .update_field(setting::FIELD, &serde_json::json!(30))
            .unwrap();
        assert!(persist_runtime_config_field(&store, &restarted, setting::FIELD).unwrap());
        assert_eq!(
            store.get_daemon_setting(setting::FIELD).unwrap().as_deref(),
            Some("30")
        );
        setting::set_days(0);

        let again = crate::config::RuntimeConfig::from_config(&config);
        apply_persisted_runtime_config(&store, &again).unwrap();
        assert_eq!(again.to_json()[setting::FIELD], 30);
        assert_eq!(
            setting::current_days(),
            30,
            "the restart publishes it to the pass"
        );
        assert_eq!(again.to_json()["paste_retention_referenced_days"], 0);
        setting::set_days(0);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn runtime_config_bool_field_persistence_roundtrip() {
        let tmp = tempdir().unwrap();
        let store = open_store(tmp.path());
        let config = crate::config::Config::from_env();
        let rc = crate::config::RuntimeConfig::from_config(&config);
        store.set_daemon_setting("queue_enabled", "false").unwrap();

        rc.update_field("memory_enabled", &serde_json::json!(false))
            .unwrap();
        persist_runtime_config_field(&store, &rc, "memory_enabled")
            .expect("persist_runtime_config_field");

        let restarted = crate::config::RuntimeConfig::from_config(&config);
        assert_eq!(
            apply_persisted_runtime_config(&store, &restarted).unwrap(),
            1
        );
        assert_eq!(restarted.to_json()["memory_enabled"], false);
        assert_eq!(
            store
                .get_daemon_setting("queue_enabled")
                .unwrap()
                .as_deref(),
            Some("false")
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn daemon_settings_restarts_target_cache_watermark_pairs_exactly() {
        let tmp = tempdir().unwrap();
        let store = open_store(tmp.path());
        let config = crate::config::Config::from_env();

        for (high, low) in [(50, 40), (95, 90)] {
            store
                .set_daemon_setting(
                    "sandbox_build_cache_reclaim_high_watermark_pct",
                    &high.to_string(),
                )
                .unwrap();
            store
                .set_daemon_setting(
                    "sandbox_build_cache_reclaim_low_watermark_pct",
                    &low.to_string(),
                )
                .unwrap();
            let restarted = crate::config::RuntimeConfig::from_config(&config);
            apply_persisted_runtime_config(&store, &restarted).unwrap();
            let snapshot = restarted.sandbox_build_cache_reclaim_snapshot();
            assert_eq!(
                (snapshot.high_watermark_pct, snapshot.low_watermark_pct),
                (high, low)
            );
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn daemon_settings_restarts_raised_and_lowered_scope_memory_pairs() {
        let tmp = tempdir().unwrap();
        let store = open_store(tmp.path());
        let config = crate::config::Config::from_env();

        for (prefix, high, max) in [
            ("rsid_scope", 8192_u64, 12_288_u64),
            ("rsid_scope", 4096, 5120),
            ("worker_scope", 8192, 12_288),
            ("worker_scope", 4096, 5120),
        ] {
            let high_field = format!("{prefix}_memory_high_mib");
            let max_field = format!("{prefix}_memory_max_mib");
            store
                .set_daemon_setting(&high_field, &high.to_string())
                .unwrap();
            store
                .set_daemon_setting(&max_field, &max.to_string())
                .unwrap();
            let restarted = crate::config::RuntimeConfig::from_config(&config);
            apply_persisted_runtime_config(&store, &restarted).unwrap();
            let snapshot = restarted.to_json();
            assert_eq!(snapshot[high_field.as_str()], high, "{prefix} high");
            assert_eq!(snapshot[max_field.as_str()], max, "{prefix} max");
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn daemon_settings_replays_one_sided_worker_limits_across_host_defaults() {
        assert_eq!(
            complete_scope_memory_pair(18_000, 23_000, None, Some(8192)),
            (8191, 8192)
        );
        assert_eq!(
            complete_scope_memory_pair(6144, 8192, Some(16_384), None),
            (16_384, 16_385)
        );

        let store = Store::open_in_memory().unwrap();
        store
            .set_daemon_setting("worker_scope_memory_max_mib", "8192")
            .unwrap();
        let runtime = crate::config::RuntimeConfig::from_config(&crate::config::Config::default());
        runtime
            .update_field("worker_scope_memory_max_mib", &serde_json::json!(1_048_576))
            .unwrap();
        runtime
            .update_field("worker_scope_memory_high_mib", &serde_json::json!(16_384))
            .unwrap();
        runtime
            .update_field("worker_scope_memory_max_mib", &serde_json::json!(20_000))
            .unwrap();
        apply_persisted_runtime_config(&store, &runtime).unwrap();
        let snapshot = runtime.to_json();
        assert_eq!(snapshot["worker_scope_memory_high_mib"], 8191);
        assert_eq!(snapshot["worker_scope_memory_max_mib"], 8192);

        let store = Store::open_in_memory().unwrap();
        store
            .set_daemon_setting("worker_scope_memory_high_mib", "16384")
            .unwrap();
        let runtime = crate::config::RuntimeConfig::from_config(&crate::config::Config::default());
        runtime
            .update_field("worker_scope_memory_max_mib", &serde_json::json!(1_048_576))
            .unwrap();
        runtime
            .update_field("worker_scope_memory_high_mib", &serde_json::json!(6144))
            .unwrap();
        runtime
            .update_field("worker_scope_memory_max_mib", &serde_json::json!(8192))
            .unwrap();
        apply_persisted_runtime_config(&store, &runtime).unwrap();
        let snapshot = runtime.to_json();
        assert_eq!(snapshot["worker_scope_memory_high_mib"], 16_384);
        assert_eq!(snapshot["worker_scope_memory_max_mib"], 16_385);
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn daemon_settings_ignores_invalid_scope_memory_pair_as_a_unit() {
        let tmp = tempdir().unwrap();
        let store = open_store(tmp.path());
        store
            .set_daemon_setting("worker_scope_memory_high_mib", "8192")
            .unwrap();
        store
            .set_daemon_setting("worker_scope_memory_max_mib", "4096")
            .unwrap();
        let restarted =
            crate::config::RuntimeConfig::from_config(&crate::config::Config::from_env());
        let defaults = restarted.to_json();
        apply_persisted_runtime_config(&store, &restarted).unwrap();
        let snapshot = restarted.to_json();
        assert_eq!(
            snapshot["worker_scope_memory_high_mib"],
            defaults["worker_scope_memory_high_mib"]
        );
        assert_eq!(
            snapshot["worker_scope_memory_max_mib"],
            defaults["worker_scope_memory_max_mib"]
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn daemon_settings_rejects_incomplete_or_invalid_watermark_pairs_atomically() {
        let tmp = tempdir().unwrap();
        let store = open_store(tmp.path());
        let config = crate::config::Config::from_env();

        store
            .set_daemon_setting("sandbox_build_cache_reclaim_high_watermark_pct", "50")
            .unwrap();
        let restarted = crate::config::RuntimeConfig::from_config(&config);
        apply_persisted_runtime_config(&store, &restarted).unwrap();
        assert_eq!(
            restarted.sandbox_build_cache_reclaim_snapshot(),
            crate::config::RuntimeConfig::from_config(&config)
                .sandbox_build_cache_reclaim_snapshot()
        );

        store
            .set_daemon_setting("sandbox_build_cache_reclaim_low_watermark_pct", "60")
            .unwrap();
        let restarted = crate::config::RuntimeConfig::from_config(&config);
        apply_persisted_runtime_config(&store, &restarted).unwrap();
        let snapshot = restarted.sandbox_build_cache_reclaim_snapshot();
        assert_eq!(
            (snapshot.high_watermark_pct, snapshot.low_watermark_pct),
            (
                crate::config::SANDBOX_BUILD_CACHE_RECLAIM_HIGH_WATERMARK_PCT_DEFAULT,
                crate::config::SANDBOX_BUILD_CACHE_RECLAIM_LOW_WATERMARK_PCT_DEFAULT,
            )
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn canonical_target_cache_setting_failure_leaves_existing_row_unchanged() {
        let tmp = tempdir().unwrap();
        let store = open_store(tmp.path());
        let field = "sandbox_build_cache_reclaim_ttl_secs";
        store.set_daemon_setting(field, "21600").unwrap();
        store
            .conn
            .execute_batch(
                "CREATE TRIGGER reject_target_cache_setting BEFORE UPDATE ON daemon_settings
                 WHEN NEW.key='sandbox_build_cache_reclaim_ttl_secs'
                 BEGIN SELECT RAISE(FAIL, 'injected durable failure'); END;",
            )
            .unwrap();
        assert!(persist_runtime_config_value(&store, field, &serde_json::json!(3600)).is_err());
        assert_eq!(
            store.get_daemon_setting(field).unwrap().as_deref(),
            Some("21600")
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn import_legacy_system_prompt_preset_seeds_default_when_state_json_absent() {
        let tmp = tempdir().unwrap();
        let store = open_store(tmp.path());
        let missing = tmp.path().join("does-not-exist.json");
        let result = maybe_import_legacy_system_prompt_preset(&store, &missing)
            .expect("import succeeds with missing state.json");
        assert_eq!(result, "default");
        let row = store.get_daemon_setting(KEY_SYSTEM_PROMPT_PRESET).unwrap();
        assert_eq!(row.as_deref(), Some("default"));
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn import_legacy_system_prompt_preset_imports_concise_from_state_json() {
        let tmp = tempdir().unwrap();
        let store = open_store(tmp.path());
        let state_path = tmp.path().join("state.json");
        let mut f = std::fs::File::create(&state_path).unwrap();
        writeln!(f, r#"{{"settings":{{"system_prompt_preset":"Concise"}}}}"#).unwrap();
        let result =
            maybe_import_legacy_system_prompt_preset(&store, &state_path).expect("import succeeds");
        assert_eq!(result, "concise");
        let row = store.get_daemon_setting(KEY_SYSTEM_PROMPT_PRESET).unwrap();
        assert_eq!(row.as_deref(), Some("concise"));
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn import_legacy_system_prompt_preset_imports_caveman_alias() {
        let tmp = tempdir().unwrap();
        let store = open_store(tmp.path());
        let state_path = tmp.path().join("state.json");
        std::fs::write(
            &state_path,
            r#"{"settings":{"system_prompt_preset":"Caveman"}}"#,
        )
        .unwrap();
        let result =
            maybe_import_legacy_system_prompt_preset(&store, &state_path).expect("import succeeds");
        assert_eq!(result, "caveman");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn import_legacy_system_prompt_preset_imports_code_only_label_alias() {
        let tmp = tempdir().unwrap();
        let store = open_store(tmp.path());
        let state_path = tmp.path().join("state.json");
        std::fs::write(
            &state_path,
            r#"{"settings":{"system_prompt_preset":"CodeOnly"}}"#,
        )
        .unwrap();
        // "CodeOnly" is the legacy serde-default label — normalized to "code-only".
        let result =
            maybe_import_legacy_system_prompt_preset(&store, &state_path).expect("import succeeds");
        assert_eq!(result, "code-only");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn import_legacy_system_prompt_preset_is_idempotent() {
        let tmp = tempdir().unwrap();
        let store = open_store(tmp.path());
        let state_path = tmp.path().join("state.json");
        std::fs::write(
            &state_path,
            r#"{"settings":{"system_prompt_preset":"Concise"}}"#,
        )
        .unwrap();
        let first =
            maybe_import_legacy_system_prompt_preset(&store, &state_path).expect("first import");
        assert_eq!(first, "concise");

        // Mutate state.json. Second call must NOT re-import — the row exists.
        std::fs::write(
            &state_path,
            r#"{"settings":{"system_prompt_preset":"Caveman"}}"#,
        )
        .unwrap();
        let second =
            maybe_import_legacy_system_prompt_preset(&store, &state_path).expect("second import");
        assert_eq!(
            second, "concise",
            "second import must return existing row, not re-read state.json"
        );
        let row = store.get_daemon_setting(KEY_SYSTEM_PROMPT_PRESET).unwrap();
        assert_eq!(row.as_deref(), Some("concise"));
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn import_legacy_system_prompt_preset_handles_corrupt_state_json() {
        let tmp = tempdir().unwrap();
        let store = open_store(tmp.path());
        let state_path = tmp.path().join("state.json");
        std::fs::write(&state_path, b"not-valid-json{][").unwrap();
        let result = maybe_import_legacy_system_prompt_preset(&store, &state_path)
            .expect("import does not error on corrupt state.json");
        assert_eq!(result, "default");
        let row = store.get_daemon_setting(KEY_SYSTEM_PROMPT_PRESET).unwrap();
        assert_eq!(row.as_deref(), Some("default"));
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn import_legacy_system_prompt_preset_handles_unknown_variant() {
        let tmp = tempdir().unwrap();
        let store = open_store(tmp.path());
        let state_path = tmp.path().join("state.json");
        std::fs::write(
            &state_path,
            r#"{"settings":{"system_prompt_preset":"FutureVariant"}}"#,
        )
        .unwrap();
        let result = maybe_import_legacy_system_prompt_preset(&store, &state_path)
            .expect("import succeeds with unknown variant");
        assert_eq!(result, "default");
    }

    /// #6598 fixtures: a restarted daemon over `store` with `allowlist`.
    fn restarted_with_allowlist(
        store: &Store,
        allowlist: serde_json::Value,
    ) -> std::sync::Arc<crate::config::RuntimeConfig> {
        let runtime = crate::config::RuntimeConfig::from_config(&crate::config::Config::default());
        runtime
            .update_field("launch_model_allowlist", &allowlist)
            .unwrap();
        apply_fresh_install_role_defaults(store, &runtime).unwrap();
        runtime
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn a_fresh_install_defaults_the_helper_roles_to_the_cheapest_allowed_claude_model() {
        let tmp = tempdir().unwrap();
        let store = open_store(tmp.path());
        let runtime = restarted_with_allowlist(&store, serde_json::json!([]));
        assert_eq!(*runtime.title_model_local.read(), "haiku");
        assert_eq!(
            *runtime.title_model_provider.read(),
            SessionProvider::Claude
        );
        assert_eq!(*runtime.prompt_compile_model_local.read(), "haiku");
        assert_eq!(
            *runtime.prompt_compile_model_provider.read(),
            SessionProvider::Claude
        );
        assert_eq!(*runtime.memory_model_fallback.read(), "haiku");
        assert_eq!(
            *runtime.memory_model_fallback_provider.read(),
            SessionProvider::Claude
        );

        // A launch policy that names the haiku model by id gets that id.
        let runtime = restarted_with_allowlist(
            &store,
            serde_json::json!(["gpt-6-sol", "claude-haiku-4-5-20251001"]),
        );
        assert_eq!(
            *runtime.title_model_local.read(),
            "claude-haiku-4-5-20251001"
        );
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn a_fresh_install_whose_host_allows_no_claude_model_leaves_the_roles_unset() {
        let tmp = tempdir().unwrap();
        let store = open_store(tmp.path());
        let runtime = restarted_with_allowlist(&store, serde_json::json!(["gpt-6-sol"]));
        for model in [
            runtime.title_model_local.read().clone(),
            runtime.prompt_compile_model_local.read().clone(),
            runtime.memory_model_fallback.read().clone(),
        ] {
            assert!(
                rsi_common::model_role_defaults::role_model_is_unset(&model),
                "{model:?}"
            );
        }
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn a_saved_role_pick_is_never_changed_by_the_fresh_install_default() {
        let tmp = tempdir().unwrap();
        let store = open_store(tmp.path());
        let saved = crate::config::RuntimeConfig::from_config(&crate::config::Config::default());
        for (field, value) in [
            ("title_model_local", serde_json::json!("qwen3:8b")),
            ("title_model_provider", serde_json::json!("Local")),
            // Memory saved only its provider: that is still a saved pick.
            ("memory_model_fallback_provider", serde_json::json!("Codex")),
        ] {
            saved.update_field(field, &value).unwrap();
            persist_runtime_config_field(&store, &saved, field).unwrap();
        }
        let runtime = crate::config::RuntimeConfig::from_config(&crate::config::Config::default());
        apply_persisted_runtime_config(&store, &runtime).unwrap();
        assert_eq!(*runtime.title_model_local.read(), "qwen3:8b");
        assert_eq!(*runtime.title_model_provider.read(), SessionProvider::Local);
        assert_eq!(
            *runtime.memory_model_fallback_provider.read(),
            SessionProvider::Codex
        );
        // The untouched role still gets the default.
        assert_eq!(*runtime.prompt_compile_model_local.read(), "haiku");
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn human_archive_clears_error_disposition_archive_provenance_8763() {
        use crate::store::error_disposition::{Disposition, WorkEvidence};
        use rsi_common::types::SessionStatus;
        use uuid::Uuid;

        let tmp = tempdir().unwrap();
        let store = open_store(tmp.path());
        let mut s = crate::test_support::test_session(Uuid::new_v4(), tmp.path().to_path_buf());
        s.status = SessionStatus::Failed;
        s.stop_reason = Some("model_unsupported".into());
        s.turn_count = Some(3);
        s.num_turns = Some(3);
        s.max_retries = None;
        s.retry_attempt = None;
        s.updated_at = chrono::DateTime::parse_from_rfc3339("2025-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        store.insert_session(&s).unwrap();
        let now = chrono::DateTime::parse_from_rfc3339("2025-01-03T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let facts = store.error_disposition_facts(s.id, now).unwrap().unwrap();
        assert_eq!(
            store
                .apply_error_disposition(
                    &facts,
                    &WorkEvidence::default(),
                    &|_, _, _, _, _| Err(None),
                    3,
                    15,
                    false,
                    now,
                )
                .unwrap(),
            Disposition::Archive
        );
        assert!(
            store
                .error_disposition_archive_restorable_for_cursor(s.id, 0)
                .unwrap()
                .is_some()
        );
        store.archive_and_resolve_c5_autofile_pending(s.id).unwrap();
        assert!(
            store
                .error_disposition_archive_restorable_for_cursor(s.id, 0)
                .unwrap()
                .is_none()
        );
    }
}
