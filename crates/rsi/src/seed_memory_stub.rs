#![allow(dead_code)]

//! A stub daemon for the memory tests: it holds memory items, answers the
//! five memory methods as the seed's daemon does, and can lose an answer,
//! refuse a request or hold a list back until a test lets it go.

use crate::client::DaemonClient;
use chrono::{DateTime, Utc};
use rsi_common::seed_memory::{
    ERR_MEMORY_ALREADY_DELETED, ERR_MEMORY_ALREADY_SUPERSEDED, ERR_MEMORY_ITEM_NOT_FOUND,
    ERR_MEMORY_PROJECT_NOT_FOUND, ERR_MEMORY_TEXT_INVALID, SEED_MEMORY_LIST_DEFAULT_LIMIT,
    SEED_MEMORY_UNVERIFIED_TTL_DAYS, SeedMemoryAuthorKind, SeedMemoryCorrectParams, SeedMemoryItem,
    SeedMemoryListParams, SeedMemoryNoteParams, SeedMemoryScope, SeedMemoryState,
    validate_memory_text,
};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::Notify;
use uuid::Uuid;

/// The methods the stub answers, and lists in its capabilities.
pub(crate) const SERVED: [&str; 7] = [
    "GetDaemonCapabilities",
    "ListProjects",
    "SeedMemoryList",
    "SeedMemoryShow",
    "SeedMemoryNote",
    "SeedMemoryCorrect",
    "SeedMemoryDelete",
];

/// What the stub does with one `SeedMemoryNote`, `SeedMemoryCorrect` or
/// `SeedMemoryDelete`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Write {
    /// Apply it and answer.
    Stored,
    /// Apply it, then end the connection without an answer.
    StoredThenLost,
    /// End the connection without an answer and apply nothing.
    Lost,
    /// Refuse it with this code and detail, and apply nothing.
    Refused(&'static str, &'static str),
}

struct Held {
    items: Vec<SeedMemoryItem>,
    projects: Vec<(Uuid, String)>,
    served: Option<Vec<String>>,
    script: VecDeque<Write>,
    lists_refused: usize,
    takes_notes: bool,
    list_gates: VecDeque<Arc<Notify>>,
    seen: Vec<(usize, String, Value)>,
    next_id: u128,
    now: DateTime<Utc>,
}

fn lock(held: &Mutex<Held>) -> MutexGuard<'_, Held> {
    held.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The time the stub reads expiry at, and stamps what it writes with.
pub(crate) fn now() -> DateTime<Utc> {
    crate::seed_memory::fixtures::now()
}

fn refusal(code: &str, detail: &str) -> Value {
    json!({
        "code": -32602,
        "message": format!("{code}: {detail}"),
        "data": {"code": code, "detail": detail},
    })
}

fn listed(item: &SeedMemoryItem, params: &SeedMemoryListParams, now: DateTime<Utc>) -> bool {
    let in_state = match item.state {
        SeedMemoryState::Verified => true,
        SeedMemoryState::Unverified => {
            params.include_expired || !crate::seed_memory::is_expired(item, now)
        }
        SeedMemoryState::Superseded => params.include_superseded,
        SeedMemoryState::DeletedStub => params.include_deleted_stubs,
    };
    let in_scope = match params.scope {
        None => true,
        Some(SeedMemoryScope::Personal) => item.scope_project_id.is_none(),
        Some(SeedMemoryScope::Project { project_id }) => item.scope_project_id == Some(project_id),
    };
    let in_kind = params
        .kinds
        .as_ref()
        .is_none_or(|kinds| kinds.contains(&item.kind));
    in_state && in_scope && in_kind
}

/// `item` as the operator's own word, verified at `stamp`.
fn operator_direct(item: SeedMemoryItem, stamp: String) -> SeedMemoryItem {
    SeedMemoryItem {
        author_kind: SeedMemoryAuthorKind::Operator,
        state: SeedMemoryState::Verified,
        verified_by: Some("operator".to_string()),
        verified_how: Some("operator_direct".to_string()),
        verified_at: Some(stamp),
        expires_at: None,
        ..item
    }
}

