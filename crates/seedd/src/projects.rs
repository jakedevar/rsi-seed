//! Operator projects (#9528). The store is also the source for ListProjects
//! and GetSession. Wait for committed rows, including any store refusal.

use std::path::PathBuf;

use chrono::Utc;
use rsi_common::agent_id_ref::{ID_PREFIX_CANDIDATES_MAX, ID_PREFIX_MIN, IdRef, classify_id_ref};
use rsi_common::rpc::RpcRequest;
use rsi_common::session_refs::{ResolveSessionIdPrefixRequestV1, ResolveSessionIdPrefixResultV1};
use rsi_common::types::Project;
use rsid_core::error::{DaemonError, Result};
use rsid_store::store::Store;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::RwLock;
use uuid::Uuid;

use crate::daemon::Daemon;
use crate::sandbox::Sandboxes;

pub const METHODS: &[&str] = &[
    "CreateProject",
    "UpdateProject",
    "DeleteProject",
    "UpdateSessionProject",
    "ResolveSessionIdPrefix",
];

/// One daemon per process. A launch holds a read guard from lookup through
/// session insertion. A path change or delete waits for those readers, never
/// holding the store lock while it waits. Concurrent launches can proceed.
pub(crate) static REGISTRATIONS: RwLock<()> = RwLock::const_new(());

#[derive(Deserialize)]
struct CreateProject {
    name: String,
    path: Option<PathBuf>,
    description: Option<String>,
    color: Option<String>,
}

#[derive(Deserialize)]
struct UpdateProject {
    id: Uuid,
    name: Option<String>,
    path: Option<PathBuf>,
    description: Option<String>,
    color: Option<String>,
}

#[derive(Deserialize)]
struct ProjectId {
    id: Uuid,
}

#[derive(Deserialize)]
struct UpdateSessionProject {
    session_id: Uuid,
    project_id: Option<Uuid>,
}

fn params<T: serde::de::DeserializeOwned>(request: &RpcRequest) -> Result<T> {
    serde_json::from_value(request.params.clone())
        .map_err(|error| DaemonError::InvalidParam(format!("Invalid params: {error}")))
}

fn get(store: &Store, id: Uuid) -> Result<Project> {
    store
        .get_project(id)?
        .ok_or_else(|| DaemonError::InvalidParam(format!("project not found: {id}")))
}

/// The RPC deadline may cancel a wait for the store. Once the lock is ours,
/// finish the short transaction in this poll on the multithread runtime.
/// A detached blocking task could instead write after a retryable timeout.
async fn commit<T>(daemon: &Daemon, write: impl FnOnce(&Store) -> Result<T>) -> Result<T> {
    let store = daemon.store.lock().await;
    // #9615: drop the store guard inside block_in_place so its before_unlock readback stays off the async worker.
    tokio::task::block_in_place(move || {
        let out = write(&store);
        drop(store);
        out
    })
}

/// The form allows a project without a path. When there is a path, retain
/// the canonical directory (including a selected subdirectory) for matching.
async fn admitted_path(path: Option<PathBuf>) -> Result<Option<PathBuf>> {
    let Some(path) = path else { return Ok(None) };
    let dir = crate::launch::checked_directory(&path)?;
    // The store uses TEXT. A lossy conversion could register a different path.
    if dir.to_str().is_none() {
        return Err(DaemonError::InvalidParam(
            "project path is not UTF-8".into(),
        ));
    }
    Sandboxes::checked_origin(&dir, true).await?;
    Ok(Some(dir))
}

async fn create(daemon: &Daemon, params: CreateProject) -> Result<Project> {
    let path = admitted_path(params.path).await?;
    let now = Utc::now();
    let project = Project {
        id: Uuid::new_v4(),
        name: params.name,
        path,
        description: params.description,
        color: params
            .color
            .unwrap_or_else(|| Project::DEFAULT_COLOR.into()),
        context_files: None,
        created_at: now,
        updated_at: now,
    };
    commit(daemon, |store| {
        store.insert_project(&project)?;
        Ok(project)
    })
    .await
}

