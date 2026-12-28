//! #9520 outcomes 2 and 3: the snapshot lists and the conversation reads,
//! straight from the seed's database through the store's own accessors.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use rsi_common::rpc::{
    ConversationBatchEntry, ConversationBatchResponse, GetConversationsSinceParams,
};
use rsi_common::types::ConversationEvent;
use rsid_core::error::{DaemonError, Result};
use serde_json::Value;
use uuid::Uuid;

use crate::daemon::Daemon;

fn invalid(error: impl std::fmt::Display) -> DaemonError {
    DaemonError::InvalidParam(format!("Invalid params: {error}"))
}

#[derive(serde::Deserialize, Default)]
struct ListSessionsParams {
    #[serde(default)]
    project_id: Option<Uuid>,
}

#[derive(serde::Deserialize)]
struct SessionParams {
    session_id: Uuid,
}

#[derive(serde::Deserialize)]
struct ConversationParams {
    session_id: Uuid,
    #[serde(default)]
    since_sequence: Option<i32>,
}

fn project_session(
    d: &Daemon,
    db: &rsid_store::store::Store,
    mut s: rsi_common::types::Session,
) -> Result<Value> {
    let profile = crate::launch::read_session_profile(&db.conn, s.id, s.provider)?;
    let id = if crate::recovery::preserved(d, s.id).is_some() {
        s.pending_question = None;
        None
    } else {
        db.pending_question_publication_id_for_read(&mut s)?
    };
    let mut v = serde_json::to_value(s)?;
    if let Value::Object(ref mut m) = v {
        m.insert(
            "pending_question_publication_id".into(),
            serde_json::to_value(id)?,
        );
        m.insert("profile".into(), serde_json::to_value(profile)?);
    }
    Ok(v)
}

/// `ListSessions` -> `Vec<Session>` (client.rs:1155). Real: every session of
/// the seed's database that is neither archived nor deleted, oldest first,
/// with the usage-limit hold stamp the old daemon put on a read.
pub async fn list_sessions(daemon: &Arc<Daemon>, params: &Value) -> Result<Value> {
    // The old handler's rule: params that do not parse mean "all sessions".
    let params: ListSessionsParams = serde_json::from_value(params.clone()).unwrap_or_default();
    let d = Arc::clone(daemon);
    let sessions = daemon
        .read(move |store| {
            let mut sessions = match params.project_id {
                Some(project_id) => store.load_sessions_by_project(Some(project_id))?,
                None => store.load_sessions()?,
            };
            store.stamp_usage_limit_holds(&mut sessions, chrono::Utc::now());
            sessions
                .into_iter()
                .map(|s| project_session(&d, store, s))
                .collect::<Result<Vec<_>>>()
        })
        .await?;
    Ok(Value::Array(sessions))
}

/// `ListProjects` -> `Vec<Project>` (client.rs:3497). Real.
pub async fn list_projects(daemon: &Arc<Daemon>) -> Result<Value> {
    let projects = daemon.read(|store| store.load_projects()).await?;
    Ok(serde_json::to_value(projects)?)
}

/// `ListLabels` -> `Vec<SessionLabel>` (client.rs:3920). Real.
pub async fn list_labels(daemon: &Arc<Daemon>) -> Result<Value> {
    let labels = daemon.read(|store| store.load_labels()).await?;
    Ok(serde_json::to_value(labels)?)
}

/// `GetSession` -> `Session` (client.rs:1176) with `pending_question_publication_id`
/// in one atomic read (E2–E4). An unknown id is `INVALID_PARAMS` ("Session not found").
pub async fn get_session(daemon: &Arc<Daemon>, params: &Value) -> Result<Value> {
    let params: SessionParams = serde_json::from_value(params.clone()).map_err(invalid)?;
    let d = Arc::clone(daemon);
    daemon
        .read(move |store| {
            let mut session = store
                .get_session(params.session_id)?
                .ok_or(DaemonError::SessionNotFound(params.session_id))?;
            store.stamp_usage_limit_holds(std::slice::from_mut(&mut session), chrono::Utc::now());
            project_session(&d, store, session)
        })
        .await
}

fn note_poll(daemon: &Daemon, value: &Value, events: usize) {
    let bytes = serde_json::to_vec(value).map_or(0, |bytes| bytes.len());
    daemon
        .last_poll_payload_bytes
        .store(u64::try_from(bytes).unwrap_or(u64::MAX), Ordering::Relaxed);
    daemon
        .last_poll_event_count
        .store(u64::try_from(events).unwrap_or(u64::MAX), Ordering::Relaxed);
}

/// `GetConversation` -> `Vec<ConversationEvent>` (client.rs:3445). Real: the
/// stored events with `sequence > since_sequence`, in order; all of them when
/// no cursor is sent. A session with no events, or an unknown id, reads as an
/// empty list, as the store answers.
pub async fn get_conversation(daemon: &Arc<Daemon>, params: &Value) -> Result<Value> {
    let params: ConversationParams = serde_json::from_value(params.clone()).map_err(invalid)?;
    let events: Vec<ConversationEvent> = daemon
        .read(move |store| store.load_events_since(params.session_id, params.since_sequence))
        .await?;
    let count = events.len();
    let value = serde_json::to_value(events)?;
    note_poll(daemon, &value, count);
    Ok(value)
}

/// `GetConversationsSince` -> `ConversationBatchResponse` (client.rs:3475).
/// Real: one entry per cursor, in the order asked, read under one store lock
/// so the batch is one point in time.
pub async fn get_conversations_since(daemon: &Arc<Daemon>, params: &Value) -> Result<Value> {
    let params: GetConversationsSinceParams =
        serde_json::from_value(params.clone()).map_err(invalid)?;
    let conversations = daemon
        .read(move |store| {
            params
                .requests
                .into_iter()
                .map(|cursor| {
                    Ok(ConversationBatchEntry {
                        session_id: cursor.session_id,
                        events: store
                            .load_events_since(cursor.session_id, cursor.since_sequence)?,
                    })
                })
                .collect::<Result<Vec<_>>>()
        })
        .await?;
    let count = conversations.iter().map(|entry| entry.events.len()).sum();
    let value = serde_json::to_value(ConversationBatchResponse { conversations })?;
    note_poll(daemon, &value, count);
    Ok(value)
}
