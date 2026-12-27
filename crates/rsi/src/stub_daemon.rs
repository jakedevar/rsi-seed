#![allow(dead_code)] // the stub's API is shared; each test file uses part of it

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use rsi_common::model_control::{ModelControlMode, ModelControlStatusReport};
use rsi_common::rpc::{
    ConversationBatchEntry, ConversationBatchResponse, DaemonCapabilities, EfficiencyMetricTargets,
    EfficiencyMetricsResponse, GetConversationsSinceParams, GetEfficiencyMetricsParams,
    HealthStatusResponse, INVALID_PARAMS, METHOD_NOT_FOUND, PARSE_ERROR,
};
use rsi_common::sandbox_storage::{
    SandboxBuildCacheReclaimConfig, SandboxBuildCacheReclaimReport,
    SandboxBuildCacheReclaimStopReason, SandboxFilesystemStats,
};
use rsi_common::types::{ConversationEvent, EventType, Role, Session, SessionKind, SessionStatus};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use uuid::Uuid;

pub(crate) const SERVED_METHODS: [&str; 21] = [
    "GetHarnessKeys",
    "SetHarnessKey",
    "ClearHarnessKey",
    "GetDaemonCapabilities",
    "GetDaemonInfo",
    "GetHealthStatus",
    "GetDaemonConfig",
    "ListSessions",
    "ListProjects",
    "ListLabels",
    "UpdateDaemonConfig",
    "GetUsageStats",
    "GetModelControlStatus",
    "GetEfficiencyMetrics",
    "GetSandboxStorageStatus",
    "GetTargetPoolStatus",
    "GetSession",
    "GetConversation",
    "GetConversationsSince",
    "LaunchSession",
    "ContinueSession",
];

#[derive(Clone, Debug)]
pub(crate) struct RecordedCall {
    pub method: String,
    pub params: Value,
    pub connection: usize,
    pub refused: bool,
}

#[derive(Clone)]
pub(crate) struct StubFixtures {
    pub capabilities: DaemonCapabilities,
    pub health: HealthStatusResponse,
    pub daemon_info: rsi_common::agent_daemon_info::DaemonInfoV1,
    pub config: Value,
    pub sessions: Vec<Session>,
    pub conversations: HashMap<Uuid, Vec<ConversationEvent>>,
}

impl StubFixtures {
    pub(crate) fn seed() -> Self {
        let first = fixture_session("Stub session alpha", SessionStatus::Running);
        let second = fixture_session("Stub session beta", SessionStatus::Completed);
        let mut conversations = HashMap::new();
        conversations.insert(
            first.id,
            vec![
                fixture_event(first.id, 1, Role::User, "stub question one"),
                fixture_event(first.id, 2, Role::Assistant, "stub answer one"),
            ],
        );
        conversations.insert(
            second.id,
            vec![fixture_event(second.id, 1, Role::User, "stub question two")],
        );
        Self {
            capabilities: seed_capabilities(),
            health: seed_health(),
            daemon_info: seed_daemon_info(),
            config: json!({}),
            sessions: vec![first, second],
            conversations,
        }
    }
}

fn seed_capabilities() -> DaemonCapabilities {
    // Built from JSON so every field not named stays at its serde default of
    // false, which is what "advertises nothing beyond the served methods"
    // means.
    serde_json::from_value(json!({
        "version": "seed-stub",
        "incremental_polling": true,
        "batch_fetch": true,
        "health_status": true,
    }))
    .unwrap_or_else(|error| panic!("stub capabilities fixture: {error}"))
}

fn seed_health() -> HealthStatusResponse {
    serde_json::from_value(json!({
        "persistence_queue_depth": 0,
        "persistence_queue_capacity": 1,
        "last_command_duration_ms": 0,
        "project_cache_size": 0,
        "provider_claude_available": true,
    }))
    .unwrap_or_else(|error| panic!("stub health fixture: {error}"))
}

fn seed_daemon_info() -> rsi_common::agent_daemon_info::DaemonInfoV1 {
    serde_json::from_value(json!({
        "build_sha": "seed-stub",
        "started_at": "2026-12-24T00:00:00Z",
        "uptime_secs": 1,
        "schema_version": 1,
        "disk_free": {},
    }))
    .unwrap_or_else(|error| panic!("stub daemon info fixture: {error}"))
}

pub(crate) fn fixture_session(title: &str, status: SessionStatus) -> Session {
    let mut session =
        crate::app::app_test_helpers::baseline_session(Uuid::new_v4(), SessionKind::Standard);
    session.title = Some(title.to_string());
    session.status = status;
    session
}

