use super::Store;
use crate::error::Result;
use rsid_store::store::session_model_updates::{
    AppliedSessionModelUpdate, SessionModelUpdateReceipt, SessionModelUpdates,
};
use uuid::Uuid;

#[rsid_store_ext::store_ext(SessionModelUpdatesStore)]
impl Store {
    fn model_updates(&self) -> SessionModelUpdates<'_> {
        SessionModelUpdates { conn: &self.conn }
    }

    pub fn queue_session_model_update(
        &mut self,
        session_id: Uuid,
        expected_model_invocation_id: Uuid,
        new_model: &str,
        new_effort: Option<&str>,
        idempotency_key: &str,
    ) -> Result<SessionModelUpdateReceipt> {
        self.model_updates().queue_session_model_update(
            session_id,
            expected_model_invocation_id,
            new_model,
            new_effort,
            idempotency_key,
        )
    }

    pub fn session_model_switch_options(
        &self,
        session_id: Uuid,
    ) -> Result<rsi_common::rpc::SessionModelSwitchOptions> {
        self.model_updates()
            .session_model_switch_options(session_id)
    }

    pub fn peek_pending_session_model_update(
        &self,
        session_id: Uuid,
        expected_model_invocation_id: Uuid,
    ) -> Result<Option<AppliedSessionModelUpdate>> {
        self.model_updates()
            .peek_pending_session_model_update(session_id, expected_model_invocation_id)
    }

    pub fn pending_continuation_model_update(
        &self,
        session_id: Uuid,
    ) -> Result<Option<AppliedSessionModelUpdate>> {
        self.model_updates().pending_continuation_model_update(
            session_id,
            self.session_model_invocation_id(session_id)?,
        )
    }

    pub fn apply_pending_session_model_update_checked(
        &mut self,
        session_id: Uuid,
        expected_model_invocation_id: Uuid,
        from_sequence: i32,
        check: impl FnOnce(&str) -> Result<()>,
    ) -> Result<Option<AppliedSessionModelUpdate>> {
        self.model_updates()
            .apply_pending_session_model_update_checked(
                session_id,
                expected_model_invocation_id,
                from_sequence,
                check,
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::DaemonError;
    use rsi_common::types::{SessionProvider, SessionStatus};
    use rsid_store::test_support::make_test_session;
    use rusqlite::params;

    fn store_with_running_session() -> (tempfile::TempDir, Store, Uuid, Uuid) {
        store_with_running_provider(SessionProvider::Codex)
    }

    fn store_with_running_provider(
        provider: SessionProvider,
    ) -> (tempfile::TempDir, Store, Uuid, Uuid) {
        let dir = tempfile::tempdir().expect("create temp directory");
        let store = Store::open_test_fixture(&dir.path().join("model-updates.db"))
            .expect("open test store");
        let invocation_id = Uuid::new_v4();
        let mut session = make_test_session();
        session.status = SessionStatus::Running;
        session.model = Some(
            match provider {
                SessionProvider::Antigravity => "gemini-3.6-flash",
                _ => "claude-sonnet-4-5",
            }
            .to_string(),
        );
        session.provider = provider;
        session.project_id = None;
        store.insert_session(&session).expect("insert test session");
        store
            .set_session_model_invocation(session.id, Some(invocation_id))
            .expect("set invocation fence");
        (dir, store, session.id, invocation_id)
    }

    #[test]
    fn queued_update_is_idempotent_and_applies_at_the_next_sequence() {
        let (_dir, mut store, session_id, invocation_id) = store_with_running_session();
        let first = store
            .queue_session_model_update(
                session_id,
                invocation_id,
                "claude-opus-4-1",
                Some("high"),
                "switch-1",
            )
            .expect("queue model update");
        let retry = store
            .queue_session_model_update(
                session_id,
                invocation_id,
                "claude-opus-4-1",
                Some("high"),
                "switch-1",
            )
            .expect("retry model update");

        assert_eq!(first.update_id, retry.update_id);
        assert!(retry.deduplicated);
        assert_eq!(retry.state, "queued");

        let applied = (SessionModelUpdates { conn: &store.conn })
            .apply_pending_session_model_update(session_id, invocation_id, 7)
            .expect("apply queued update")
            .expect("pending update exists");
        assert_eq!(applied.model, "claude-opus-4-1");
        assert_eq!(applied.effort.as_deref(), Some("high"));

        let session = store
            .get_session(session_id)
            .expect("read updated session")
            .expect("session exists");
        assert_eq!(session.model.as_deref(), Some("claude-opus-4-1"));
        assert_eq!(session.effort.as_deref(), Some("high"));
        let segment_count: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM model_segments WHERE session_id = ?1",
                params![session_id.to_string()],
                |row| row.get(0),
            )
            .expect("count model segments");
        assert_eq!(segment_count, 1);
    }

    #[test]
    fn switch_options_report_the_fence_current_tuple_and_queued_switch() {
        let (_dir, mut store, session_id, invocation_id) = store_with_running_session();
        let options = store
            .session_model_switch_options(session_id)
            .expect("switch options");
        assert!(options.switchable, "{:?}", options.unavailable_reason);
        assert!(options.keeps_context);
        assert_eq!(options.provider, SessionProvider::Codex);
        assert_eq!(options.model.as_deref(), Some("claude-sonnet-4-5"));
        assert_eq!(options.model_invocation_id, Some(invocation_id));
        assert_eq!(options.pending, None);

        store
            .queue_session_model_update(
                session_id,
                invocation_id,
                "claude-opus-4-1",
                Some("high"),
                "switch-options",
            )
            .expect("queue model update");
        let options = store
            .session_model_switch_options(session_id)
            .expect("switch options after queue");
        assert_eq!(
            options.pending,
            Some(rsi_common::rpc::PendingSessionModelUpdate {
                model: "claude-opus-4-1".into(),
                effort: Some("high".into()),
            })
        );
    }

    #[test]
    fn switch_options_are_unavailable_without_a_fence_or_for_unsupported_providers() {
        let (_dir, store, session_id, _invocation_id) = store_with_running_session();
        store
            .set_session_model_invocation(session_id, None)
            .expect("clear invocation fence");
        let options = store
            .session_model_switch_options(session_id)
            .expect("switch options");
        assert!(!options.switchable);
        assert!(!options.keeps_context);
        assert!(options.unavailable_reason.is_some());

        let (_dir, store, session_id, _invocation_id) =
            store_with_running_provider(SessionProvider::Local);
        let options = store
            .session_model_switch_options(session_id)
            .expect("local switch options");
        assert!(!options.switchable);
        assert!(
            options
                .unavailable_reason
                .as_deref()
                .is_some_and(|reason| reason.contains("not supported"))
        );
    }

    #[test]
    fn peek_reports_the_pending_model_and_a_refused_check_commits_nothing() {
        let (_dir, mut store, session_id, invocation_id) = store_with_running_session();
        assert!(
            store
                .peek_pending_session_model_update(session_id, invocation_id)
                .expect("peek with nothing queued")
                .is_none()
        );
        store
            .queue_session_model_update(
                session_id,
                invocation_id,
                "claude-opus-4-1",
                None,
                "switch-peek",
            )
            .expect("queue model update");
        let peeked = store
            .peek_pending_session_model_update(session_id, invocation_id)
            .expect("peek queued update")
            .expect("a queued update applies at this invocation");
        assert_eq!(peeked.model, "claude-opus-4-1");
        // A different invocation fence is stale: apply would not take it.
        assert!(
            store
                .peek_pending_session_model_update(session_id, Uuid::new_v4())
                .expect("peek stale update")
                .is_none()
        );

        let refused = store.apply_pending_session_model_update_checked(
            session_id,
            invocation_id,
            3,
            |model| Err(DaemonError::PolicyDenied(format!("refused {model}"))),
        );
        assert!(matches!(refused, Err(DaemonError::PolicyDenied(_))));
        let session = store
            .get_session(session_id)
            .expect("read session")
            .expect("session exists");
        assert_eq!(session.model.as_deref(), Some("claude-sonnet-4-5"));
        let queued: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM session_model_updates
                  WHERE session_id = ?1 AND state = 'queued'",
                params![session_id.to_string()],
                |row| row.get(0),
            )
            .expect("count queued updates");
        assert_eq!(queued, 1, "the refused switch stays queued");
        let segments: i64 = store
            .conn
            .query_row(
                "SELECT count(*) FROM model_segments WHERE session_id = ?1",
                params![session_id.to_string()],
                |row| row.get(0),
            )
            .expect("count model segments");
        assert_eq!(segments, 0, "the refused switch opens no model segment");
    }

    #[test]
    fn antigravity_model_switch_accepts_supported_effort_and_applies_it() {
        let (_dir, mut store, session_id, invocation_id) =
            store_with_running_provider(SessionProvider::Antigravity);

        let rejected = store.queue_session_model_update(
            session_id,
            invocation_id,
            "gemini-3.6-flash",
            Some("ultra"),
            "antigravity-effort-rejected",
        );
        assert!(matches!(rejected, Err(DaemonError::InvalidParam(_))));

        let accepted = store
            .queue_session_model_update(
                session_id,
                invocation_id,
                "gemini-3.6-pro",
                Some("high"),
                "antigravity-model-effort",
            )
            .expect("model and effort update is supported by Antigravity");
        assert_eq!(accepted.state, "queued");
        let applied = (SessionModelUpdates { conn: &store.conn })
            .apply_pending_session_model_update(session_id, invocation_id, 2)
            .expect("apply queued Antigravity update")
            .expect("pending update exists");
        assert_eq!(applied.model, "gemini-3.6-pro");
        assert_eq!(applied.effort.as_deref(), Some("high"));
        let session = store
            .get_session(session_id)
            .expect("read updated Antigravity session")
            .expect("session exists");
        assert_eq!(session.model.as_deref(), Some("gemini-3.6-pro"));
        assert_eq!(session.effort.as_deref(), Some("high"));
    }

    #[test]
    fn stale_invocation_marks_the_pending_update_stale_without_applying_it() {
        let (_dir, mut store, session_id, invocation_id) = store_with_running_session();
        let receipt = store
            .queue_session_model_update(
                session_id,
                invocation_id,
                "claude-opus-4-1",
                Some("high"),
                "switch-stale",
            )
            .expect("queue model update");
        let later_invocation = Uuid::new_v4();
        store
            .set_session_model_invocation(session_id, Some(later_invocation))
            .expect("advance invocation fence");

        assert!(
            (SessionModelUpdates { conn: &store.conn })
                .apply_pending_session_model_update(session_id, later_invocation, 3)
                .expect("stale update is settled")
                .is_none()
        );
        let state: String = store
            .conn
            .query_row(
                "SELECT state FROM session_model_updates WHERE id = ?1",
                params![receipt.update_id.to_string()],
                |row| row.get(0),
            )
            .expect("read stale state");
        assert_eq!(state, "stale");
        let session = store
            .get_session(session_id)
            .expect("read unchanged session")
            .expect("session exists");
        assert_eq!(session.model.as_deref(), Some("claude-sonnet-4-5"));
    }
}
