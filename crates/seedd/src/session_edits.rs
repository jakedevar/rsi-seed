//! Operator edits own the title and pin columns in every status. Turn
//! settlement updates separate fields, so even live edits need only the row.

use rsi_common::rpc::RpcRequest;
use rsid_core::error::{DaemonError, Result};
use rsid_store::store::Store;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::daemon::Daemon;

pub const METHODS: &[&str] = &[
    "UpdateSessionTitle",
    "TogglePin",
    "ListArchivedSessions",
    "ListDeletedSessions",
];

#[derive(Deserialize)]
struct Rename<'a> {
    session_id: Uuid,
    title: &'a str,
}

#[derive(Deserialize)]
struct SessionId {
    session_id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Filter {
    project_id: Option<Uuid>,
}

fn params<'a, T: Deserialize<'a>>(value: &'a Value) -> Result<T> {
    // Serde also accepts positional arrays for structs. Require named fields
    // so a malformed or misspelled filter cannot expand to every project.
    if !value.is_object() {
        return Err(DaemonError::InvalidParam(
            "expected a parameter object".into(),
        ));
    }
    T::deserialize(value)
        .map_err(|error| DaemonError::InvalidParam(format!("Invalid params: {error}")))
}

// As for project edits, a short RPC can time out waiting for the lock.
// Finish the write in this poll so a timed-out toggle cannot run later.
async fn commit<T>(daemon: &Daemon, edit: impl FnOnce(&Store) -> Result<T>) -> Result<T> {
    let store = daemon.store.lock().await;
    // #9615: drop the store guard inside block_in_place so its before_unlock readback stays off the async worker.
    tokio::task::block_in_place(move || {
        let out = edit(&store);
        drop(store);
        out
    })
}

pub async fn handle(daemon: &Daemon, request: &RpcRequest) -> Result<Value> {
    match request.method.as_str() {
        "UpdateSessionTitle" => {
            let Rename { session_id, title } = params(&request.params)?;
            if title.contains('\0') {
                return Err(DaemonError::InvalidParam(
                    "session title must not contain NUL bytes".into(),
                ));
            }
            commit(daemon, |store| {
                store
                    .update_session_title(session_id, title)?
                    .ok_or(DaemonError::SessionNotFound(session_id))
            })
            .await?;
            Ok(json!({ "ok": true }))
        }
        "TogglePin" => {
            let SessionId { session_id } = params(&request.params)?;
            let pinned_at = commit(daemon, |store| {
                // The toggle itself reports a missing id as a generic store error.
                if store.get_session(session_id)?.is_none() {
                    return Err(DaemonError::SessionNotFound(session_id));
                }
                store.toggle_session_pin(session_id)
            })
            .await?;
            Ok(json!({ "pinned_at": pinned_at }))
        }
        "ListArchivedSessions" | "ListDeletedSessions" => {
            // RpcRequest defaults an omitted params field to null.
            let project_id = match &request.params {
                Value::Null => None,
                value => params::<Filter>(value)?.project_id,
            };
            let archived = request.method == "ListArchivedSessions";
            let sessions = daemon
                .read(move |store| {
                    let mut rows = if archived {
                        store.load_archived_sessions(project_id)?
                    } else {
                        store.load_deleted_sessions(project_id)?
                    };
                    store.stamp_usage_limit_holds(&mut rows, chrono::Utc::now());
                    Ok(rows)
                })
                .await?;
            Ok(serde_json::to_value(sessions)?)
        }
        // #9624: panic-free METHOD_NOT_FOUND fallback matching live::handle.
        _ => Err(DaemonError::StructuredRpc {
            rpc_code: rsi_common::rpc::METHOD_NOT_FOUND,
            message: format!("Method not found: {}", request.method),
            data: serde_json::Value::Null,
        }),
    }
}