pub(crate) fn fixture_event(
    session_id: Uuid,
    sequence: i32,
    role: Role,
    content: &str,
) -> ConversationEvent {
    ConversationEvent {
        id: i64::from(sequence),
        session_id,
        sequence,
        event_type: EventType::Message,
        role: Some(role),
        created_at: chrono::Utc::now(),
        content: content.to_string(),
        tool_name: None,
        tool_input: None,
        offload_id: None,
        tool_use_id: None,
        metadata: None,
    }
}

#[derive(Default)]
struct Behavior {
    refused_methods: BTreeSet<String>,
    refused_config_fields: BTreeMap<String, i32>,
    refuse_all_config_fields: Option<i32>,
}

struct Shared {
    fixtures: StubFixtures,
    behavior: Behavior,
    calls: Vec<RecordedCall>,
    connections: usize,
}

fn lock(shared: &Mutex<Shared>) -> MutexGuard<'_, Shared> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) struct StubDaemon {
    socket_path: PathBuf,
    shared: Arc<Mutex<Shared>>,
    task: tokio::task::JoinHandle<()>,
    _dir: tempfile::TempDir,
}

impl StubDaemon {
    pub(crate) async fn start() -> Self {
        Self::start_with(StubFixtures::seed()).await
    }

    pub(crate) async fn start_with(fixtures: StubFixtures) -> Self {
        let dir = crate::test_support::socket_tempdir()
            .unwrap_or_else(|error| panic!("stub socket directory: {error}"));
        let socket_path = dir.path().join("stub.sock");
        let listener = UnixListener::bind(&socket_path)
            .unwrap_or_else(|error| panic!("stub socket bind: {error}"));
        let shared = Arc::new(Mutex::new(Shared {
            fixtures,
            behavior: Behavior::default(),
            calls: Vec::new(),
            connections: 0,
        }));
        let task = tokio::spawn(accept_loop(listener, Arc::clone(&shared)));
        Self {
            socket_path,
            shared,
            task,
            _dir: dir,
        }
    }

    pub(crate) fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub(crate) fn client(&self) -> crate::client::DaemonClient {
        crate::client::DaemonClient::new(self.socket_path.clone())
    }

    pub(crate) fn refuse_method(&self, method: &str) {
        lock(&self.shared)
            .behavior
            .refused_methods
            .insert(method.to_string());
    }

    pub(crate) fn refuse_config_field(&self, field: &str, code: i32) {
        lock(&self.shared)
            .behavior
            .refused_config_fields
            .insert(field.to_string(), code);
    }

    pub(crate) fn refuse_all_config_fields(&self, code: i32) {
        lock(&self.shared).behavior.refuse_all_config_fields = Some(code);
    }

    pub(crate) fn set_sessions(&self, sessions: Vec<Session>) {
        lock(&self.shared).fixtures.sessions = sessions;
    }

    pub(crate) fn sessions(&self) -> Vec<Session> {
        lock(&self.shared).fixtures.sessions.clone()
    }

    pub(crate) fn calls(&self) -> Vec<RecordedCall> {
        lock(&self.shared).calls.clone()
    }

    pub(crate) fn calls_to(&self, method: &str) -> Vec<RecordedCall> {
        self.calls()
            .into_iter()
            .filter(|call| call.method == method)
            .collect()
    }

    pub(crate) fn call_count(&self, method: &str) -> usize {
        self.calls_to(method).len()
    }

    pub(crate) fn methods_called(&self) -> BTreeMap<String, usize> {
        let mut counts = BTreeMap::new();
        for call in self.calls() {
            *counts.entry(call.method).or_insert(0) += 1;
        }
        counts
    }

    pub(crate) fn refused_calls(&self) -> Vec<RecordedCall> {
        self.calls()
            .into_iter()
            .filter(|call| call.refused)
            .collect()
    }

    pub(crate) fn refused_methods_called(&self) -> BTreeMap<String, usize> {
        let mut counts = BTreeMap::new();
        for call in self.refused_calls() {
            *counts.entry(call.method).or_insert(0) += 1;
        }
        counts
    }

    pub(crate) fn connection_count(&self) -> usize {
        lock(&self.shared).connections
    }
}

impl Drop for StubDaemon {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn accept_loop(listener: UnixListener, shared: Arc<Mutex<Shared>>) {
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            return;
        };
        let connection = {
            let mut state = lock(&shared);
            state.connections += 1;
            state.connections
        };
        tokio::spawn(serve_connection(stream, Arc::clone(&shared), connection));
    }
}

