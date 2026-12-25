//! Durable operator requests to change a session's model and effort at its
//! next provider turn boundary.

use chrono::{SecondsFormat, Utc};
use rsi_common::types::{SessionKind, SessionProvider, SessionStatus};
use rsid_core::error::{DaemonError, Result};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::Serialize;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize)]
pub struct SessionModelUpdateReceipt {
    pub update_id: Uuid,
    pub session_id: Uuid,
    pub expected_model_invocation_id: Uuid,
    pub new_model: String,
    pub new_effort: Option<String>,
    pub state: String,
    pub created_at: String,
    pub applied_at: Option<String>,
    pub deduplicated: bool,
}

#[derive(Debug, Clone)]
pub struct AppliedSessionModelUpdate {
    pub model: String,
    pub effort: Option<String>,
}

fn validate_target(provider: SessionProvider, model: &str, effort: Option<&str>) -> Result<()> {
    if model.trim().is_empty() || model.len() > 256 || model.chars().any(char::is_control) {
        return Err(DaemonError::InvalidParam(
            "model must be a non-empty provider model identifier".into(),
        ));
    }

    let Some(allowed) = rsi_common::model_utils::session_switch_effort_levels(provider) else {
        return Err(DaemonError::InvalidParam(
            "model/effort switching is not supported for this provider".into(),
        ));
    };
    let supported = effort.is_none_or(|value| {
        allowed.contains(&value)
            && rsi_common::model_utils::known_effort_ladder(model)
                .is_none_or(|ladder| ladder.contains(&value))
    });
    if !supported {
        return Err(DaemonError::InvalidParam(format!(
            "effort is not supported by {provider:?} model '{model}'"
        )));
    }
    Ok(())
}

/// Providers whose next turn can run with a different model/effort while the
/// provider keeps its own conversation (research matrix, Issue #681).
fn provider_supports_model_switch(provider: SessionProvider) -> bool {
    rsi_common::model_utils::session_switch_effort_levels(provider).is_some()
}

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true)
}

fn receipt_from_row(
    row: &rusqlite::Row<'_>,
    deduplicated: bool,
) -> rusqlite::Result<SessionModelUpdateReceipt> {
    let update_id = row.get::<_, String>(0)?;
    let session_id = row.get::<_, String>(1)?;
    let expected_model_invocation_id = row.get::<_, String>(2)?;
    Ok(SessionModelUpdateReceipt {
        update_id: Uuid::parse_str(&update_id).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                0,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?,
        session_id: Uuid::parse_str(&session_id).map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(
                1,
                rusqlite::types::Type::Text,
                Box::new(error),
            )
        })?,
        expected_model_invocation_id: Uuid::parse_str(&expected_model_invocation_id).map_err(
            |error| {
                rusqlite::Error::FromSqlConversionFailure(
                    2,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            },
        )?,
        new_model: row.get(3)?,
        new_effort: row.get(4)?,
        state: row.get(5)?,
        created_at: row.get(6)?,
        applied_at: row.get(7)?,
        deduplicated,
    })
}

const RECEIPT_SELECT: &str = "SELECT id, session_id, expected_model_invocation_id,
    new_model, new_effort, state, created_at, applied_at
    FROM session_model_updates";

pub struct SessionModelUpdates<'conn> {
    pub conn: &'conn Connection,
}