async fn update(daemon: &Daemon, params: UpdateProject) -> Result<Project> {
    let id = params.id;
    let old_path = daemon.read(move |store| Ok(get(store, id)?.path)).await?;
    let path = admitted_path(params.path.or_else(|| old_path.clone())).await?;
    let _registration = if path != old_path {
        Some(REGISTRATIONS.write().await)
    } else {
        None
    };
    commit(daemon, |store| {
        // Git runs without the store lock. Merge into the current row only
        // if it still has the path on which this edit was based.
        let mut project = get(store, id)?;
        if project.path != old_path {
            return Err(DaemonError::InvalidParam(
                "project path changed during validation; reload the project and retry".into(),
            ));
        }
        if let Some(name) = params.name {
            project.name = name;
        }
        if let Some(color) = params.color {
            project.color = color;
        }
        project.description = params.description.or(project.description);
        // Only future launches follow this path. A continue uses the
        // session's own working directory and custody root.
        project.path = path;
        store.update_project(&project)?;
        // update_project chooses the durable updated_at itself.
        get(store, id)
    })
    .await
}

async fn resolve_prefix(daemon: &Daemon, params: ResolveSessionIdPrefixRequestV1) -> Result<Value> {
    let IdRef::Prefix(hex) = classify_id_ref(&params.id_prefix) else {
        return Err(DaemonError::InvalidParam(format!(
            "session_id_prefix_invalid: give {ID_PREFIX_MIN} to 31 hex characters of a session id"
        )));
    };
    let mut session_ids = daemon
        .read(move |store| {
            store.openable_session_ids_by_id_prefix(&hex, ID_PREFIX_CANDIDATES_MAX + 1)
        })
        .await?;
    let truncated = session_ids.len() > ID_PREFIX_CANDIDATES_MAX;
    session_ids.truncate(ID_PREFIX_CANDIDATES_MAX);
    Ok(serde_json::to_value(ResolveSessionIdPrefixResultV1 {
        session_ids,
        truncated,
    })?)
}

pub async fn handle(daemon: &Daemon, request: &RpcRequest) -> Result<Value> {
    match request.method.as_str() {
        "CreateProject" => Ok(serde_json::to_value(
            create(daemon, params(request)?).await?,
        )?),
        "UpdateProject" => Ok(serde_json::to_value(
            update(daemon, params(request)?).await?,
        )?),
        "DeleteProject" => {
            let ProjectId { id } = params(request)?;
            let _registration = REGISTRATIONS.write().await;
            // One transaction: remove the pristine epoch, clear every
            // matching sessions.project_id and remove the project. No
            // session deletion, sandbox release or filesystem work.
            commit(daemon, |store| store.delete_project(id)).await?;
            Ok(json!({"success": true}))
        }
        "UpdateSessionProject" => {
            let UpdateSessionProject {
                session_id,
                project_id,
            } = params(request)?;
            commit(daemon, |store| {
                // Check and assign under one store lock, excluding deletion.
                // This changes metadata only, never the turn's workspace.
                if let Some(id) = project_id {
                    get(store, id)?;
                }
                store
                    .update_session_project(session_id, project_id)?
                    .ok_or(DaemonError::SessionNotFound(session_id))?;
                Ok(())
            })
            .await?;
            Ok(json!({"ok": true}))
        }
        "ResolveSessionIdPrefix" => resolve_prefix(daemon, params(request)?).await,
        // #9624: panic-free METHOD_NOT_FOUND fallback matching live::handle.
        _ => Err(DaemonError::StructuredRpc {
            rpc_code: rsi_common::rpc::METHOD_NOT_FOUND,
            message: format!("Method not found: {}", request.method),
            data: serde_json::Value::Null,
        }),
    }
}