impl Held {
    fn list(&mut self, params: &Value) -> Result<Value, Value> {
        if self.lists_refused > 0 {
            self.lists_refused -= 1;
            return Err(json!({"code": -32000, "message": "memory store busy"}));
        }
        let params: SeedMemoryListParams = match params {
            Value::Null => SeedMemoryListParams::default(),
            other => serde_json::from_value(other.clone())
                .map_err(|error| json!({"code": -32602, "message": error.to_string()}))?,
        };
        let limit = params.limit.unwrap_or(SEED_MEMORY_LIST_DEFAULT_LIMIT);
        let now = self.now;
        let items: Vec<&SeedMemoryItem> = self
            .items
            .iter()
            .filter(|item| listed(item, &params, now))
            .take(limit)
            .collect();
        Ok(json!({ "items": items }))
    }

    fn position(&self, id: &Value) -> Result<usize, Value> {
        let id: Uuid = serde_json::from_value(id.clone())
            .map_err(|error| json!({"code": -32602, "message": error.to_string()}))?;
        self.items
            .iter()
            .position(|item| item.id == id)
            .ok_or_else(|| {
                refusal(
                    ERR_MEMORY_ITEM_NOT_FOUND,
                    &format!("memory item not found: {id}"),
                )
            })
    }

    fn show(&self, params: &Value) -> Result<Value, Value> {
        let item = &self.items[self.position(&params["id"])?];
        Ok(json!({
            "item": item,
            "is_expired": crate::seed_memory::is_expired(item, self.now),
        }))
    }

    /// The next write's treatment; `None` ends the connection unanswered
    /// after `apply` ran or not, as the script says.
    fn write(
        &mut self,
        apply: impl FnOnce(&mut Self) -> Result<Value, Value>,
    ) -> Option<Result<Value, Value>> {
        match self.script.pop_front().unwrap_or(Write::Stored) {
            Write::Stored => Some(apply(self)),
            Write::StoredThenLost => {
                let _ = apply(self);
                None
            }
            Write::Lost => None,
            Write::Refused(code, detail) => Some(Err(refusal(code, detail))),
        }
    }

    fn correct(&mut self, params: &Value) -> Result<Value, Value> {
        let params: SeedMemoryCorrectParams = serde_json::from_value(params.clone())
            .map_err(|error| json!({"code": -32602, "message": error.to_string()}))?;
        validate_memory_text(&params.text)
            .map_err(|detail| refusal(ERR_MEMORY_TEXT_INVALID, detail))?;
        let at = self.position(&json!(params.target_id))?;
        let id = params.target_id;
        match self.items[at].state {
            SeedMemoryState::Superseded => {
                return Err(refusal(
                    ERR_MEMORY_ALREADY_SUPERSEDED,
                    &format!("memory item {id} is already superseded"),
                ));
            }
            SeedMemoryState::DeletedStub => {
                return Err(refusal(
                    ERR_MEMORY_ALREADY_DELETED,
                    &format!("memory item {id} is already deleted"),
                ));
            }
            SeedMemoryState::Verified | SeedMemoryState::Unverified => {}
        }
        self.next_id += 1;
        let stamp = self.now.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
        let new = SeedMemoryItem {
            id: Uuid::from_u128(self.next_id << 96),
            text: params.text,
            author_kind: SeedMemoryAuthorKind::Operator,
            author_session_id: None,
            author_model: None,
            source_session_id: None,
            source_event_sequence: None,
            source_byte_start: None,
            source_byte_end: None,
            state: SeedMemoryState::Verified,
            verified_by: Some("operator".to_string()),
            verified_how: Some(format!("operator_correction:{id}")),
            verified_at: Some(stamp.clone()),
            created_at: stamp,
            expires_at: None,
            superseded_by_id: None,
            deleted_at: None,
            ..self.items[at].clone()
        };
        self.items[at].state = SeedMemoryState::Superseded;
        self.items[at].superseded_by_id = Some(new.id);
        let superseded = self.items[at].clone();
        self.items.insert(0, new.clone());
        Ok(json!({"item": new, "superseded_item": superseded}))
    }

