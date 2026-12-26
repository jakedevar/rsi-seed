//! #9598: Operator-authenticated Seed `D2` memory RPCs (`R1`–`R6`):
//! `SeedMemoryNote`, `SeedMemoryRecall`, `SeedMemoryList`, `SeedMemoryShow`,
//! `SeedMemoryCorrect`, and `SeedMemoryDelete`.
//!
//! Every method in [`METHODS`] stays strictly behind `seedd`'s operator-key
//! authentication (`Access::Operator` — never in `authority.rs`'s tokenless
//! worker reads). Zero embeddings, zero background workers, zero automatic
//! turn injection.

use std::path::PathBuf;

use rsi_common::outbound_guard::OPERATOR_LIST_FILE;
use rsi_common::rpc::{INVALID_PARAMS, INVALID_REQUEST, RpcRequest};
use rsi_common::seed_memory::{
    ERR_PERSONAL_GUARD_UNREADABLE, SeedMemoryCorrectParams, SeedMemoryDeleteParams,
    SeedMemoryListParams, SeedMemoryNoteParams, SeedMemoryNoteResult, SeedMemoryProjectDescriptor,
    SeedMemoryRecallParams, SeedMemoryScope, SeedMemoryShowParams, read_git_remote_urls_from_dir,
};
use rsi_common::types::Project;
use rsid_core::error::{DaemonError, Result};
use rsid_store::store::Store;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::authority::Access;
use crate::daemon::Daemon;

/// #9598: operator-only Seed `D2` memory RPC methods routed by `server::handle`.
pub const METHODS: &[&str] = &[
    "SeedMemoryNote",
    "SeedMemoryRecall",
    "SeedMemoryList",
    "SeedMemoryShow",
    "SeedMemoryCorrect",
    "SeedMemoryDelete",
];

fn params_object<'a, T: Deserialize<'a>>(value: &'a Value) -> Result<T> {
    if !value.is_object() {
        return Err(DaemonError::InvalidParam(
            "expected a parameter object".into(),
        ));
    }
    T::deserialize(value)
        .map_err(|error| DaemonError::InvalidParam(format!("Invalid params: {error}")))
}

fn params_or_default<'a, T: Deserialize<'a> + Default>(value: &'a Value) -> Result<T> {
    match value {
        Value::Null => Ok(T::default()),
        other => params_object(other),
    }
}

async fn commit<T>(daemon: &Daemon, write: impl FnOnce(&Store) -> Result<T>) -> Result<T> {
    let store = daemon.store.lock().await;
    tokio::task::block_in_place(|| write(&store))
}

async fn preload_project_descriptors(daemon: &Daemon) -> Result<Vec<SeedMemoryProjectDescriptor>> {
    let projects = daemon.read(Store::load_projects).await?;
    tokio::task::spawn_blocking(move || {
        let mut descriptors = Vec::with_capacity(projects.len());
        for project in projects {
            if Project::is_home_id(project.id) {
                continue;
            }
            let path = project
                .path
                .as_deref()
                .map(|p| p.to_string_lossy().into_owned());
            let remote_urls = match project.path.as_deref() {
                Some(dir) => read_git_remote_urls_from_dir(dir).map_err(|detail| {
                    DaemonError::StructuredRpc {
                        rpc_code: INVALID_PARAMS,
                        message: format!(
                            "{ERR_PERSONAL_GUARD_UNREADABLE}: cannot inspect registered project remotes: {detail}"
                        ),
                        data: json!({
                            "code": ERR_PERSONAL_GUARD_UNREADABLE,
                            "detail": detail,
                        }),
                    }
                })?,
                None => Vec::new(),
            };
            descriptors.push(SeedMemoryProjectDescriptor {
                name: project.name,
                path,
                remote_urls,
            });
        }
        Ok(descriptors)
    })
    .await
    .map_err(|error| DaemonError::Process(format!("memory guard project probe task: {error}")))?
}

fn denylist_path(daemon: &Daemon) -> PathBuf {
    daemon.home.join(OPERATOR_LIST_FILE)
}

/// #9598: dispatch an operator-authenticated Seed `D2` memory RPC.
pub async fn handle(daemon: &Daemon, request: &RpcRequest, access: Access) -> Result<Value> {
    // #9598: defense-in-depth enforcement of `R5` operator-only authority.
    if access != Access::Operator {
        return Err(DaemonError::StructuredRpc {
            rpc_code: INVALID_REQUEST,
            message: "operator_key_required: Seed memory methods require operator authentication"
                .into(),
            data: json!({ "code": "operator_key_required" }),
        });
    }

    match request.method.as_str() {
        "SeedMemoryNote" => {
            let params: SeedMemoryNoteParams = params_object(&request.params)?;
            let preloaded = if params.scope == SeedMemoryScope::Personal {
                Some(preload_project_descriptors(daemon).await?)
            } else {
                None
            };
            let denylist = denylist_path(daemon);
            let item = commit(daemon, |store| {
                store.seed_memory_note(
                    &params,
                    true,
                    preloaded.as_deref(),
                    (params.scope == SeedMemoryScope::Personal).then_some(denylist.as_path()),
                )
            })
            .await?;
            Ok(serde_json::to_value(SeedMemoryNoteResult { item })?)
        }
        "SeedMemoryRecall" => {
            let params: SeedMemoryRecallParams = params_or_default(&request.params)?;
            let result = daemon
                .read(move |store| store.seed_memory_recall(&params))
                .await?;
            Ok(serde_json::to_value(result)?)
        }
        "SeedMemoryList" => {
            let params: SeedMemoryListParams = params_or_default(&request.params)?;
            let result = daemon
                .read(move |store| store.seed_memory_list(&params))
                .await?;
            Ok(serde_json::to_value(result)?)
        }
        "SeedMemoryShow" => {
            let params: SeedMemoryShowParams = params_object(&request.params)?;
            let result = daemon
                .read(move |store| store.seed_memory_show(params.id))
                .await?;
            Ok(serde_json::to_value(result)?)
        }
        "SeedMemoryCorrect" => {
            let params: SeedMemoryCorrectParams = params_object(&request.params)?;
            let needs_personal_guard =
                params.scope.is_none() || params.scope == Some(SeedMemoryScope::Personal);
            let preloaded = if needs_personal_guard {
                Some(preload_project_descriptors(daemon).await?)
            } else {
                None
            };
            let denylist = denylist_path(daemon);
            let result = commit(daemon, |store| {
                store.seed_memory_correct(
                    &params,
                    preloaded.as_deref(),
                    needs_personal_guard.then_some(denylist.as_path()),
                )
            })
            .await?;
            Ok(serde_json::to_value(result)?)
        }
        "SeedMemoryDelete" => {
            let params: SeedMemoryDeleteParams = params_object(&request.params)?;
            let result = commit(daemon, |store| store.seed_memory_delete(params.id)).await?;
            Ok(serde_json::to_value(result)?)
        }
        // #9624: panic-free METHOD_NOT_FOUND fallback matching live::handle.
        _ => Err(DaemonError::StructuredRpc {
            rpc_code: rsi_common::rpc::METHOD_NOT_FOUND,
            message: format!("Method not found: {}", request.method),
            data: serde_json::Value::Null,
        }),
    }
}
