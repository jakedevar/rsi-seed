//! The manager notice a closed operator to-do causes (#5687).
//!
//! A project's PM often waits on something only the operator can do (a main
//! push grant, a credential, a decision) and the operator reasonably expects
//! that finishing it wakes whoever needs it. Closing the to-do records one
//! project-wide notice for the project the item concerns: its scope when that
//! is `project:<id>`, otherwise the project the operator bound it to. The
//! notice is addressed to the project's manager seat, not a session, so it
//! reaches the current PM across rotations and needs no `todo_closed` wake the
//! waiting seat armed itself. The subject is the item and the version is its
//! close time, so a replayed close never notifies twice and a reopened copy
//! (a new item) notifies on its own close.

use super::Store;
use crate::error::Result;
use rsi_common::manager_tier_routing::ManagerNodeRefV1;
use rsi_common::operator_todos::{
    OperatorTodoCloseRequestV1, OperatorTodoStatusV1, OperatorTodoV1,
};
use rusqlite::{OptionalExtension, params};
use serde_json::json;
use uuid::Uuid;

/// Subject prefix of the notice; the item id follows.
pub const OPERATOR_TODO_CLOSED_SUBJECT_PREFIX: &str = "operator_todo_closed:";
/// `record_kind` of the notice state.
const OPERATOR_TODO_CLOSED_KIND: &str = "operator_todo_closed";

impl Store {
    /// `OperatorTodoClose` and its PM notice in one transaction (#5985): a notice
    /// write that fails rolls the close back, so a closed item always has its
    /// notice. `grants_for` names the main-push grants behind the item. Returns
    /// the notice job to wake.
    ///
    /// # Errors
    /// The close's refusals or a store failure.
    pub fn operator_todo_close_notifying(
        &self,
        request: &OperatorTodoCloseRequestV1,
        grants_for: &dyn Fn(&OperatorTodoV1) -> Vec<String>,
    ) -> Result<(OperatorTodoV1, Option<Uuid>)> {
        let queued = std::cell::Cell::new(None);
        let notify = |todo: &OperatorTodoV1| {
            queued.set(self.record_operator_todo_closed_notice(todo, &grants_for(todo))?);
            Ok(())
        };
        let todo = self.operator_todo_operator_close(request, Some(&notify))?;
        Ok((todo, queued.get()))
    }

    /// The project whose PM an item concerns: the project scope, else the
    /// project the item names, else the project of the Issue it links
    /// (`issue:#N`, #5985). An operator or portfolio item bound to no project
    /// has no project PM to notify.
    fn operator_todo_project(&self, todo: &OperatorTodoV1) -> Result<Option<Uuid>> {
        if let Some(ManagerNodeRefV1::Project { project_id }) =
            ManagerNodeRefV1::parse_ref_text(&todo.scope)
        {
            return Ok(Some(project_id));
        }
        // No number binds NULL, which matches no Issue.
        let number = todo
            .link
            .as_deref()
            .and_then(|link| link.strip_prefix("issue:#")?.parse::<i64>().ok());
        let linked: Option<String> = self
            .conn
            .query_row(
                "SELECT project_id FROM issues WHERE display_number=?1",
                [number],
                |row| row.get(0),
            )
            .optional()?;
        Ok(todo
            .project_id
            .or(linked.and_then(|project| Uuid::parse_str(&project).ok())))
    }

    /// Record the notice for one closed item. Returns the notice job to wake,
    /// or `None` when the item is open, concerns no project, the project has
    /// no live manager seat, the closer is that seat itself, or the close was
    /// already announced.
    ///
    /// # Errors
    /// `grant_shas` are the main-push grants that back the item (#5985), so the
    /// PM learns the exact SHA even when the close note does not carry it.
    ///
    /// # Errors
    /// A store failure.
    pub fn record_operator_todo_closed_notice(
        &self,
        todo: &OperatorTodoV1,
        grant_shas: &[String],
    ) -> Result<Option<Uuid>> {
        let Some(closed_at) = todo.closed_at else {
            return Ok(None);
        };
        if todo.status == OperatorTodoStatusV1::Open {
            return Ok(None);
        }
        let Some(project_id) = self.operator_todo_project(todo)? else {
            return Ok(None);
        };
        let Some(config) = self.get_harness_manager_notice_config(project_id)? else {
            return Ok(None);
        };
        let Some(current) = config.current_session_id else {
            return Ok(None);
        };
        if config.is_revoked()
            || self
                .get_harness_manager_policy(project_id)?
                .is_none_or(|policy| policy.revoked)
        {
            return Ok(None);
        }
        // The seat that closed it knows.
        if todo.closed_by.as_deref() == Some(format!("session:{current}").as_str()) {
            return Ok(None);
        }
        let (job_id, _, _) = self.manager_action_watch_identity(&config);
        let subject = format!("{OPERATOR_TODO_CLOSED_SUBJECT_PREFIX}{}", todo.id);
        let version = closed_at.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
        let exists: bool = self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM harness_manager_notices
             WHERE job_id=?1 AND kind='ledger_change' AND subject_id=?2 AND subject_version=?3)",
            params![job_id.to_string(), subject, version],
            |row| row.get(0),
        )?;
        if exists {
            return Ok(None);
        }
        self.ensure_manager_action_watch(&config, &version)?;
        let closer = todo.closed_by.as_deref().unwrap_or("unknown");
        let evidence = todo
            .evidence
            .as_deref()
            .map(|e| format!(" Evidence: {e}"))
            .unwrap_or_default();
        let grants = if grant_shas.is_empty() {
            String::new()
        } else {
            format!(" Main-push grant SHA: {}.", grant_shas.join(", "))
        };
        let detail = format!(
            "Operator to-do {} \"{}\" ({}) was closed as {} by {closer} at {version}. If you \
             were waiting on it, continue now; no other notice is coming.{evidence}{grants}",
            todo.id,
            todo.title,
            todo.todo_key,
            todo.status.as_str(),
        );
        let state = json!({
            "record_kind": OPERATOR_TODO_CLOSED_KIND,
            "todo_id": todo.id,
            "todo_key": todo.todo_key,
            "title": todo.title,
            "link": todo.link,
            "status": todo.status.as_str(),
            "closed_by": closer,
            "evidence": todo.evidence,
            "main_push_grant_shas": grant_shas,
            "detail": detail,
        });
        let recorded_at = super::harness_manager_v2::now();
        self.insert_ledger_notice(&config, job_id, &subject, &version, &state, &recorded_at)?;
        self.refresh_manager_notice_job(job_id)?;
        Ok(Some(job_id))
    }
}