    /// A new item, newest first. A note that claims the operator's own word
    /// is verified at once; any other is unverified and expires.
    fn note(&mut self, params: &Value) -> Result<Value, Value> {
        let params: SeedMemoryNoteParams = serde_json::from_value(params.clone())
            .map_err(|error| json!({"code": -32602, "message": error.to_string()}))?;
        validate_memory_text(&params.text)
            .map_err(|detail| refusal(ERR_MEMORY_TEXT_INVALID, detail))?;
        let project = params.scope.project_id();
        let known = |id: Uuid| self.projects.iter().any(|(known, _)| *known == id);
        if let Some(id) = project.filter(|id| !known(*id)) {
            return Err(refusal(
                ERR_MEMORY_PROJECT_NOT_FOUND,
                &format!("project not found: {id}"),
            ));
        }
        self.next_id += 1;
        let stamp = self.now.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
        let expires = self.now + chrono::Duration::days(SEED_MEMORY_UNVERIFIED_TTL_DAYS);
        let unverified = SeedMemoryItem {
            id: Uuid::from_u128(self.next_id << 96),
            scope_kind: params.scope.kind(),
            scope_project_id: project,
            kind: params.kind,
            text: params.text,
            author_kind: params.author_kind.unwrap_or(SeedMemoryAuthorKind::Agent),
            author_session_id: params.author_session_id,
            author_model: params.author_model,
            source_session_id: params.source_session_id,
            source_event_sequence: params.source_event_sequence,
            source_byte_start: params.source_byte_start,
            source_byte_end: params.source_byte_end,
            state: SeedMemoryState::Unverified,
            verified_by: None,
            verified_how: None,
            verified_at: None,
            created_at: stamp.clone(),
            expires_at: Some(expires.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true)),
            superseded_by_id: None,
            deleted_at: None,
        };
        let new = if params.claim_operator_direct {
            operator_direct(unverified, stamp)
        } else {
            unverified
        };
        self.items.insert(0, new.clone());
        Ok(json!({"item": new}))
    }

    fn delete(&mut self, params: &Value) -> Result<Value, Value> {
        let at = self.position(&params["id"])?;
        if self.items[at].state == SeedMemoryState::DeletedStub {
            return Ok(json!({"item": self.items[at], "already_deleted": true}));
        }
        let item = &mut self.items[at];
        item.text = String::new();
        item.verified_how = None;
        item.state = SeedMemoryState::DeletedStub;
        item.deleted_at = Some(self.now.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true));
        Ok(json!({"item": item, "already_deleted": false}))
    }

    fn capabilities(&self) -> Value {
        let mut answer = json!({
            "version": "seed-memory-stub",
            "incremental_polling": true,
            "batch_fetch": true,
            "health_status": true,
        });
        if let Some(served) = &self.served {
            answer["served_methods"] = json!(served);
        }
        answer
    }

    fn projects(&self) -> Value {
        let projects: Vec<Value> = self
            .projects
            .iter()
            .map(|(id, name)| {
                json!({
                    "id": id,
                    "name": name,
                    "path": null,
                    "description": null,
                    "color": "#89b4fa",
                    "created_at": "2026-12-20T10:00:00Z",
                    "updated_at": "2026-12-20T10:00:00Z",
                })
            })
            .collect();
        json!(projects)
    }

    /// The answer to one request; `None` ends the connection without one.
    fn answer(&mut self, method: &str, params: &Value) -> Option<Result<Value, Value>> {
        match method {
            "GetDaemonCapabilities" => Some(Ok(self.capabilities())),
            "ListProjects" => Some(Ok(self.projects())),
            "SeedMemoryList" => Some(self.list(params)),
            "SeedMemoryShow" => Some(self.show(params)),
            "SeedMemoryNote" if self.takes_notes => self.write(|held| held.note(params)),
            "SeedMemoryCorrect" => self.write(|held| held.correct(params)),
            "SeedMemoryDelete" => self.write(|held| held.delete(params)),
            other => Some(Err(
                json!({"code": -32601, "message": format!("Method not found: {other}")}),
            )),
        }
    }
}

pub(crate) struct MemoryStub {
    socket_path: PathBuf,
    held: Arc<Mutex<Held>>,
    task: tokio::task::JoinHandle<()>,
    _directory: tempfile::TempDir,
}

