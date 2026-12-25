use rsi_common::docreg_commands::{AutoResumeLaunch, resume_handoff_queries};
use rsi_common::types::SessionStatus;
use uuid::Uuid;

use crate::error::{DaemonError, Result};
use crate::store::Store;

pub const SOURCE_NOT_FOUND: &str = "auto_resume_source_not_found";
pub const SOURCE_NOT_COMPLETED: &str = "auto_resume_source_not_completed";
pub const COMMAND_ABSENT: &str = "auto_resume_command_absent";

const SESSION_NAMESPACE: Uuid = Uuid::from_u128(0x7738_a7e5_0000_4000_8000_0000_0000_7738);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoResumeAdmission {
    Replay(Uuid),
    Launch(Uuid),
}

pub fn auto_resume_session_id(claim: AutoResumeLaunch) -> Uuid {
    let key = format!(
        "auto-resume:{}:{}",
        claim.source_session_id, claim.command_ordinal
    );
    Uuid::new_v5(&SESSION_NAMESPACE, key.as_bytes())
}

pub fn admit(store: &Store, claim: AutoResumeLaunch, query: &str) -> Result<AutoResumeAdmission> {
    let session_id = auto_resume_session_id(claim);
    if store.get_session(session_id)?.is_some() {
        return Ok(AutoResumeAdmission::Replay(session_id));
    }
    let source = store
        .get_session(claim.source_session_id)?
        .ok_or_else(|| DaemonError::InvalidParam(SOURCE_NOT_FOUND.into()))?;
    if source.status != SessionStatus::Completed {
        return Err(DaemonError::InvalidParam(SOURCE_NOT_COMPLETED.into()));
    }
    let queries = resume_handoff_queries(&store.load_events(claim.source_session_id)?);
    match usize::try_from(claim.command_ordinal)
        .ok()
        .and_then(|ordinal| queries.get(ordinal))
    {
        Some(stored) if stored == query => Ok(AutoResumeAdmission::Launch(session_id)),
        _ => Err(DaemonError::InvalidParam(COMMAND_ABSENT.into())),
    }
}

pub async fn serialize_launches() -> tokio::sync::MutexGuard<'static, ()> {
    static LAUNCHES: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    LAUNCHES.lock().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsi_common::types::{ConversationEvent, EventType, Role};
    use rsid_store::test_support::test_session;

    fn wrapped(command: &str) -> String {
        format!("{}{command}{}", "<docregblock>", "</docregblock>")
    }

    fn event(source: Uuid, sequence: i32, role: Role, content: String) -> ConversationEvent {
        ConversationEvent {
            id: 0,
            session_id: source,
            sequence,
            event_type: EventType::Message,
            role: Some(role),
            created_at: chrono::Utc::now(),
            content,
            tool_name: None,
            tool_input: None,
            offload_id: None,
            tool_use_id: None,
            metadata: None,
        }
    }

    fn completed_source(store: &Store) -> Uuid {
        let source = Uuid::new_v4();
        let mut row = test_session(source, "/tmp/issue-7738".into());
        row.status = SessionStatus::Completed;
        store.insert_session(&row).unwrap();
        let first = format!("done\n{}", wrapped("/resume_handoff @a.md"));
        store
            .insert_event(&event(source, 1, Role::Assistant, first))
            .unwrap();
        store
            .insert_event(&event(
                source,
                2,
                Role::User,
                wrapped("/resume_handoff @user.md"),
            ))
            .unwrap();
        store
            .insert_event(&event(
                source,
                3,
                Role::Assistant,
                wrapped("/resume_handoff @b.md"),
            ))
            .unwrap();
        source
    }

    fn claim(source: Uuid, command_ordinal: u32) -> AutoResumeLaunch {
        AutoResumeLaunch {
            source_session_id: source,
            command_ordinal,
        }
    }

    fn refusal(result: Result<AutoResumeAdmission>) -> String {
        match result {
            Err(DaemonError::InvalidParam(code)) => code,
            other => panic!("expected an InvalidParam refusal, got {other:?}"),
        }
    }

    #[test]
    fn admits_each_stored_assistant_command_under_its_own_session_id() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_test_fixture(&dir.path().join("seed.db")).unwrap();
        let source = completed_source(&store);
        assert_eq!(
            admit(&store, claim(source, 0), "resume handoff @a.md").unwrap(),
            AutoResumeAdmission::Launch(auto_resume_session_id(claim(source, 0)))
        );
        assert_eq!(
            admit(&store, claim(source, 1), "resume handoff @b.md").unwrap(),
            AutoResumeAdmission::Launch(auto_resume_session_id(claim(source, 1)))
        );
        assert_ne!(
            auto_resume_session_id(claim(source, 0)),
            auto_resume_session_id(claim(source, 1))
        );
        assert_eq!(
            auto_resume_session_id(claim(source, 0)),
            auto_resume_session_id(claim(source, 0))
        );
    }

    #[test]
    fn refuses_a_command_the_source_did_not_emit_as_a_line_anchored_assistant_message() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_test_fixture(&dir.path().join("seed.db")).unwrap();
        let source = completed_source(&store);
        for (ordinal, query) in [
            (0, "resume handoff @user.md"),
            (0, "resume handoff @b.md"),
            (2, "resume handoff @a.md"),
            (u32::MAX, "resume handoff @a.md"),
        ] {
            assert_eq!(
                refusal(admit(&store, claim(source, ordinal), query)),
                COMMAND_ABSENT,
                "{ordinal} {query}"
            );
        }
        assert_eq!(
            refusal(admit(
                &store,
                claim(Uuid::new_v4(), 0),
                "resume handoff @a.md"
            )),
            SOURCE_NOT_FOUND
        );
    }

    #[test]
    fn refuses_a_source_that_is_not_completed_and_replays_a_launched_session() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_test_fixture(&dir.path().join("seed.db")).unwrap();
        let source = completed_source(&store);
        store
            .update_session_status(source, SessionStatus::Running)
            .unwrap();
        assert_eq!(
            refusal(admit(&store, claim(source, 0), "resume handoff @a.md")),
            SOURCE_NOT_COMPLETED
        );
        let launched = auto_resume_session_id(claim(source, 0));
        store
            .insert_session(&test_session(launched, "/tmp/issue-7738".into()))
            .unwrap();
        assert_eq!(
            admit(&store, claim(source, 0), "resume handoff @a.md").unwrap(),
            AutoResumeAdmission::Replay(launched)
        );
    }
}