async fn serve_connection(stream: UnixStream, shared: Arc<Mutex<Shared>>, connection: usize) {
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let response = respond(&shared, connection, &line);
        if writer
            .write_all(format!("{response}\n").as_bytes())
            .await
            .is_err()
        {
            return;
        }
    }
}

fn respond(shared: &Mutex<Shared>, connection: usize, line: &str) -> Value {
    let Ok(request) = serde_json::from_str::<Value>(line) else {
        return error_response(&Value::Null, PARSE_ERROR, "Parse error".to_string());
    };
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    let Some(method) = request.get("method").and_then(Value::as_str) else {
        return error_response(
            &id,
            rsi_common::rpc::INVALID_REQUEST,
            "Invalid request".to_string(),
        );
    };
    let params = request.get("params").cloned().unwrap_or(Value::Null);
    let mut state = lock(shared);
    let outcome = handle(&mut state, method, &params);
    state.calls.push(RecordedCall {
        method: method.to_string(),
        params,
        connection,
        refused: outcome.is_err(),
    });
    match outcome {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err((code, message)) => error_response(&id, code, message),
    }
}

fn error_response(id: &Value, code: i32, message: String) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

type Refusal = (i32, String);

fn not_found(method: &str) -> Refusal {
    (METHOD_NOT_FOUND, format!("Method not found: {method}"))
}

fn invalid(message: impl Into<String>) -> Refusal {
    (INVALID_PARAMS, message.into())
}

fn encode<T: serde::Serialize>(value: &T) -> Result<Value, Refusal> {
    serde_json::to_value(value)
        .map_err(|error| (rsi_common::rpc::INTERNAL_ERROR, error.to_string()))
}

fn session_id_param(params: &Value) -> Result<Uuid, Refusal> {
    params
        .get("session_id")
        .and_then(Value::as_str)
        .and_then(|text| Uuid::parse_str(text).ok())
        .ok_or_else(|| invalid("session_id is required"))
}

fn handle(state: &mut Shared, method: &str, params: &Value) -> Result<Value, Refusal> {
    if !SERVED_METHODS.contains(&method) || state.behavior.refused_methods.contains(method) {
        return Err(not_found(method));
    }
    match method {
        "GetHarnessKeys" | "SetHarnessKey" | "ClearHarnessKey" => {
            Ok(json!([{"route":"sample","slot":"example","is_set":false,"set_at":null}]))
        }
        "GetDaemonCapabilities" => encode(&state.fixtures.capabilities),
        "GetDaemonInfo" => encode(&state.fixtures.daemon_info),
        "GetHealthStatus" => encode(&state.fixtures.health),
        "GetDaemonConfig" => Ok(state.fixtures.config.clone()),
        "ListSessions" => encode(&state.fixtures.sessions),
        "ListProjects" | "ListLabels" => Ok(json!([])),
        "UpdateDaemonConfig" => update_daemon_config(state, params),
        "GetUsageStats" => encode(&rsi_common::types::UsageStats::default()),
        "GetModelControlStatus" => encode(&model_control_status()),
        "GetEfficiencyMetrics" => efficiency_metrics(params),
        "GetSandboxStorageStatus" => encode(&sandbox_storage_report()),
        "GetTargetPoolStatus" => encode(&rsi_common::target_pool::TargetPoolStatus::default()),
        "GetSession" => get_session(state, params),
        "GetConversation" => get_conversation(state, params),
        "GetConversationsSince" => get_conversations_since(state, params),
        "LaunchSession" => launch_session(state, params),
        "ContinueSession" => continue_session(state, params),
        other => Err(not_found(other)),
    }
}

fn update_daemon_config(state: &mut Shared, params: &Value) -> Result<Value, Refusal> {
    let field = params
        .get("field")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("field is required"))?;
    let value = params
        .get("value")
        .cloned()
        .ok_or_else(|| invalid("value is required"))?;
    if let Some(code) = state.behavior.refuse_all_config_fields {
        return Err((code, format!("Unknown config field: {field}")));
    }
    if let Some(code) = state.behavior.refused_config_fields.get(field) {
        return Err((*code, format!("Unknown config field: {field}")));
    }
    if let Some(config) = state.fixtures.config.as_object_mut() {
        config.insert(field.to_string(), value);
    }
    Ok(Value::Null)
}