impl Drop for MemoryStub {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl MemoryStub {
    /// A stub that holds `items`, newest first, and lists every method it
    /// answers in its capabilities.
    pub(crate) async fn start(items: Vec<SeedMemoryItem>) -> Self {
        let directory = crate::test_support::socket_tempdir().expect("socket directory");
        let socket_path = directory.path().join("stub.sock");
        let listener = tokio::net::UnixListener::bind(&socket_path).expect("listener");
        let held = Arc::new(Mutex::new(Held {
            items,
            projects: Vec::new(),
            served: Some(SERVED.iter().map(|method| (*method).to_string()).collect()),
            script: VecDeque::new(),
            lists_refused: 0,
            takes_notes: true,
            list_gates: VecDeque::new(),
            seen: Vec::new(),
            next_id: 0xC0DE_0000,
            now: now(),
        }));
        let served = Arc::clone(&held);
        let task = tokio::spawn(async move {
            for connection in 1usize.. {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(serve(stream, Arc::clone(&served), connection));
            }
        });
        Self {
            socket_path,
            held,
            task,
            _directory: directory,
        }
    }

    pub(crate) fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub(crate) fn client(&self) -> DaemonClient {
        DaemonClient::new(self.socket_path.clone())
    }

    /// The capabilities list `methods` only; `None` sends no list.
    pub(crate) fn serve_only(&self, methods: Option<&[&str]>) {
        lock(&self.held).served =
            methods.map(|methods| methods.iter().map(|method| (*method).to_string()).collect());
    }

    pub(crate) fn set_projects(&self, projects: &[(Uuid, &str)]) {
        lock(&self.held).projects = projects
            .iter()
            .map(|(id, name)| (*id, (*name).to_string()))
            .collect();
    }

    /// What the stub does with its next writes, in order; a write past the
    /// end is applied and answered.
    pub(crate) fn script(&self, writes: &[Write]) {
        lock(&self.held).script = writes.iter().copied().collect();
    }

    /// Answer `SeedMemoryNote` as a daemon that has no such method.
    pub(crate) fn forget_the_note_method(&self) {
        lock(&self.held).takes_notes = false;
    }

    /// Refuse the next `count` lists.
    pub(crate) fn refuse_lists(&self, count: usize) {
        lock(&self.held).lists_refused = count;
    }

    /// Hold the next list back until the returned gate is notified.
    pub(crate) fn hold_next_list(&self) -> Arc<Notify> {
        let gate = Arc::new(Notify::new());
        lock(&self.held).list_gates.push_back(Arc::clone(&gate));
        gate
    }

    /// The parameters of every request for `method`, each with the number of
    /// the connection it came on.
    pub(crate) fn seen(&self, method: &str) -> Vec<(usize, Value)> {
        lock(&self.held)
            .seen
            .iter()
            .filter(|(_, seen, _)| seen == method)
            .map(|(connection, _, params)| (*connection, params.clone()))
            .collect()
    }

    /// The parameters of every request for `method`.
    pub(crate) fn params_of(&self, method: &str) -> Vec<Value> {
        self.seen(method)
            .into_iter()
            .map(|(_, params)| params)
            .collect()
    }

    /// Every method the stub was asked, in order.
    pub(crate) fn methods_seen(&self) -> Vec<String> {
        lock(&self.held)
            .seen
            .iter()
            .map(|(_, method, _)| method.clone())
            .collect()
    }

    pub(crate) fn items(&self) -> Vec<SeedMemoryItem> {
        lock(&self.held).items.clone()
    }

    pub(crate) fn set_items(&self, items: Vec<SeedMemoryItem>) {
        lock(&self.held).items = items;
    }

    /// The time the stub reads expiry at and stamps its writes with.
    pub(crate) fn set_now(&self, now: DateTime<Utc>) {
        lock(&self.held).now = now;
    }
}

async fn serve(stream: tokio::net::UnixStream, held: Arc<Mutex<Held>>, connection: usize) {
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let request: Value = serde_json::from_str(&line).expect("request JSON");
        let method = request["method"].as_str().unwrap_or_default().to_string();
        let params = request["params"].clone();
        let gate = {
            let mut held = lock(&held);
            held.seen.push((connection, method.clone(), params.clone()));
            if method == "SeedMemoryList" {
                held.list_gates.pop_front()
            } else {
                None
            }
        };
        if let Some(gate) = gate {
            gate.notified().await;
        }
        let answer = lock(&held).answer(&method, &params);
        let Some(answer) = answer else {
            return;
        };
        let mut response = json!({"jsonrpc": "2.0", "id": request["id"]});
        match answer {
            Ok(result) => response["result"] = result,
            Err(error) => response["error"] = error,
        }
        if writer
            .write_all(format!("{response}\n").as_bytes())
            .await
            .is_err()
        {
            return;
        }
    }
}