impl SessionModelUpdates<'_> {
    /// Durably queue one model/effort tuple for the next turn. Retries with the
    /// same key and identical content return their original receipt.
    pub fn queue_session_model_update(
        &self,
        session_id: Uuid,
        expected_model_invocation_id: Uuid,
        new_model: &str,
        new_effort: Option<&str>,
        idempotency_key: &str,
    ) -> Result<SessionModelUpdateReceipt> {
        let model = new_model.trim();
        let idempotency_key = idempotency_key.trim();
        if idempotency_key.is_empty() || idempotency_key.len() > 128 {
            return Err(DaemonError::InvalidParam(
                "idempotency_key must contain 1 to 128 bytes".into(),
            ));
        }

        let tx = rusqlite::Transaction::new_unchecked(self.conn, TransactionBehavior::Immediate)?;

        let existing = tx
            .query_row(
                &format!("{RECEIPT_SELECT} WHERE session_id = ?1 AND idempotency_key = ?2"),
                params![session_id.to_string(), idempotency_key],
                |row| receipt_from_row(row, true),
            )
            .optional()?;
        if let Some(receipt) = existing {
            if receipt.expected_model_invocation_id != expected_model_invocation_id
                || receipt.new_model != model
                || receipt.new_effort.as_deref() != new_effort
            {
                return Err(DaemonError::InvalidParam(
                    "idempotency_key was reused with different model update content".into(),
                ));
            }
            tx.commit()?;
            return Ok(receipt);
        }

        let (provider, kind, status, current_model, current_effort, invocation): (
            String,
            String,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
        ) = tx
            .query_row(
                "SELECT provider, session_kind, status, model, effort, model_invocation_id
                   FROM sessions WHERE id = ?1",
                params![session_id.to_string()],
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
            .optional()?
            .ok_or(DaemonError::SessionNotFound(session_id))?;
        let provider = serde_json::from_str::<SessionProvider>(&serde_json::to_string(&provider)?)
            .map_err(|error| DaemonError::Store(format!("invalid stored provider: {error}")))?;
        let kind = serde_json::from_str::<SessionKind>(&serde_json::to_string(&kind)?)
            .map_err(|error| DaemonError::Store(format!("invalid stored session kind: {error}")))?;
        let status = serde_json::from_str::<SessionStatus>(&serde_json::to_string(&status)?)
            .map_err(|error| {
                DaemonError::Store(format!("invalid stored session status: {error}"))
            })?;
        if !rsi_common::is_leaf_kind(kind) {
            return Err(DaemonError::InvalidParam(
                "model/effort switching requires a spawnable leaf session".into(),
            ));
        }
        if !matches!(
            status,
            SessionStatus::Running
                | SessionStatus::Completed
                | SessionStatus::Interrupted
                | SessionStatus::Failed
        ) {
            return Err(DaemonError::InvalidParam(
                "model/effort switching requires a running or terminal session".into(),
            ));
        }
        let invocation = invocation
            .and_then(|raw| Uuid::parse_str(&raw).ok())
            .ok_or_else(|| {
                DaemonError::InvalidParam(
                    "session has no model invocation to fence this update".into(),
                )
            })?;
        if invocation != expected_model_invocation_id {
            return Err(DaemonError::InvalidParam(
                "session model invocation changed; refresh and retry".into(),
            ));
        }
        validate_target(provider, model, new_effort)?;

        let created_at = now();
        let update_id = Uuid::new_v4();
        let same_tuple =
            current_model.as_deref() == Some(model) && current_effort.as_deref() == new_effort;
        let state = if same_tuple { "applied" } else { "queued" };
        let applied_at = same_tuple.then_some(created_at.as_str());

        // A newer operator choice explicitly supersedes an older pending one;
        // historical receipts remain durable for exact retry and diagnosis.
        tx.execute(
            "UPDATE session_model_updates
                SET state = 'superseded', updated_at = ?1
              WHERE session_id = ?2 AND state = 'queued'",
            params![created_at, session_id.to_string()],
        )?;
        tx.execute(
            "INSERT INTO session_model_updates
                (id, session_id, idempotency_key, expected_model_invocation_id,
                 new_model, new_effort, state, created_at, updated_at, applied_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8, ?9)",
            params![
                update_id.to_string(),
                session_id.to_string(),
                idempotency_key,
                expected_model_invocation_id.to_string(),
                model,
                new_effort,
                state,
                created_at,
                applied_at,
            ],
        )?;
        let receipt = tx.query_row(
            &format!("{RECEIPT_SELECT} WHERE id = ?1"),
            params![update_id.to_string()],
            |row| receipt_from_row(row, false),
        )?;
        tx.commit()?;
        Ok(receipt)
    }

    /// What the session-detail picker needs to offer a model/effort switch
    /// for `session_id`: the current tuple, the invocation fence, whether a
    /// switch is possible and the queued tuple, if any. The operator
    /// allowlist is runtime configuration, so the caller fills
    /// `model_allowlist`.
    pub fn session_model_switch_options(
        &self,
        session_id: Uuid,
    ) -> Result<rsi_common::rpc::SessionModelSwitchOptions> {
        let (provider, kind, status, model, effort, invocation): (
            String,
            String,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
        ) = self
            .conn
            .query_row(
                "SELECT provider, session_kind, status, model, effort, model_invocation_id
                   FROM sessions WHERE id = ?1",
                params![session_id.to_string()],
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
            .optional()?
            .ok_or(DaemonError::SessionNotFound(session_id))?;
        let provider = serde_json::from_str::<SessionProvider>(&serde_json::to_string(&provider)?)
            .map_err(|error| DaemonError::Store(format!("invalid stored provider: {error}")))?;
        let kind = serde_json::from_str::<SessionKind>(&serde_json::to_string(&kind)?)
            .map_err(|error| DaemonError::Store(format!("invalid stored session kind: {error}")))?;
        let status = serde_json::from_str::<SessionStatus>(&serde_json::to_string(&status)?)
            .map_err(|error| {
                DaemonError::Store(format!("invalid stored session status: {error}"))
            })?;
        let invocation = invocation.and_then(|raw| Uuid::parse_str(&raw).ok());
        let pending = self
            .conn
            .query_row(
                "SELECT new_model, new_effort FROM session_model_updates
                  WHERE session_id = ?1 AND state = 'queued'",
                params![session_id.to_string()],
                |row| {
                    Ok(rsi_common::rpc::PendingSessionModelUpdate {
                        model: row.get(0)?,
                        effort: row.get(1)?,
                    })
                },
            )
            .optional()?;

        let unavailable_reason = if !rsi_common::is_leaf_kind(kind) {
            Some("model/effort switching requires a spawnable leaf session".to_string())
        } else if !provider_supports_model_switch(provider) {
            Some(format!(
                "model/effort switching is not supported for {provider:?} sessions"
            ))
        } else if !matches!(
            status,
            SessionStatus::Running
                | SessionStatus::Completed
                | SessionStatus::Interrupted
                | SessionStatus::Failed
        ) {
            Some("model/effort switching requires a running or terminal session".to_string())
        } else if invocation.is_none() {
            Some("the session has no model invocation to fence a switch yet".to_string())
        } else {
            None
        };
        let keeps_context = unavailable_reason.is_none();
        let context_note = if keeps_context {
            "Keeps the conversation; applies from the next turn".to_string()
        } else {
            "Unavailable for this session".to_string()
        };
        Ok(rsi_common::rpc::SessionModelSwitchOptions {
            session_id,
            provider,
            model,
            effort,
            model_invocation_id: invocation,
            switchable: unavailable_reason.is_none(),
            unavailable_reason,
            keeps_context,
            context_note,
            model_allowlist: Vec::new(),
            pending,
        })
    }

    /// Apply the pending tuple atomically with the model-segment boundary.
    /// A changed invocation marks the request stale and leaves session metadata
    /// untouched.
    #[cfg(any(test, feature = "test-seam"))]
    pub fn apply_pending_session_model_update(
        &self,
        session_id: Uuid,
        expected_model_invocation_id: Uuid,
        from_sequence: i32,
    ) -> Result<Option<AppliedSessionModelUpdate>> {
        self.apply_pending_session_model_update_checked(
            session_id,
            expected_model_invocation_id,
            from_sequence,
            |_| Ok(()),
        )
    }

    /// The tuple [`Self::apply_pending_session_model_update`] would apply for
    /// `expected_model_invocation_id`, without changing anything: `None` when
    /// nothing is queued or the queued request is stale (it would be marked
    /// stale, not applied). Lets a launch vet the model it is about to run
    /// before it commits the switch (#692).
    pub fn peek_pending_session_model_update(
        &self,
        session_id: Uuid,
        expected_model_invocation_id: Uuid,
    ) -> Result<Option<AppliedSessionModelUpdate>> {
        let pending: Option<(String, String, Option<String>, Option<String>)> = self
            .conn
            .query_row(
                "SELECT u.expected_model_invocation_id, u.new_model, u.new_effort,
                        s.model_invocation_id
                   FROM session_model_updates u
                   JOIN sessions s ON s.id = u.session_id
                  WHERE u.session_id = ?1 AND u.state = 'queued'",
                params![session_id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        let expected = expected_model_invocation_id.to_string();
        Ok(
            pending.and_then(|(queued_invocation, model, effort, current_invocation)| {
                (queued_invocation == expected && current_invocation.as_deref() == Some(&expected))
                    .then_some(AppliedSessionModelUpdate { model, effort })
            }),
        )
    }

    // #8824: the switch the next continuation applies; the wake preflight and the tier send check both read it here.
    pub fn pending_continuation_model_update(
        &self,
        session_id: Uuid,
        current_invocation: Option<Uuid>,
    ) -> Result<Option<AppliedSessionModelUpdate>> {
        match current_invocation {
            Some(invocation_id) => {
                self.peek_pending_session_model_update(session_id, invocation_id)
            }
            None => Ok(None),
        }
    }

    /// [`Self::apply_pending_session_model_update`] with a `check` run on the
    /// pending model after it is known to apply and before any row changes. A
    /// refusal from `check` rolls back and leaves the session model, the model
    /// segments and the queued request untouched.
    pub fn apply_pending_session_model_update_checked(
        &self,
        session_id: Uuid,
        expected_model_invocation_id: Uuid,
        from_sequence: i32,
        check: impl FnOnce(&str) -> Result<()>,
    ) -> Result<Option<AppliedSessionModelUpdate>> {
        let tx = rusqlite::Transaction::new_unchecked(self.conn, TransactionBehavior::Immediate)?;
        let pending: Option<(String, String, String, Option<String>)> = tx
            .query_row(
                "SELECT id, expected_model_invocation_id, new_model, new_effort
                   FROM session_model_updates
                  WHERE session_id = ?1 AND state = 'queued'",
                params![session_id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        let Some((update_id, queued_invocation, new_model, new_effort)) = pending else {
            tx.commit()?;
            return Ok(None);
        };

        let current_invocation: Option<String> = tx.query_row(
            "SELECT model_invocation_id FROM sessions WHERE id = ?1",
            params![session_id.to_string()],
            |row| row.get(0),
        )?;
        let current_invocation = current_invocation
            .and_then(|raw| Uuid::parse_str(&raw).ok())
            .ok_or_else(|| DaemonError::Store("session model invocation is malformed".into()))?;
        if current_invocation != expected_model_invocation_id
            || queued_invocation != expected_model_invocation_id.to_string()
        {
            tx.execute(
                "UPDATE session_model_updates
                    SET state = 'stale', updated_at = ?1
                  WHERE id = ?2 AND state = 'queued'",
                params![now(), update_id],
            )?;
            tx.commit()?;
            return Ok(None);
        }

        check(&new_model)?;
        let current_model: Option<String> = tx.query_row(
            "SELECT model FROM sessions WHERE id = ?1",
            params![session_id.to_string()],
            |row| row.get(0),
        )?;
        let applied_at = now();
        tx.execute(
            "UPDATE sessions SET model = ?1, effort = ?2, updated_at = ?3
              WHERE id = ?4 AND model_invocation_id = ?5",
            params![
                new_model,
                new_effort,
                applied_at,
                session_id.to_string(),
                expected_model_invocation_id.to_string(),
            ],
        )?;
        if current_model.as_deref() != Some(new_model.as_str()) {
            tx.execute(
                "UPDATE model_segments
                    SET to_sequence = ?1
                  WHERE session_id = ?2 AND to_sequence IS NULL",
                params![from_sequence.saturating_sub(1), session_id.to_string()],
            )?;
            tx.execute(
                "INSERT INTO model_segments
                    (session_id, model_id, from_sequence, to_sequence, created_at)
                 VALUES (?1, ?2, ?3, NULL, ?4)",
                params![session_id.to_string(), new_model, from_sequence, applied_at],
            )?;
        }
        tx.execute(
            "UPDATE session_model_updates
                SET state = 'applied', updated_at = ?1, applied_at = ?1
              WHERE id = ?2 AND state = 'queued'",
            params![applied_at, update_id],
        )?;
        tx.commit()?;
        Ok(Some(AppliedSessionModelUpdate {
            model: new_model,
            effort: new_effort,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_validation_respects_provider_effort_ladders() {
        assert!(validate_target(SessionProvider::Antigravity, "gemini-3.6-flash", None).is_ok());
        for effort in ["low", "medium", "high"] {
            assert!(
                validate_target(
                    SessionProvider::Antigravity,
                    "gemini-3.6-flash",
                    Some(effort)
                )
                .is_ok()
            );
        }
        assert!(
            validate_target(
                SessionProvider::Antigravity,
                "gemini-3.6-flash",
                Some("ultra")
            )
            .is_err()
        );
        assert!(
            validate_target(SessionProvider::Claude, "claude-opus-4-1", Some("ultra")).is_err()
        );
    }
}