fn model_control_status() -> ModelControlStatusReport {
    ModelControlStatusReport {
        mode: ModelControlMode::Normal,
        mode_updated_at: None,
        restart_required_fields: Vec::new(),
        circuit_state: "closed".to_string(),
        circuit_reason: String::new(),
        circuits: Vec::new(),
        policies: Vec::new(),
        active_invocations: Vec::new(),
        recent_invocations: Vec::new(),
        recent_denials: Vec::new(),
        recent_budget_alerts: Vec::new(),
    }
}

fn efficiency_metrics(params: &Value) -> Result<Value, Refusal> {
    let parsed: GetEfficiencyMetricsParams =
        serde_json::from_value(params.clone()).map_err(|error| invalid(error.to_string()))?;
    encode(&EfficiencyMetricsResponse {
        from: parsed.from,
        to: parsed.to,
        group_by: parsed.group_by,
        targets: EfficiencyMetricTargets::default(),
        rows: Vec::new(),
    })
}

fn sandbox_storage_report() -> SandboxBuildCacheReclaimReport {
    let filesystem = SandboxFilesystemStats {
        total_bytes: 100,
        available_bytes: 40,
        used_bytes: 60,
        used_percent: 60,
    };
    SandboxBuildCacheReclaimReport {
        version: 1,
        dry_run: true,
        enabled: true,
        config: SandboxBuildCacheReclaimConfig {
            enabled: true,
            ttl_secs: 21_600,
            interval_secs: 3_600,
            high_watermark_pct: 85,
            low_watermark_pct: 75,
            max_candidates: 64,
        },
        pressure_active_before: false,
        pressure_active_after: false,
        filesystem_before: filesystem,
        filesystem_after: filesystem,
        candidates_considered: 0,
        eligible_candidates: 0,
        skip_counts: Default::default(),
        would_reclaim_count: 0,
        would_reclaim_bytes: 0,
        staged_count: 0,
        staged_bytes: 0,
        newly_staged_count: 0,
        newly_staged_bytes: 0,
        recovered_count: 0,
        recovered_bytes: 0,
        pending_count: 0,
        pending_bytes: 0,
        fully_removed_count: 0,
        reclaimed_bytes: 0,
        stopped_at_low_watermark: false,
        candidate_budget_exhausted: false,
        stop_reason: SandboxBuildCacheReclaimStopReason::NoCandidates,
    }
}

fn get_session(state: &Shared, params: &Value) -> Result<Value, Refusal> {
    let id = session_id_param(params)?;
    let session = state
        .fixtures
        .sessions
        .iter()
        .find(|session| session.id == id)
        .ok_or_else(|| invalid(format!("session not found: {id}")))?;
    encode(session)
}

fn events_after(state: &Shared, id: Uuid, since: Option<i32>) -> Vec<ConversationEvent> {
    state
        .fixtures
        .conversations
        .get(&id)
        .map(|events| {
            events
                .iter()
                .filter(|event| since.is_none_or(|since| event.sequence > since))
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

fn get_conversation(state: &Shared, params: &Value) -> Result<Value, Refusal> {
    let id = session_id_param(params)?;
    let since = params
        .get("since_sequence")
        .and_then(Value::as_i64)
        .and_then(|value| i32::try_from(value).ok());
    encode(&events_after(state, id, since))
}

fn get_conversations_since(state: &Shared, params: &Value) -> Result<Value, Refusal> {
    let parsed: GetConversationsSinceParams =
        serde_json::from_value(params.clone()).map_err(|error| invalid(error.to_string()))?;
    let conversations = parsed
        .requests
        .iter()
        .map(|cursor| ConversationBatchEntry {
            session_id: cursor.session_id,
            events: events_after(state, cursor.session_id, cursor.since_sequence),
        })
        .collect();
    encode(&ConversationBatchResponse { conversations })
}

fn launch_session(state: &mut Shared, params: &Value) -> Result<Value, Refusal> {
    let query = params
        .get("query")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("query is required"))?;
    let mut session = fixture_session(query, SessionStatus::Running);
    session.query = query.to_string();
    let id = session.id;
    state.fixtures.sessions.push(session);
    Ok(json!({ "session_id": id }))
}

fn continue_session(state: &mut Shared, params: &Value) -> Result<Value, Refusal> {
    let id = session_id_param(params)?;
    params
        .get("query")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("query is required"))?;
    let session = state
        .fixtures
        .sessions
        .iter_mut()
        .find(|session| session.id == id)
        .ok_or_else(|| invalid(format!("session not found: {id}")))?;
    session.status = SessionStatus::Running;
    Ok(json!({}))
}
