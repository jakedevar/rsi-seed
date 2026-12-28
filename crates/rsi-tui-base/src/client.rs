//! Daemon client: Unix socket JSON-RPC.

use rsi_common::TagWithCount;
use rsi_common::archive_cleanup::{
    ArchiveCleanupErrorV1, ArchiveCleanupStatusV1, ArchiveSessionResultV1,
};
use rsi_common::cohort_settlement::{
    ApplySourceWorktreeCohortParams, AuditSourceWorktreeCohortParams,
    GetSourceWorktreeSettlementRunParams, ListSourceWorktreeCohortsParams,
    SourceWorktreeCohortAuditV1, SourceWorktreeCohortSummaryV1, SourceWorktreeSettlementRunV1,
};
use rsi_common::issue_workspace::{
    ArchiveIssueRequestV1, CreateIssueV2RequestV1, GetIssueInProjectRequestV1,
    IssueDependencyMutationRequestV1, IssueDependencyMutationResultV1, IssueDependencyPageV1,
    IssueWorkspaceErrorV1, IssueWorkspacePageV1, ListIssueDependenciesRequestV1,
    ListIssueEventsV2RequestV1, ListIssueEventsV2ResultV1, ListIssueHandoffsRequestV1,
    ListIssueHandoffsResultV1, ListIssuesPageRequestV1, OperatorIssueMutationResultV1,
    RestoreIssueRequestV1, UpdateIssueRequestV1, UpdateIssueStatusV2RequestV1,
};
use rsi_common::rpc::{
    ConversationBatchResponse, ConversationFetchCursor, DaemonCapabilities, HealthStatusResponse,
    MemoryProviderStatus, MemorySearchResult, RpcRequest, RpcResponse,
};
use rsi_common::sandbox_storage::SandboxBuildCacheReclaimReportWire;
use rsi_common::satellite::{
    SatelliteHubSessionsPageV1, SatelliteHubSessionsRequestV1, SatelliteProbeLinkRequestV1,
    SatelliteProbeLinkResultV1, SatellitePutLinkRequestV1, SatellitePutPeerRequestV1,
    SatelliteRegistryV1,
};
use rsi_common::session_refs::ResolveSessionIdPrefixResultV1;
use rsi_common::types::{Project, Session, SessionProvider, Topology, TopologyDefinition};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct OperatorMessageRebindView {
    pub from_session_id: uuid::Uuid,
    pub to_session_id: uuid::Uuid,
    pub reason: String,
    pub at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct OperatorMessageView {
    pub id: uuid::Uuid,
    pub session_id: uuid::Uuid,
    pub content: String,
    pub state: String,
    pub created_at: String,
    pub updated_at: String,
    pub delivered_at: Option<String>,
    #[serde(default)]
    pub undeliverable_reason: Option<String>,
    #[serde(default)]
    pub hold_reason: Option<String>,
    #[serde(default)]
    pub hold_since: Option<String>,
    #[serde(default)]
    pub original_session_id: Option<uuid::Uuid>,
    #[serde(default)]
    pub rebinds: Vec<OperatorMessageRebindView>,
}

impl OperatorMessageView {
    // #9439: retirement is its own state, never a delivery.
    #[must_use]
    pub fn is_undeliverable(&self) -> bool {
        self.state == "undeliverable"
    }

    /// A message the operator still has in flight: not yet handed to the model
    /// (`queued`), being handed over, or of unknown outcome. `delivered`
    /// (at a tool boundary or as a turn) and `withdrawn` are settled.
    #[must_use]
    pub fn is_pending(&self) -> bool {
        matches!(
            self.state.as_str(),
            "queued" | "dispatching" | "effect_possible" | "uncertain"
        )
    }
}
use tokio::net::UnixStream;

pub const OPERATOR_KEY_NOTICE: &str = "Cannot authenticate with daemon.operator-key";
pub const OPERATOR_SOCKET_NOTICE: &str = "Unsafe daemon socket. Cannot send daemon.operator-key";

pub(crate) fn is_operator_key_refusal(message: &str) -> bool {
    matches!(message, "operator_key_invalid" | "operator_key_required")
}

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("{OPERATOR_KEY_NOTICE}")]
    OperatorKey,

    #[error("{OPERATOR_SOCKET_NOTICE}")]
    OperatorSocket,

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("Not connected to daemon")]
    NotConnected,

    #[error("{}", rpc_error_text(.code, .message))]
    Rpc {
        code: i32,
        message: String,
        data: Option<Value>,
    },

    #[error("Connection closed by daemon")]
    ConnectionClosed,

    #[error("Daemon busy (no reply in {0} s); try again")]
    Timeout(u64),

    #[error("Protocol error: {0}")]
    Protocol(String),
}

pub type Result<T> = std::result::Result<T, ClientError>;

impl ClientError {
    pub fn is_method_not_found(&self) -> bool {
        matches!(self, Self::Rpc { code, .. } if *code == rsi_common::rpc::METHOD_NOT_FOUND)
    }
}

// #1380: the one line an operator sees when the daemon answers method-not-found
// or refuses a settings field by name.
fn rpc_error_text(code: &i32, message: &str) -> String {
    if let Some(field) = refused_config_field(message) {
        return unsupported_setting_line(field);
    }
    if *code != rsi_common::rpc::METHOD_NOT_FOUND {
        return format!("RPC error ({code}): {message}");
    }
    let method = message.strip_prefix("Method not found: ").unwrap_or("");
    unsupported_feature_line(method)
}

// #1380: the field of a `config_field_not_supported: field '<field>' is refused: ...` reply.
fn refused_config_field(message: &str) -> Option<&str> {
    let rest = message.strip_prefix("config_field_not_supported: field '")?;
    rest.split_once('\'').map(|(field, _)| field)
}

// #1380: a settings field name read as lower-case words.
fn unsupported_setting_line(field: &str) -> String {
    let words = field.replace(['_', '.'], " ");
    format!("This daemon does not support changing {words}.")
}

// #1380: a CamelCase method name read as lower-case words.
pub fn unsupported_feature_line(method: &str) -> String {
    let mut feature = String::new();
    for (index, ch) in method.chars().enumerate() {
        if ch.is_uppercase() && index > 0 {
            feature.push(' ');
        }
        feature.extend(ch.to_lowercase());
    }
    if feature.is_empty() {
        return "This daemon does not support this feature.".to_string();
    }
    format!("This daemon does not support {feature}.")
}

type RefusedMethods = std::collections::BTreeMap<PathBuf, std::collections::BTreeSet<String>>;

// #1380: methods a daemon answered with method-not-found, per socket. A
// background caller asks before it sends; a reconnect forgets them.
static REFUSED_METHODS: std::sync::Mutex<RefusedMethods> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

fn refused_methods_lock() -> std::sync::MutexGuard<'static, RefusedMethods> {
    REFUSED_METHODS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Whether `method` must not be asked of the daemon at `socket_path`. The
/// capabilities answer's `served_methods` wins when it came with a list (a
/// method not on it is refused); the refusals remembered above are the
/// fallback when there is none.
pub fn method_refused(socket_path: &Path, method: &str) -> bool {
    if let Some(listed) = crate::served_methods::method_listed(socket_path, method) {
        return !listed;
    }
    refused_methods_lock()
        .get(socket_path)
        .is_some_and(|methods| methods.contains(method))
}

pub fn forget_refused_methods(socket_path: &Path) {
    refused_methods_lock().remove(socket_path);
}

fn remember_refused_method(socket_path: &Path, method: &str) {
    refused_methods_lock()
        .entry(socket_path.to_path_buf())
        .or_default()
        .insert(method.to_string());
}

/// Operator pause strength returned by the daemon for a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OperatorPauseLevel {
    None,
    Soft,
    Hard,
}

/// Operator pause read model from `GetOperatorPause` (#1541). Older daemons
/// return only `pause_level`; the other fields default.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct OperatorPauseInfo {
    pub pause_level: OperatorPauseLevel,
    /// RFC3339 time the marker was last written.
    #[serde(default)]
    pub since: Option<String>,
    #[serde(default)]
    pub set_by: Option<String>,
    /// A manager succession is queued behind this pause.
    #[serde(default)]
    pub held_succession: bool,
}

impl OperatorPauseInfo {
    pub fn level_only(level: OperatorPauseLevel) -> Self {
        Self {
            pause_level: level,
            since: None,
            set_by: None,
            held_succession: false,
        }
    }

    /// Compact seat label: `HARD 7d` / `SOFT 2h`, plus ` HELD` while a
    /// succession waits. Empty when there is no pause.
    pub fn seat_label(&self, now: chrono::DateTime<chrono::Utc>) -> String {
        let level = match self.pause_level {
            OperatorPauseLevel::None => return String::new(),
            OperatorPauseLevel::Soft => "SOFT",
            OperatorPauseLevel::Hard => "HARD",
        };
        let mut label = level.to_string();
        if let Some(age) = self.age_label(now) {
            label.push(' ');
            label.push_str(&age);
        }
        if self.held_succession {
            label.push_str(" HELD");
        }
        label
    }

    /// `7d`, `3h`, `12m`, `5s` since the marker was written.
    pub fn age_label(&self, now: chrono::DateTime<chrono::Utc>) -> Option<String> {
        let since = chrono::DateTime::parse_from_rfc3339(self.since.as_deref()?).ok()?;
        let secs = (now - since.with_timezone(&chrono::Utc))
            .num_seconds()
            .max(0);
        Some(match secs {
            s if s >= 86_400 => format!("{}d", s / 86_400),
            s if s >= 3_600 => format!("{}h", s / 3_600),
            s if s >= 60 => format!("{}m", s / 60),
            s => format!("{s}s"),
        })
    }

    /// Sentence for the clear confirmation.
    pub fn describe(&self, now: chrono::DateTime<chrono::Utc>) -> String {
        let level = match self.pause_level {
            OperatorPauseLevel::None => "no",
            OperatorPauseLevel::Soft => "SOFT",
            OperatorPauseLevel::Hard => "HARD",
        };
        let mut text = format!("{level} operator pause");
        if let Some(by) = &self.set_by {
            text.push_str(&format!(" set by {by}"));
        }
        if let Some(age) = self.age_label(now) {
            text.push_str(&format!(" {age} ago"));
        }
        if self.held_succession {
            text.push_str("; a manager succession is held behind it");
        }
        text
    }
}

/// The data code of a keyed `ContinueSession` whose attempt was committed and
/// whose outcome the daemon cannot confirm.
pub const TURN_ATTEMPT_UNCERTAIN: &str = "turn_attempt_uncertain";

/// One target of a stop the daemon could not confirm
/// (`data.targets` of `provider_stop_unconfirmed` and `emergency_stop_unconfirmed`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct StopTargetView {
    #[serde(default)]
    pub session_id: Option<uuid::Uuid>,
    #[serde(default)]
    pub invocation_id: Option<uuid::Uuid>,
    pub state: String,
    pub reason: String,
}

/// One session the daemon kept unsettled at start-up, from
/// `startup_recovery_preserved_sessions` of a `GetHealthStatus` answer. An
/// interrupt of it makes the daemon check it again and settle it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreservedStartupSession {
    pub session_id: uuid::Uuid,
    /// Empty when the entry names none.
    pub reason: String,
}

/// Read `startup_recovery_preserved_sessions` from a raw `GetHealthStatus`
/// answer; the wire type has no such field. An absent key, a value that is no
/// list and an entry without a session id each name no session.
pub fn parse_preserved_startup_sessions(health: &Value) -> Vec<PreservedStartupSession> {
    let Some(entries) = health
        .get("startup_recovery_preserved_sessions")
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    entries
        .iter()
        .filter_map(|entry| {
            let session_id = entry.get("session_id")?.as_str()?.parse().ok()?;
            let reason = entry
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            Some(PreservedStartupSession { session_id, reason })
        })
        .collect()
}

/// Read `pending_question_publication_id` from a raw `GetSession` answer; the
/// wire type has no such field. An absent key, null and a value that is no
/// UUID each name no publication.
pub fn parse_pending_question_publication_id(session: &Value) -> Option<uuid::Uuid> {
    session
        .get("pending_question_publication_id")?
        .as_str()?
        .parse()
        .ok()
}

/// What a daemon that accepted an `AnswerQuestion` answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnswerQuestionOutcome {
    /// `{invocation_id, delivery: "uncertain", replayed}`: the attempt is
    /// recorded and its delivery is not known. `replayed` says the daemon
    /// already held this answer to this publication.
    Recorded {
        invocation_id: Option<uuid::Uuid>,
        replayed: bool,
    },
    /// A null answer: a daemon that does not bind an answer to a publication.
    OlderDaemon,
}

/// Decode the result of an accepted `AnswerQuestion`. Any result but null is
/// a recorded attempt: an invocation id that is absent or no UUID is None, and
/// a `replayed` that is absent or no boolean is false.
pub fn parse_answer_question_reply(reply: &Value) -> AnswerQuestionOutcome {
    if reply.is_null() {
        return AnswerQuestionOutcome::OlderDaemon;
    }
    AnswerQuestionOutcome::Recorded {
        invocation_id: reply
            .get("invocation_id")
            .and_then(Value::as_str)
            .and_then(|id| id.parse().ok()),
        replayed: reply
            .get("replayed")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    }
}

impl ClientError {
    /// The daemon may or may not have applied the request: the connection
    /// broke or no reply came in time. A keyed write retried after one must
    /// reuse its key; an answer of any kind (an RPC error included) is not this.
    pub fn outcome_unknown(&self) -> bool {
        outcome_unknown(self)
    }

    fn rpc_data(&self) -> Option<&Value> {
        match self {
            Self::Rpc {
                data: Some(data), ..
            } => Some(data),
            _ => None,
        }
    }

    /// `data.code` of a structured daemon error.
    pub fn data_code(&self) -> Option<&str> {
        self.rpc_data()?.get("code")?.as_str()
    }

    /// `data.detail` of a structured daemon error.
    pub fn data_detail(&self) -> Option<&str> {
        self.rpc_data()?.get("detail")?.as_str()
    }

    /// `data.pause_recorded`: Some(true) the operator pause is durable,
    /// Some(false) it was not written, None absent, null (the write was still
    /// pending at the deadline) or not a boolean.
    pub fn data_pause_recorded(&self) -> Option<bool> {
        self.rpc_data()?.get("pause_recorded")?.as_bool()
    }

    /// `data.invocation_id`; absent or not a UUID answers None.
    pub fn data_invocation_id(&self) -> Option<uuid::Uuid> {
        self.rpc_data()?
            .get("invocation_id")?
            .as_str()?
            .parse()
            .ok()
    }

    /// `data.replayed`; absent or not a boolean answers None.
    pub fn data_replayed(&self) -> Option<bool> {
        self.rpc_data()?.get("replayed")?.as_bool()
    }

    /// `data.targets`; absent, not a list, or any malformed entry answers None.
    pub fn data_targets(&self) -> Option<Vec<StopTargetView>> {
        serde_json::from_value(self.rpc_data()?.get("targets")?.clone()).ok()
    }

    /// The daemon committed a turn attempt and cannot say whether it ran.
    pub fn is_turn_attempt_uncertain(&self) -> bool {
        self.data_code() == Some(TURN_ATTEMPT_UNCERTAIN)
    }

    pub fn reclaim_prepared_retry_ms(&self) -> Option<u64> {
        let Self::Rpc {
            data: Some(data), ..
        } = self
        else {
            return None;
        };
        (data.get("kind")?.as_str()? == "sandbox_custody"
            && data.pointer("/error/code")?.as_str()? == "reclaim_prepared")
            .then(|| data.get("retry_after_ms")?.as_u64())
            .flatten()
            .map(|delay| delay.clamp(1, 10_000))
    }

    pub fn archive_cleanup_error(&self) -> Option<ArchiveCleanupErrorV1> {
        let Self::Rpc {
            data: Some(data), ..
        } = self
        else {
            return None;
        };
        let decoded: ArchiveCleanupErrorV1 = serde_json::from_value(data.clone()).ok()?;
        decoded.validate_wire().ok()?;
        Some(decoded)
    }

    /// #5433: the typed refusal of a `MoveIssue` (`issue_board_move_refused`).
    pub fn issue_board_move_refusal(
        &self,
    ) -> Option<rsi_common::issue_workspace::IssueBoardMoveRefusalV1> {
        let Self::Rpc {
            message,
            data: Some(data),
            ..
        } = self
        else {
            return None;
        };
        (message == "issue_board_move_refused")
            .then(|| serde_json::from_value(data.clone()).ok())
            .flatten()
    }

    /// Decode the bounded Issue-workspace error carried by a generic operator RPC.
    pub fn issue_workspace_error(&self) -> Option<IssueWorkspaceErrorV1> {
        let Self::Rpc {
            data: Some(data), ..
        } = self
        else {
            return None;
        };
        serde_json::from_value(data.clone()).ok()
    }
}

fn decode_sandbox_storage_report(value: Value) -> Result<SandboxBuildCacheReclaimReportWire> {
    serde_json::from_value::<SandboxBuildCacheReclaimReportWire>(value)?
        .validate_wire()
        .map_err(|error| ClientError::Protocol(error.to_string()))
}

fn decode_source_worktree_cohorts(value: Value) -> Result<Vec<SourceWorktreeCohortSummaryV1>> {
    serde_json::from_value::<Vec<SourceWorktreeCohortSummaryV1>>(value)?
        .into_iter()
        .map(|summary| summary.validate_wire().map_err(ClientError::Protocol))
        .collect()
}

fn decode_source_worktree_audit(value: Value) -> Result<SourceWorktreeCohortAuditV1> {
    serde_json::from_value::<SourceWorktreeCohortAuditV1>(value)?
        .validate_wire()
        .map_err(ClientError::Protocol)
}

fn decode_source_worktree_run(value: Value) -> Result<SourceWorktreeSettlementRunV1> {
    serde_json::from_value::<SourceWorktreeSettlementRunV1>(value)?
        .validate_wire()
        .map_err(ClientError::Protocol)
}

/// Only the socket resolved for this seed home may receive its key.
pub(crate) fn operator_home(socket: &Path) -> Option<PathBuf> {
    (socket == rsi_common::identity::resolve_socket_path()).then(rsi_common::identity::home)
}

pub fn operator_key_for_socket(
    socket: &Path,
) -> std::io::Result<Option<rsi_common::rpc::AgentTransportBearer>> {
    operator_home(socket)
        .as_deref()
        .map(|home| {
            rsi_common::rpc::operator_socket_id(home, socket)?;
            rsi_common::rpc::read_operator_key(home)
        })
        .transpose()
}

/// Async client for communicating with seedd over a Unix socket.
pub struct DaemonClient {
    socket_path: PathBuf,
    stream: Option<BufReader<UnixStream>>,
    /// Retain partial lines and read-ahead across a cancelled/timed-out read.
    response_buffer: Vec<u8>,
    next_id: AtomicI64,
    /// ID of a fire-and-forget request whose response has not been consumed.
    pending_response: Option<i64>,
    /// The transport-only session token. The operator's client never reads one
    /// from the environment: it is `None` unless a test sets it through
    /// [`DaemonClient::with_session_token`].
    session_token: Option<rsi_common::rpc::AgentTransportBearer>,
    operator_home: Option<PathBuf>,
    operator_key: Option<rsi_common::rpc::AgentTransportBearer>,
    /// Bumped when an `UpdateDaemonConfig` write starts and again when it
    /// ends, so a `GetDaemonConfig` read that overlapped a write is
    /// recognisable as possibly stale (#2882). See [`Self::config_write_epoch`].
    config_write_epoch: AtomicU64,
    /// #5795: set by a successful [`Self::connect`] and cleared by an explicit
    /// [`Self::disconnect`]. While set, a connection the daemon closed (its
    /// 120 s idle close, a restart, a deploy drain) is reopened by the next
    /// request instead of failing that request and every one after it.
    reconnect: bool,
    /// When the current connection last carried a request or a reply.
    last_used: Option<std::time::Instant>,
    /// Reopen before sending once the connection has been idle this long.
    idle_reopen_after: std::time::Duration,
    connect_timeout: std::time::Duration,
    /// A reopen that failed: the daemon is unavailable. The TUI takes it with
    /// [`Self::take_transport_loss`] and shows the lost-connection state.
    transport_loss: Option<String>,
}

/// #5795: reopen a connection idle this long before sending on it. The daemon
/// closes a connection idle for 120 s (`rsid` `handle_connection`); reopening
/// well before that means a request never races the close, so a write is
/// never left with an unknown outcome by an idle close.
pub const IDLE_REOPEN_AFTER: std::time::Duration = std::time::Duration::from_secs(60);

/// #6308: the explicit allowlist of read-only daemon methods a lost reply may
/// resend (#5795). A method is resent only when listed here; a name prefix
/// (`Get*`, `List*`) is never evidence of a read, because a verb that gains a
/// side effect would then be replayed unnoticed. Anything unlisted may change
/// state and is resent only when no byte of it reached the daemon (or, like
/// `QueueOperatorMessage`, when it carries an idempotency key the daemon
/// dedups on). Add a method here only after confirming the daemon handler
/// mutates nothing; `every_get_list_method_has_a_replay_decision` fails when
/// the client names a new `Get*`/`List*` method that is not decided.
const REPLAY_SAFE_READS: &[&str] = &[
    "GetArchiveCleanupStatus",
    "GetColdArchiveStatus",
    "GetColdSessionStorage",
    "GetConversation",
    "GetConversationsSince",
    "GetDaemonCapabilities",
    "GetDaemonConfig",
    "GetDaemonInfo",
    "GetDrainRestartStatus",
    "GetEfficiencyMetrics",
    "GetExternalReportSyncStatus",
    "GetFleetOverview",
    "GetGlobalDashboard",
    "GetGlobalManager",
    "GetGlobalManagerWorkspace",
    "GetHarnessKeys",
    "GetHarnessManager",
    "GetHarnessManagerPolicy",
    "GetHarnessManagerState",
    "GetHealthStatus",
    "GetHostTuning",
    "GetInitiative",
    "GetIssueBoard",
    "GetIssueInProject",
    "GetManagerNode",
    "GetManagerNodeWorkspace",
    "GetManagerTree",
    "GetModelControlStatus",
    "GetModelSegments",
    "GetOperatorPause",
    "GetOperatorRestart",
    "GetPortfolioNode",
    "GetProjectCodegraphIndexing",
    "GetProjectPythonPolicy",
    "GetProjectRollingSync",
    "GetProjectWorkflow",
    "GetRollingQueue",
    "GetSandboxStorageStatus",
    "GetSatelliteHostTuningGrants",
    "GetSatelliteInboundPolicy",
    "GetSatelliteScopeStatus",
    "GetSession",
    "GetSessionGitState",
    "GetSessionModelSwitchOptions",
    "GetSourceWorktreeSettlementRun",
    "GetTargetPoolStatus",
    "GetTopology",
    "GetTurnMetrics",
    "GetUsageStats",
    "GetWeeklyScorecard",
    "GetWorkflowDefinition",
    "GetWorkflowExecution",
    "GoalTreeGet",
    "GoalTreeRender",
    "ListArchivedSessions",
    "ListCanvas",
    "ListDeletedSessions",
    "ListEspGames",
    "ListFrictionRollup",
    "ListHarnessManagerEpics",
    "ListHarnessManagerScope",
    "ListHubSatelliteSessions",
    "ListInitiatives",
    "ListIssueDependencies",
    "ListIssueEventsV2",
    "ListIssueHandoffs",
    "ListIssuesPage",
    "ListLabels",
    "ListLegacyScratch",
    "ListManagerNodes",
    "ListOperatorEscalations",
    "ListOperatorMessages",
    "ListPortfolioNodes",
    "ListProjects",
    "ListSatellitePeers",
    "ListScheduledJobHolds",
    "ListScheduledJobs",
    "ListSessionChildren",
    "ListSessions",
    "ListSourceWorktreeCohorts",
    "ListSourceWorktreeSettlementRuns",
    "ListStaleManagerDecisions",
    "ListTags",
    "ListTopologies",
    "ListWorkflows",
    "MemorySearch",
    "MemoryStatus",
    "OperatorTodoList",
    "QueryMemory",
    "RemoteGetStatus",
    "ResolveSessionIdPrefix",
    "SeedMemoryList",
    "SeedMemoryShow",
];

/// A request object without the fields whose value is null: a field that is
/// not set is not sent, and the daemon's default for it applies.
fn without_unset_fields(mut params: Value) -> Value {
    if let Some(fields) = params.as_object_mut() {
        fields.retain(|_, value| !value.is_null());
    }
    params
}

/// `Get*`/`List*` methods the client calls that are deliberately NOT replayed
/// (empty today). Listing one here records the decision for the test.
#[cfg(test)]
const GET_LIST_NOT_REPLAYED: &[&str] = &[];

fn is_replay_safe_read(method: &str) -> bool {
    REPLAY_SAFE_READS.contains(&method)
}

/// #6308: the longest a connect to the daemon socket may take. A socket whose
/// listen backlog is full, or a daemon that never accepts, must not stall the
/// task that drives the UI; the caller gets `TimedOut` and the TUI shows the
/// lost connection.
pub const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Connect to `socket_path`, giving up after `timeout`. The one bounded connect
/// every TUI path to the daemon socket goes through (#1018, hub #6370): the
/// notification stream and the prompt processor use it too, never a bare
/// `UnixStream::connect`.
pub async fn connect_bounded(
    socket_path: &Path,
    timeout: std::time::Duration,
) -> Result<UnixStream> {
    connect_for_home(socket_path, timeout, operator_home(socket_path).as_deref()).await
}

pub(crate) async fn connect_for_home(
    socket_path: &Path,
    timeout: std::time::Duration,
    home: Option<&Path>,
) -> Result<UnixStream> {
    let check = || {
        home.map(|home| rsi_common::rpc::operator_socket_id(home, socket_path))
            .transpose()
            .map_err(|error| match error.kind() {
                std::io::ErrorKind::NotFound => ClientError::Io(error),
                _ => ClientError::OperatorSocket,
            })
    };
    let before = check()?;
    let stream = bound_connect(UnixStream::connect(socket_path), timeout).await?;
    // A restart can replace the socket during connect. Retry from scratch.
    if check()? != before {
        return Err(ClientError::OperatorSocket);
    }
    Ok(stream)
}

/// Await a connect, mapping a missed deadline to `TimedOut`.
async fn bound_connect<T>(
    connect: impl std::future::Future<Output = std::io::Result<T>>,
    timeout: std::time::Duration,
) -> Result<T> {
    match tokio::time::timeout(timeout, connect).await {
        Ok(connected) => Ok(connected?),
        Err(_) => Err(ClientError::Io(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            format!("connecting to the daemon socket timed out after {timeout:?}"),
        ))),
    }
}

/// A failure of the connection itself, not of the daemon's answer.
fn is_transport_error(error: &ClientError) -> bool {
    matches!(
        error,
        ClientError::Io(_) | ClientError::NotConnected | ClientError::ConnectionClosed
    )
}

/// A failure after which the daemon may or may not have applied the request:
/// the connection broke, no reply came in time, or the key or the socket was
/// refused after an earlier attempt of the same send may have been written (a
/// reopen after a lost reply, or a reply that said the key was rotated). A
/// keyed write retried after one must reuse its key. Neither key failure is a
/// transport error: `request_with_send_retry` never replays on them.
fn outcome_unknown(error: &ClientError) -> bool {
    is_transport_error(error)
        || matches!(
            error,
            ClientError::Timeout(_) | ClientError::OperatorKey | ClientError::OperatorSocket
        )
}

#[allow(clippy::too_many_arguments)]
pub fn launch_session_custom_provider_simple_params(
    query: &str,
    title: Option<&str>,
    working_dir: Option<&Path>,
    provider: SessionProvider,
    model: Option<&str>,
    system_prompt: Option<&str>,
    project_id: Option<uuid::Uuid>,
    openai_base_url: &str,
    custom_provider_id: uuid::Uuid,
    workflow_id: Option<uuid::Uuid>,
    effort: Option<&str>,
    tags: &[String],
    workflow_id_override: Option<uuid::Uuid>,
) -> Value {
    serde_json::json!({
        "query": query,
        "title": title,
        "working_dir": working_dir,
        "provider": provider,
        "model": model,
        "system_prompt": system_prompt,
        "project_id": project_id,
        "openai_base_url": openai_base_url,
        "custom_provider_id": custom_provider_id,
        "workflow_id": workflow_id,
        "effort": effort,
        "tags": tags,
        "workflow_id_override": workflow_id_override,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn launch_session_with_opts_params(
    query: &str,
    title: Option<&str>,
    working_dir: Option<&Path>,
    provider: SessionProvider,
    model: Option<&str>,
    system_prompt: Option<&str>,
    session_kind: Option<rsi_common::types::SessionKind>,
    project_id: Option<uuid::Uuid>,
    max_retries: Option<u8>,
    effort: Option<&str>,
    parent_id: Option<uuid::Uuid>,
    sandbox: Option<rsi_common::types::SandboxSpec>,
    tags: &[String],
    workflow_id: Option<uuid::Uuid>,
    workflow_id_override: Option<uuid::Uuid>,
    cli_access: Option<rsi_common::harness_tool_policy::CliAccessMode>,
) -> Value {
    let mut params = serde_json::json!({
        "query": query,
        "title": title,
        "working_dir": working_dir,
        "provider": provider,
        "model": model,
        "system_prompt": system_prompt,
        "session_kind": session_kind,
        "project_id": project_id,
        "max_retries": max_retries,
        "effort": effort,
        "parent_id": parent_id,
        "sandbox": sandbox,
        "tags": tags,
        "workflow_id": workflow_id,
        "workflow_id_override": workflow_id_override,
    });
    // #2758: only a requested access mode adds the operator-only policy, so a
    // plain launch keeps its exact wire form.
    if let Some(mode) = cli_access {
        params["tool_policy"] = serde_json::json!({ "cli_access": mode });
    }
    params
}

impl DaemonClient {
    /// Operator-only (#1406): write a clean bundle of this install's durable
    /// state (no history, no secrets) to the absolute `path`.
    ///
    /// # Errors
    ///
    /// Connection failures and the daemon's refusal.
    pub async fn export_portable_bundle(&mut self, path: &str, overwrite: bool) -> Result<Value> {
        self.request(
            "ExportPortableBundle",
            serde_json::json!({ "path": path, "overwrite": overwrite }),
        )
        .await
    }

    /// Operator-only (#1406): import a bundle into this daemon's database.
    /// `path_remaps` is a list of `{from, to}` project path prefixes.
    ///
    /// # Errors
    ///
    /// Connection failures and the daemon's refusal.
    pub async fn import_portable_bundle(
        &mut self,
        path: &str,
        merge: bool,
        path_remaps: Value,
        dry_run: bool,
    ) -> Result<Value> {
        self.request(
            "ImportPortableBundle",
            serde_json::json!({
                "path": path,
                "merge": merge,
                "path_remaps": path_remaps,
                "dry_run": dry_run,
            }),
        )
        .await
    }

    pub async fn list_canvas(
        &mut self,
        request: rsi_common::canvas::CanvasHistoryRequestV1,
    ) -> Result<rsi_common::canvas::CanvasHistoryPageV1> {
        Ok(serde_json::from_value(
            self.request("ListCanvas", serde_json::to_value(request)?)
                .await?,
        )?)
    }

    pub async fn delete_canvas(
        &mut self,
        request: rsi_common::canvas::CanvasDeleteRequestV1,
    ) -> Result<rsi_common::canvas::CanvasDeleteReceiptV1> {
        Ok(serde_json::from_value(
            self.request("DeleteCanvas", serde_json::to_value(request)?)
                .await?,
        )?)
    }

    /// Operator-only RSI Remote status (#1096).
    pub async fn remote_get_status(
        &mut self,
    ) -> Result<rsi_common::remote_control::RemoteStatusV1> {
        Ok(serde_json::from_value(
            self.request("RemoteGetStatus", Value::Null).await?,
        )?)
    }

    pub async fn remote_computer_projects(
        &mut self,
        peer_id: rsi_common::satellite::SatelliteUuidV1,
    ) -> Result<rsi_common::remote_relay_v2::RelayReadResponseV2> {
        use rsi_common::remote_relay_v2::{METHOD_RELAY_READ, RelayReadCallV2, RelayReadRequestV2};
        let request = RelayReadRequestV2 {
            peer_id,
            call: RelayReadCallV2::ListProjects {},
        };
        Ok(serde_json::from_value(
            self.request(METHOD_RELAY_READ, serde_json::to_value(request)?)
                .await?,
        )?)
    }

    /// Operator-only RSI Remote edit; also converges gateway and serve route.
    pub async fn remote_set_config(
        &mut self,
        request: rsi_common::remote_control::RemoteSetConfigRequestV1,
    ) -> Result<rsi_common::remote_control::RemoteStatusV1> {
        Ok(serde_json::from_value(
            self.request("RemoteSetConfig", serde_json::to_value(request)?)
                .await?,
        )?)
    }

    /// Operator-only (#1147): unrecorded scratch directories and whether each
    /// can be adopted now. Read-only.
    pub async fn list_legacy_scratch(
        &mut self,
    ) -> Result<rsi_common::scratch_adopt::ListLegacyScratchResponseV1> {
        Ok(serde_json::from_value(
            self.request("ListLegacyScratch", Value::Null).await?,
        )?)
    }

    /// Operator-only (#1147): record the chosen scratch directories so the
    /// daemon's reclaim pass may delete them later. Deletes nothing itself.
    pub async fn adopt_legacy_scratch(
        &mut self,
        paths: Vec<String>,
    ) -> Result<rsi_common::scratch_adopt::AdoptLegacyScratchResponseV1> {
        let params = rsi_common::scratch_adopt::AdoptLegacyScratchRequestV1 { paths };
        Ok(serde_json::from_value(
            self.request("AdoptLegacyScratch", serde_json::to_value(params)?)
                .await?,
        )?)
    }

    /// Read the hub-owned satellite registry. This never connects the TUI to a peer.
    pub async fn list_satellite_peers(&mut self) -> Result<SatelliteRegistryV1> {
        Ok(serde_json::from_value(
            self.request("ListSatellitePeers", Value::Null).await?,
        )?)
    }

    /// Apply a revision-fenced operator edit to one peer.
    pub async fn put_satellite_peer(&mut self, request: SatellitePutPeerRequestV1) -> Result<u64> {
        let response = self
            .request("PutSatellitePeer", serde_json::to_value(request)?)
            .await?;
        Ok(response["revision"]
            .as_u64()
            .ok_or_else(|| ClientError::Protocol("missing satellite revision".into()))?)
    }

    /// Replace one peer's operator-declared dispatch scope (#1017 slice 3).
    pub async fn put_satellite_peer_scope(
        &mut self,
        request: rsi_common::satellite_dispatch::SatellitePutScopeRequestV1,
    ) -> Result<u64> {
        let response = self
            .request("PutSatellitePeerScope", serde_json::to_value(request)?)
            .await?;
        Ok(response["revision"]
            .as_u64()
            .ok_or_else(|| ClientError::Protocol("missing satellite revision".into()))?)
    }

    /// Read this daemon's satellite-side inbound delivery policy.
    pub async fn get_satellite_inbound_policy(
        &mut self,
    ) -> Result<rsi_common::satellite_dispatch::SatelliteInboundPolicyV1> {
        Ok(serde_json::from_value(
            self.request("GetSatelliteInboundPolicy", Value::Null)
                .await?,
        )?)
    }

    pub async fn get_satellite_host_tuning_grants(
        &mut self,
    ) -> Result<rsi_common::satellite_host_tuning::SatelliteHostTuningGrantsV1> {
        Ok(serde_json::from_value(
            self.request(
                rsi_common::satellite_host_tuning::GET_SATELLITE_HOST_TUNING_GRANTS_METHOD,
                Value::Null,
            )
            .await?,
        )?)
    }

    /// Read this daemon's declared inbound scope with each entry resolved
    /// against the live sessions (#1928).
    pub async fn get_satellite_scope_status(
        &mut self,
    ) -> Result<rsi_common::satellite_dispatch::SatelliteScopeStatusV1> {
        Ok(serde_json::from_value(
            self.request("GetSatelliteScopeStatus", Value::Null).await?,
        )?)
    }

    /// Replace this daemon's satellite-side inbound delivery policy.
    pub async fn put_satellite_inbound_policy(
        &mut self,
        policy: rsi_common::satellite_dispatch::SatelliteInboundPolicyV1,
        host_tuning_edit: Option<rsi_common::satellite_host_tuning::SatelliteHostTuningEditV1>,
    ) -> Result<()> {
        self.request(
            "PutSatelliteInboundPolicy",
            serde_json::to_value(
                rsi_common::satellite_dispatch::PutSatelliteInboundPolicyRequestV1 {
                    policy,
                    host_tuning_edit,
                },
            )?,
        )
        .await?;
        Ok(())
    }

    /// Apply a revision-fenced operator edit to one local socket link.
    pub async fn put_satellite_link(&mut self, request: SatellitePutLinkRequestV1) -> Result<u64> {
        let response = self
            .request("PutSatelliteLink", serde_json::to_value(request)?)
            .await?;
        Ok(response["revision"]
            .as_u64()
            .ok_or_else(|| ClientError::Protocol("missing satellite revision".into()))?)
    }

    /// Probe a configured link without changing registry state.
    pub async fn probe_satellite_link(
        &mut self,
        request: SatelliteProbeLinkRequestV1,
    ) -> Result<SatelliteProbeLinkResultV1> {
        Ok(serde_json::from_value(
            self.request("ProbeSatelliteLink", serde_json::to_value(request)?)
                .await?,
        )?)
    }

    /// Read one bounded page of cached remote sessions from the hub.
    pub async fn list_hub_satellite_sessions(
        &mut self,
        request: SatelliteHubSessionsRequestV1,
    ) -> Result<SatelliteHubSessionsPageV1> {
        Ok(serde_json::from_value(
            self.request("ListHubSatelliteSessions", serde_json::to_value(request)?)
                .await?,
        )?)
    }

    pub fn new(socket_path: PathBuf) -> Self {
        Self {
            operator_home: operator_home(&socket_path),
            operator_key: None,
            socket_path,
            stream: None,
            response_buffer: Vec::new(),
            next_id: AtomicI64::new(1),
            pending_response: None,
            session_token: None,
            config_write_epoch: AtomicU64::new(0),
            reconnect: false,
            last_used: None,
            idle_reopen_after: IDLE_REOPEN_AFTER,
            connect_timeout: CONNECT_TIMEOUT,
            transport_loss: None,
        }
    }

    /// A test driver runs multiple isolated daemons outside its own home.
    #[cfg(any(test, feature = "test-support"))]
    pub fn for_test_daemon(home: &Path) -> Self {
        let mut client = Self::new(home.join(rsi_common::identity::SOCKET_FILENAME));
        client.operator_home = Some(home.to_owned());
        client
    }

    /// The driver's second connection must use the same isolated daemon.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn test_operator_home(&self) -> Option<PathBuf> {
        self.operator_home.clone()
    }

    /// Override [`IDLE_REOPEN_AFTER`] (tests use zero to force a reopen).
    #[must_use]
    pub fn with_idle_reopen_after(mut self, after: std::time::Duration) -> Self {
        self.idle_reopen_after = after;
        self
    }

    /// Override [`CONNECT_TIMEOUT`] (tests use a short bound).
    #[must_use]
    pub fn with_connect_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    /// #5795: the error of the last reopen that failed since this was last
    /// taken; `Some` means the daemon is unavailable, not just that one
    /// connection closed.
    pub fn take_transport_loss(&mut self) -> Option<String> {
        self.transport_loss.take()
    }

    /// A counter that changes whenever this client starts or finishes an
    /// `UpdateDaemonConfig` write. A config read whose epoch at request time
    /// differs from the epoch at apply time may have raced a write and must
    /// not overwrite the locally mirrored value (#2882).
    pub fn config_write_epoch(&self) -> u64 {
        self.config_write_epoch.load(Ordering::SeqCst)
    }

    /// Set the forwarded session token (tests only: nothing in the terminal
    /// calls this with a value, and [`DaemonClient::new`] reads no environment).
    #[must_use]
    pub fn with_session_token(mut self, token: Option<&str>) -> Self {
        self.session_token = token.filter(|value| !value.is_empty()).map(Into::into);
        self
    }

    /// True when requests carry a session token, i.e. this process is an agent
    /// session and the daemon will treat its calls as attributed.
    pub fn is_session_attributed(&self) -> bool {
        self.session_token.is_some()
    }

    pub fn default_socket_path() -> PathBuf {
        rsi_common::identity::resolve_socket_path()
    }

    /// Connect to the daemon socket.
    pub async fn connect(&mut self) -> Result<()> {
        let stream = connect_for_home(
            &self.socket_path,
            self.connect_timeout,
            self.operator_home.as_deref(),
        )
        .await?;
        self.drop_connection();
        if self.session_token.is_none() {
            self.operator_key = self
                .operator_home
                .as_deref()
                .map(rsi_common::rpc::read_operator_key)
                .transpose()
                .map_err(|_| ClientError::OperatorKey)?;
        }
        self.stream = Some(BufReader::new(stream));
        self.reconnect = true;
        self.last_used = Some(std::time::Instant::now());
        Ok(())
    }

    /// Open a fresh connection after the old one closed. A failure means the
    /// daemon is unavailable: it is recorded for [`Self::take_transport_loss`].
    async fn reopen(&mut self) -> Result<()> {
        self.connect().await.inspect_err(|error| {
            // The two operator-key notices are shown as they are: the banner
            // matches them whole, and the daemon is there, only unreachable
            // for this client.
            self.transport_loss = Some(match error {
                ClientError::OperatorKey | ClientError::OperatorSocket => error.to_string(),
                _ => format!("daemon unavailable: {error}"),
            });
        })?;
        // #1380: the daemon behind a reopened connection may be a replaced one
        // that serves what the old one refused: the refusals are asked again.
        // The `served_methods` list is read again by the next capabilities
        // read, which a transport loss starts (`App::mark_transport_lost`).
        forget_refused_methods(&self.socket_path);
        Ok(())
    }

    /// #5795: before sending, replace a connection that is gone (dropped after
    /// a transport error) or idle long enough that the daemon may be closing
    /// it. Never reopens after an explicit [`Self::disconnect`].
    async fn reopen_if_stale(&mut self) -> Result<()> {
        if !self.reconnect {
            return Ok(());
        }
        let stale = match (&self.stream, self.last_used) {
            (None, _) => true,
            (Some(_), Some(at)) => at.elapsed() >= self.idle_reopen_after,
            (Some(_), None) => false,
        };
        if stale {
            if let Some(id) = self.pending_response {
                tracing::debug!(
                    id,
                    "Dropping an idle connection's unread fire-and-forget reply"
                );
            }
            self.reopen().await?;
        }
        Ok(())
    }

    /// Forget the current connection after a transport error, keeping the
    /// permission to reopen it on the next request.
    fn drop_connection(&mut self) {
        self.stream = None;
        self.operator_key = None;
        self.response_buffer.clear();
        self.pending_response = None;
        self.last_used = None;
    }

    pub fn method_refused(&self, method: &str) -> bool {
        method_refused(&self.socket_path, method)
    }

    // #1380: answer a remembered refusal without sending the request again.
    fn refuse_if_remembered(&self, method: &str) -> Result<()> {
        if !self.method_refused(method) {
            return Ok(());
        }
        Err(ClientError::Rpc {
            code: rsi_common::rpc::METHOD_NOT_FOUND,
            message: format!("Method not found: {method}"),
            data: None,
        })
    }

    /// Get the socket path (for spawning independent connections).
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Check if connected.
    pub fn is_connected(&self) -> bool {
        self.stream.is_some()
    }

    /// PID of the daemon at the other end of the socket (`SO_PEERCRED`);
    /// `None` when disconnected or when the platform does not report it.
    pub fn peer_pid(&self) -> Option<u32> {
        let pid = self.stream.as_ref()?.get_ref().peer_cred().ok()?.pid()?;
        u32::try_from(pid).ok().filter(|pid| *pid > 0)
    }

    /// Disconnect from daemon. The client stays disconnected (requests fail
    /// `NotConnected`) until [`Self::connect`] runs again.
    pub fn disconnect(&mut self) {
        self.drop_connection();
        self.reconnect = false;
    }

    /// Send an RPC request and wait for the response.
    async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        self.request_with_send_retry(method, params, is_replay_safe_read(method))
            .await
    }

    /// #5795: every request survives a connection the daemon closed. A stale
    /// connection is replaced before sending; after a transport error the
    /// connection is dropped (so the next request reopens it) and the request
    /// is sent once more on a fresh connection when the daemon cannot have
    /// applied the first attempt (no byte of it was written), or when
    /// `replay_safe` (a read, or a write carrying an idempotency key). A write
    /// whose reply was lost is never resent: the caller sees the error.
    async fn request_with_send_retry(
        &mut self,
        method: &str,
        params: Value,
        replay_safe: bool,
    ) -> Result<Value> {
        self.reopen_if_stale().await?;
        let mut retried = false;
        loop {
            let (error, before_send) = match self.request_once(method, params.clone()).await {
                Ok(value) => return Ok(value),
                Err(failure) => failure,
            };
            if !is_transport_error(&error) {
                return Err(error);
            }
            self.drop_connection();
            if retried {
                // A fresh connection failed too: the daemon is going away.
                self.transport_loss = Some(format!("daemon unavailable: {error}"));
                return Err(error);
            }
            if !self.reconnect || !(before_send || replay_safe) {
                return Err(error);
            }
            tracing::info!(method, %error, before_send, "Reopening the daemon connection");
            self.reopen().await?;
            retried = true;
        }
    }

    /// Write one request line. On failure the flag says whether no byte of it
    /// was written, i.e. whether the daemon cannot have seen it.
    async fn write_request(
        &mut self,
        id: i64,
        method: &str,
        params: Value,
    ) -> std::result::Result<(), (ClientError, bool)> {
        let stream = self
            .stream
            .as_mut()
            .ok_or((ClientError::NotConnected, true))?;
        let request = RpcRequest {
            jsonrpc: "2.0".to_string(),
            id: Some(Value::Number(id.into())),
            method: method.to_string(),
            params,
            session_token: self.session_token.clone(),
            operator_key: self.operator_key.clone(),
        };

        let json = serde_json::to_string(&request).map_err(|e| (ClientError::Json(e), true))?;
        let bytes = format!("{}\n", json);
        let mut written = 0;
        while written < bytes.len() {
            match stream.get_mut().write(&bytes.as_bytes()[written..]).await {
                Ok(0) => {
                    return Err((
                        ClientError::Io(std::io::ErrorKind::WriteZero.into()),
                        written == 0,
                    ));
                }
                Ok(count) => written += count,
                Err(error) => return Err((ClientError::Io(error), written == 0)),
            }
        }
        stream
            .get_mut()
            .flush()
            .await
            .map_err(|e| (ClientError::Io(e), false))?;
        self.last_used = Some(std::time::Instant::now());
        Ok(())
    }

    async fn request_once(
        &mut self,
        method: &str,
        params: Value,
    ) -> std::result::Result<Value, (ClientError, bool)> {
        // Drain any pending fire-and-forget response first
        self.drain_pending().await.map_err(|e| (e, true))?;

        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.write_request(id, method, params).await?;

        let response = self.read_response(id).await.map_err(|e| (e, false))?;

        if let Some(error) = response.error {
            let mut message = error.message;
            if error.code == rsi_common::rpc::METHOD_NOT_FOUND {
                remember_refused_method(&self.socket_path, method);
                message = format!("Method not found: {method}");
            }
            return Err((
                ClientError::Rpc {
                    code: error.code,
                    message,
                    data: error.data,
                },
                false,
            ));
        }

        Ok(response.result.unwrap_or(Value::Null))
    }

    /// Send an RPC request without waiting for the response.
    /// The response is consumed lazily before the next `request()` call.
    /// Use for operations where the TUI doesn't need the result (launch, continue)
    /// to avoid blocking the render loop.
    /// #5795: like [`Self::request_with_send_retry`], it reopens a stale or
    /// closed connection and resends only a request no byte of which was
    /// written; it has no reply to lose.
    async fn fire_and_forget(&mut self, method: &str, params: Value) -> Result<()> {
        self.reopen_if_stale().await?;
        let mut retried = false;
        loop {
            // Drain any previous pending response first
            let sent = match self.drain_pending().await {
                Ok(()) => {
                    let id = self.next_id.fetch_add(1, Ordering::Relaxed);
                    self.write_request(id, method, params.clone())
                        .await
                        .map(|()| id)
                }
                Err(error) => Err((error, true)),
            };
            let (error, before_send) = match sent {
                Ok(id) => {
                    self.pending_response = Some(id);
                    return Ok(());
                }
                Err(failure) => failure,
            };
            if !is_transport_error(&error) {
                return Err(error);
            }
            self.drop_connection();
            if retried {
                self.transport_loss = Some(format!("daemon unavailable: {error}"));
                return Err(error);
            }
            if !self.reconnect || !before_send {
                return Err(error);
            }
            self.reopen().await?;
            retried = true;
        }
    }

    /// Consume a pending fire-and-forget response. Errors are logged, not propagated
    /// to the caller (since the original caller already returned).
    async fn drain_pending(&mut self) -> Result<()> {
        let Some(id) = self.pending_response else {
            return Ok(());
        };

        let response = self.read_response(id).await?;
        self.pending_response = None;
        if let Some(error) = response.error {
            tracing::warn!(
                "Fire-and-forget RPC error: {} (code {})",
                error.message,
                error.code
            );
        }

        Ok(())
    }

    async fn read_response(&mut self, id: i64) -> Result<RpcResponse> {
        let read = async {
            loop {
                let stream = self.stream.as_mut().ok_or(ClientError::NotConnected)?;
                // read_until is cancellation safe: bytes already consumed stay
                // in response_buffer, and the reader retains any read-ahead.
                let n = stream.read_until(b'\n', &mut self.response_buffer).await?;
                if n == 0 || self.response_buffer.last() != Some(&b'\n') {
                    return Err(ClientError::ConnectionClosed);
                }
                let response = serde_json::from_slice::<RpcResponse>(&self.response_buffer);
                self.response_buffer.clear();
                let response = response?;
                match response.id.as_ref().and_then(Value::as_i64) {
                    Some(response_id) if response_id == id => return Ok(response),
                    Some(response_id) if response_id < id => {
                        tracing::debug!(response_id, id, "Discarding late daemon reply");
                    }
                    _ => return Err(ClientError::Protocol("daemon reply id mismatch".into())),
                }
            }
        };
        let result = read.await;
        if let Ok(response) = &result
            && let Some(error) = &response.error
            && is_operator_key_refusal(&error.message)
        {
            // Reconnect on the next request. Never replay a write here.
            self.drop_connection();
            self.transport_loss = Some(OPERATOR_KEY_NOTICE.into());
            return Err(ClientError::OperatorKey);
        }
        match &result {
            Err(ClientError::Io(_) | ClientError::ConnectionClosed) => self.drop_connection(),
            Ok(_) => self.last_used = Some(std::time::Instant::now()),
            Err(_) => {}
        }
        result
    }

    async fn request_launch_session(&mut self, params: Value) -> Result<uuid::Uuid> {
        #[derive(serde::Deserialize)]
        struct LaunchSessionResult {
            session_id: uuid::Uuid,
        }

        let result = self.request("LaunchSession", params).await?;
        Ok(serde_json::from_value::<LaunchSessionResult>(result)?.session_id)
    }

    /// List all sessions.
    pub async fn list_sessions(&mut self) -> Result<Vec<Session>> {
        let result = self.request("ListSessions", Value::Null).await?;
        let sessions: Vec<Session> = serde_json::from_value(result)?;
        Ok(sessions)
    }

    /// #8753: the stored sessions whose id starts with `id_prefix`.
    pub async fn resolve_session_id_prefix(
        &mut self,
        id_prefix: &str,
    ) -> Result<ResolveSessionIdPrefixResultV1> {
        let result = self
            .request(
                "ResolveSessionIdPrefix",
                serde_json::json!({ "id_prefix": id_prefix }),
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// Get a specific session by ID.
    pub async fn get_session(&mut self, session_id: uuid::Uuid) -> Result<Session> {
        let result = self
            .request(
                "GetSession",
                serde_json::json!({ "session_id": session_id }),
            )
            .await?;
        let session: Session = serde_json::from_value(result)?;
        Ok(session)
    }

    /// `GetSession` with the publication id of the session's pending question,
    /// both from one answer, so the question and its id belong together.
    pub async fn get_session_with_question_publication(
        &mut self,
        session_id: uuid::Uuid,
    ) -> Result<(Session, Option<uuid::Uuid>)> {
        let result = self
            .request(
                "GetSession",
                serde_json::json!({ "session_id": session_id }),
            )
            .await?;
        let publication_id = parse_pending_question_publication_id(&result);
        let session: Session = serde_json::from_value(result)?;
        Ok((session, publication_id))
    }

    /// #6615: operator-only. Per-sandbox git state (ahead of `origin/rolling`,
    /// uncommitted, unpushed, landed) for every session with a live sandbox.
    pub async fn get_session_git_state(
        &mut self,
    ) -> Result<rsi_common::session_git_state::SessionGitStatesV1> {
        let result = self
            .request("GetSessionGitState", serde_json::json!({}))
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// Read the operator-appointed manager and its versioned scope.
    pub async fn get_harness_manager(
        &mut self,
        project_id: uuid::Uuid,
    ) -> Result<Option<rsi_common::harness_manager::HarnessManagerConfigV1>> {
        let result = self
            .request(
                "GetHarnessManager",
                serde_json::to_value(rsi_common::harness_manager::GetHarnessManagerRequestV1 {
                    project_id,
                })?,
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    pub async fn list_harness_manager_epics(
        &mut self,
        request: rsi_common::harness_manager::ListHarnessManagerEpicsRequestV1,
    ) -> Result<rsi_common::harness_manager::ListHarnessManagerEpicsResultV1> {
        let result = self
            .request("ListHarnessManagerEpics", serde_json::to_value(request)?)
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    pub async fn list_harness_manager_scope(
        &mut self,
        request: rsi_common::harness_manager::ListHarnessManagerScopeRequestV1,
    ) -> Result<rsi_common::harness_manager::ListHarnessManagerScopeResultV1> {
        let result = self
            .request("ListHarnessManagerScope", serde_json::to_value(request)?)
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// Replace the manager scope using the version observed by the operator.
    pub async fn configure_harness_manager(
        &mut self,
        request: rsi_common::harness_manager::ConfigureHarnessManagerRequestV1,
    ) -> Result<rsi_common::harness_manager::HarnessManagerConfigV1> {
        let result = self
            .request("ConfigureHarnessManager", serde_json::to_value(request)?)
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// Same call as `configure_harness_manager`, keeping what the save did
    /// to the saved policy (#1145).
    pub async fn configure_harness_manager_outcome(
        &mut self,
        request: rsi_common::harness_manager::ConfigureHarnessManagerRequestV1,
    ) -> Result<rsi_common::harness_manager::ConfigureHarnessManagerResultV1> {
        let result = self
            .request("ConfigureHarnessManager", serde_json::to_value(request)?)
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    pub async fn get_harness_manager_policy(
        &mut self,
        project_id: uuid::Uuid,
    ) -> Result<Option<rsi_common::harness_manager_v2::HarnessManagerPolicyConfigV2>> {
        let result = self
            .request(
                "GetHarnessManagerPolicy",
                serde_json::json!({"project_id": project_id}),
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }
    pub async fn configure_harness_manager_policy(
        &mut self,
        request: rsi_common::harness_manager_v2::ConfigureHarnessManagerPolicyRequestV2,
    ) -> Result<rsi_common::harness_manager_v2::HarnessManagerPolicyConfigV2> {
        let result = self
            .request(
                "ConfigureHarnessManagerPolicy",
                serde_json::to_value(request)?,
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }
    /// #2237: appoint a manager and save its policy in one atomic step.
    pub async fn configure_harness_manager_with_policy(
        &mut self,
        request: rsi_common::harness_manager_v2::ConfigureHarnessManagerWithPolicyRequestV2,
    ) -> Result<rsi_common::harness_manager_v2::ConfigureHarnessManagerWithPolicyResultV2> {
        let result = self
            .request(
                "ConfigureHarnessManagerWithPolicy",
                serde_json::to_value(request)?,
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }
    pub async fn get_harness_manager_state(
        &mut self,
        request: rsi_common::harness_manager_v2::GetHarnessManagerStateRequestV2,
    ) -> Result<rsi_common::harness_manager_v2::ManagerInspectionV2> {
        let result = self
            .request("GetHarnessManagerState", serde_json::to_value(request)?)
            .await?;
        Ok(serde_json::from_value(result)?)
    }
    pub async fn list_manager_nodes(
        &mut self,
        request: rsi_common::manager_nodes::ListManagerNodesRequestV1,
    ) -> Result<rsi_common::manager_nodes::ListManagerNodesResultV1> {
        let result = self
            .request("ListManagerNodes", serde_json::to_value(request)?)
            .await?;
        Ok(serde_json::from_value(result)?)
    }
    /// #890: operator-only manager tree snapshot page.
    pub async fn get_manager_tree(
        &mut self,
        request: rsi_common::manager_tree::GetManagerTreeRequestV1,
    ) -> Result<rsi_common::manager_tree::GetManagerTreeResultV1> {
        let result = self
            .request("GetManagerTree", serde_json::to_value(request)?)
            .await?;
        Ok(serde_json::from_value(result)?)
    }
    pub async fn get_manager_node(
        &mut self,
        request: rsi_common::manager_nodes::GetManagerNodeRequestV1,
    ) -> Result<Option<rsi_common::manager_nodes::ManagerNodeViewV1>> {
        let result = self
            .request("GetManagerNode", serde_json::to_value(request)?)
            .await?;
        Ok(serde_json::from_value(result)?)
    }
    pub async fn configure_manager_node(
        &mut self,
        request: rsi_common::manager_nodes::ConfigureManagerNodeRequestV1,
    ) -> Result<rsi_common::manager_nodes::ManagerNodeViewV1> {
        let result = self
            .request("ConfigureManagerNode", serde_json::to_value(request)?)
            .await?;
        Ok(serde_json::from_value(result)?)
    }
    pub async fn revoke_manager_node(
        &mut self,
        request: rsi_common::manager_nodes::RevokeManagerNodeRequestV1,
    ) -> Result<rsi_common::manager_nodes::ManagerNodeViewV1> {
        let result = self
            .request("RevokeManagerNode", serde_json::to_value(request)?)
            .await?;
        Ok(serde_json::from_value(result)?)
    }
    /// #2055: operator-only. Resolve (`dry_run`) or enqueue a session's branch
    /// on the rolling merge queue.
    pub async fn enqueue_rolling_queue_source(
        &mut self,
        params: &rsi_common::rolling_queue::EnqueueRollingQueueSourceParams,
    ) -> Result<rsi_common::rolling_queue::EnqueueRollingQueueSourceResponse> {
        let result = self
            .request("EnqueueRollingQueueSource", serde_json::to_value(params)?)
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// #2068: operator-only read of exactly these queue entries by id, however
    /// far back they sit.
    pub async fn get_rolling_queue_entries(
        &mut self,
        entry_ids: &[uuid::Uuid],
    ) -> Result<rsi_common::rolling_queue::RollingQueueResponse> {
        let result = self
            .request(
                "GetRollingQueue",
                serde_json::json!({ "entry_ids": entry_ids }),
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// Operator-only daemon identity, including cached local release detection.
    pub async fn get_daemon_info(&mut self) -> Result<rsi_common::agent_daemon_info::DaemonInfoV1> {
        let result = self.request("GetDaemonInfo", serde_json::json!({})).await?;
        Ok(serde_json::from_value(result)?)
    }

    /// #1122: operator-only quiet-point restart status, force and cancel.
    pub async fn get_operator_restart(
        &mut self,
    ) -> Result<rsi_common::operator_restart::OperatorRestartStatusV1> {
        let result = self
            .request("GetOperatorRestart", serde_json::json!({}))
            .await?;
        Ok(serde_json::from_value(result)?)
    }
    pub async fn force_operator_restart(
        &mut self,
    ) -> Result<rsi_common::operator_restart::OperatorRestartStatusV1> {
        let result = self
            .request("ForceOperatorRestart", serde_json::json!({}))
            .await?;
        Ok(serde_json::from_value(result)?)
    }
    pub async fn cancel_operator_restart(
        &mut self,
    ) -> Result<rsi_common::operator_restart::OperatorRestartStatusV1> {
        let result = self
            .request("CancelOperatorRestart", serde_json::json!({}))
            .await?;
        Ok(serde_json::from_value(result)?)
    }
    /// #872: operator-only global manager grant.
    pub async fn get_global_manager(
        &mut self,
    ) -> Result<Option<rsi_common::global_manager::GlobalManagerGrantV1>> {
        let result = self
            .request("GetGlobalManager", serde_json::json!({}))
            .await?;
        Ok(serde_json::from_value(result)?)
    }
    /// #1213: operator-only global manager workspace snapshot.
    pub async fn get_fleet_overview(&mut self) -> Result<rsi_common::fleet::FleetOverview> {
        let value = self
            .request("GetFleetOverview", serde_json::json!({}))
            .await?;
        serde_json::from_value(value).map_err(Into::into)
    }

    /// #3317: operator-only bounded global dashboard snapshot (#3316).
    pub async fn get_global_dashboard(
        &mut self,
        window: rsi_common::global_dashboard::DashboardWindow,
    ) -> Result<rsi_common::global_dashboard::GlobalDashboard> {
        let params = rsi_common::global_dashboard::GetGlobalDashboardParams { window };
        let value = self
            .request("GetGlobalDashboard", serde_json::to_value(params)?)
            .await?;
        serde_json::from_value(value).map_err(Into::into)
    }

    /// #5232: operator-only weekly scorecard (`GetWeeklyScorecard`).
    pub async fn get_weekly_scorecard(
        &mut self,
        params: &rsi_common::scorecard::GetWeeklyScorecardParams,
    ) -> Result<rsi_common::scorecard::WeeklyScorecard> {
        let value = self
            .request("GetWeeklyScorecard", serde_json::to_value(params)?)
            .await?;
        serde_json::from_value(value).map_err(Into::into)
    }

    pub async fn get_global_manager_workspace(
        &mut self,
    ) -> Result<rsi_common::global_manager::GlobalManagerWorkspaceV1> {
        let result = self
            .request("GetGlobalManagerWorkspace", serde_json::json!({}))
            .await?;
        Ok(serde_json::from_value(result)?)
    }
    /// #2502: operator-only Budget panel of a portfolio node (the global
    /// node when `node_id` is `None`).
    pub async fn get_global_manager_budget(
        &mut self,
        node_id: Option<uuid::Uuid>,
    ) -> Result<rsi_common::manager_budget::GlobalManagerBudgetV1> {
        let result = self
            .request(
                rsi_common::manager_budget::GET_GLOBAL_MANAGER_BUDGET,
                serde_json::to_value(
                    rsi_common::manager_budget::GetGlobalManagerBudgetRequestV1 { node_id },
                )?,
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }
    /// #1240: operator-only snapshot of any manager node.
    pub async fn get_manager_node_workspace(
        &mut self,
        node: rsi_common::manager_tier_routing::ManagerNodeRefV1,
    ) -> Result<rsi_common::manager_node_workspace::ManagerNodeWorkspaceV1> {
        let result = self
            .request(
                "GetManagerNodeWorkspace",
                serde_json::to_value(
                    rsi_common::manager_node_workspace::GetManagerNodeWorkspaceRequestV1 { node },
                )?,
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }
    pub async fn configure_global_manager(
        &mut self,
        request: rsi_common::global_manager::ConfigureGlobalManagerRequestV1,
    ) -> Result<rsi_common::global_manager::GlobalManagerGrantV1> {
        self.configure_global_manager_confirmed(request, false)
            .await
    }
    pub async fn configure_global_manager_confirmed(
        &mut self,
        request: rsi_common::global_manager::ConfigureGlobalManagerRequestV1,
        confirm_cap_reductions: bool,
    ) -> Result<rsi_common::global_manager::GlobalManagerGrantV1> {
        let result = self
            .request(
                "ConfigureGlobalManager",
                serde_json::to_value(rsi_common::portfolio_nodes::PortfolioCapConfirmation {
                    request,
                    confirm_cap_reductions,
                })?,
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }
    pub async fn revoke_global_manager(
        &mut self,
        request: rsi_common::global_manager::RevokeGlobalManagerRequestV1,
    ) -> Result<rsi_common::global_manager::GlobalManagerGrantV1> {
        let result = self
            .request("RevokeGlobalManager", serde_json::to_value(request)?)
            .await?;
        Ok(serde_json::from_value(result)?)
    }
    /// #1236: operator-only portfolio node list.
    pub async fn standing_directive_list(
        &mut self,
        request: rsi_common::standing_directives::StandingDirectiveListRequestV1,
    ) -> Result<rsi_common::standing_directives::StandingDirectiveListResultV1> {
        let result = self
            .request("StandingDirectiveList", serde_json::to_value(request)?)
            .await?;
        Ok(serde_json::from_value(result)?)
    }
    pub async fn standing_directive_set(
        &mut self,
        request: rsi_common::standing_directives::StandingDirectiveSetRequestV1,
    ) -> Result<rsi_common::standing_directives::StandingDirectiveWriteResultV1> {
        let result = self
            .request("StandingDirectiveSet", serde_json::to_value(request)?)
            .await?;
        Ok(serde_json::from_value(result)?)
    }
    pub async fn standing_directive_update(
        &mut self,
        request: rsi_common::standing_directives::StandingDirectiveUpdateRequestV1,
    ) -> Result<rsi_common::standing_directives::StandingDirectiveWriteResultV1> {
        let result = self
            .request("StandingDirectiveUpdate", serde_json::to_value(request)?)
            .await?;
        Ok(serde_json::from_value(result)?)
    }
    pub async fn standing_directive_clear(
        &mut self,
        directive_id: uuid::Uuid,
    ) -> Result<rsi_common::standing_directives::StandingDirectiveWriteResultV1> {
        let result = self
            .request(
                "StandingDirectiveClear",
                serde_json::json!({"directive_id": directive_id}),
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }
    /// #7217: operator-only topology variant registry.
    pub async fn topology_variant_list(
        &mut self,
        request: rsi_common::topology_experiment::TopologyVariantListRequestV1,
    ) -> Result<Vec<rsi_common::topology_experiment::TopologyVariantV1>> {
        let result = self
            .request("TopologyVariantList", serde_json::to_value(request)?)
            .await?;
        let list: rsi_common::topology_experiment::TopologyVariantListResultV1 =
            serde_json::from_value(result)?;
        Ok(list.variants)
    }
    pub async fn topology_variant_decide(
        &mut self,
        request: rsi_common::topology_experiment::TopologyVariantDecideRequestV1,
    ) -> Result<rsi_common::topology_experiment::TopologyVariantV1> {
        let result = self
            .request("TopologyVariantDecide", serde_json::to_value(request)?)
            .await?;
        let decided: rsi_common::topology_experiment::TopologyVariantDecideResultV1 =
            serde_json::from_value(result)?;
        Ok(decided.variant)
    }
    /// #7217 S2: operator-only experiment list (with guard readings) and control.
    pub async fn topology_experiment_list(
        &mut self,
        request: rsi_common::topology_experiment::TopologyExperimentListRequestV1,
    ) -> Result<rsi_common::topology_experiment::TopologyExperimentListResultV1> {
        let result = self
            .request("TopologyExperimentList", serde_json::to_value(request)?)
            .await?;
        Ok(serde_json::from_value(result)?)
    }
    pub async fn topology_experiment_control(
        &mut self,
        request: rsi_common::topology_experiment::TopologyExperimentControlRequestV1,
    ) -> Result<rsi_common::topology_experiment::TopologyExperimentV1> {
        let result = self
            .request("TopologyExperimentControl", serde_json::to_value(request)?)
            .await?;
        let done: rsi_common::topology_experiment::TopologyExperimentControlResultV1 =
            serde_json::from_value(result)?;
        Ok(done.experiment)
    }
    /// #7217 S3: operator-only outcome ledger of one experiment.
    pub async fn topology_experiment_ledger(
        &mut self,
        request: rsi_common::topology_experiment::TopologyExperimentLedgerRequestV1,
    ) -> Result<rsi_common::topology_experiment::TopologyExperimentLedgerV1> {
        let result = self
            .request("TopologyExperimentLedger", serde_json::to_value(request)?)
            .await?;
        Ok(serde_json::from_value(result)?)
    }
    pub async fn list_portfolio_nodes(
        &mut self,
        include_revoked: bool,
    ) -> Result<Vec<rsi_common::portfolio_nodes::PortfolioNodeV1>> {
        let result = self
            .request(
                "ListPortfolioNodes",
                serde_json::to_value(rsi_common::portfolio_nodes::ListPortfolioNodesRequestV1 {
                    include_revoked,
                })?,
            )
            .await?;
        let list: rsi_common::portfolio_nodes::ListPortfolioNodesResultV1 =
            serde_json::from_value(result)?;
        Ok(list.nodes)
    }
    pub async fn get_portfolio_node(
        &mut self,
        node_id: uuid::Uuid,
    ) -> Result<Option<rsi_common::portfolio_nodes::PortfolioNodeV1>> {
        let result = self
            .request(
                "GetPortfolioNode",
                serde_json::to_value(rsi_common::portfolio_nodes::GetPortfolioNodeRequestV1 {
                    node_id,
                })?,
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }
    pub async fn configure_portfolio_node(
        &mut self,
        request: rsi_common::portfolio_nodes::ConfigurePortfolioNodeRequestV1,
    ) -> Result<rsi_common::portfolio_nodes::PortfolioNodeV1> {
        self.configure_portfolio_node_confirmed(request, false)
            .await
    }
    pub async fn configure_portfolio_node_confirmed(
        &mut self,
        request: rsi_common::portfolio_nodes::ConfigurePortfolioNodeRequestV1,
        confirm_cap_reductions: bool,
    ) -> Result<rsi_common::portfolio_nodes::PortfolioNodeV1> {
        let result = self
            .request(
                "ConfigurePortfolioNode",
                serde_json::to_value(rsi_common::portfolio_nodes::PortfolioCapConfirmation {
                    request,
                    confirm_cap_reductions,
                })?,
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }
    /// #2103: add or remove launches on one node, CAS on its grant version.
    pub async fn configure_portfolio_node_launches(
        &mut self,
        request: rsi_common::portfolio_nodes::ConfigurePortfolioNodeLaunchesRequestV1,
        confirm_cap_reductions: bool,
    ) -> Result<rsi_common::portfolio_nodes::PortfolioNodeV1> {
        let result = self
            .request(
                "ConfigurePortfolioNodeLaunches",
                serde_json::to_value(rsi_common::portfolio_nodes::PortfolioCapConfirmation {
                    request,
                    confirm_cap_reductions,
                })?,
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }
    pub async fn revoke_portfolio_node(
        &mut self,
        request: rsi_common::portfolio_nodes::RevokePortfolioNodeRequestV1,
    ) -> Result<rsi_common::portfolio_nodes::PortfolioNodeV1> {
        let result = self
            .request("RevokePortfolioNode", serde_json::to_value(request)?)
            .await?;
        Ok(serde_json::from_value(result)?)
    }
    /// #1333: operator-only friction rollup (the andon).
    pub async fn list_friction_rollup(
        &mut self,
        request: rsi_common::friction::ListFrictionRollupRequestV1,
    ) -> Result<rsi_common::friction::ListFrictionRollupResultV1> {
        let result = self
            .request("ListFrictionRollup", serde_json::to_value(request)?)
            .await?;
        Ok(serde_json::from_value(result)?)
    }
    /// #1238: operator-only escalation queue and top-of-chain notices.
    /// #8743: `notices_after` pages the notices (`next_notices_after`).
    pub async fn list_operator_escalations(
        &mut self,
        include_closed: bool,
        undelivered_after: Option<String>,
        notices_after: Option<String>,
    ) -> Result<rsi_common::manager_tier_routing::ListOperatorEscalationsResultV1> {
        let result = self
            .request(
                "ListOperatorEscalations",
                serde_json::to_value(
                    rsi_common::manager_tier_routing::ListOperatorEscalationsRequestV1 {
                        include_closed,
                        undelivered_after,
                        notices_after,
                    },
                )?,
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }
    pub async fn rule_operator_escalation(
        &mut self,
        request: rsi_common::manager_tier_routing::RuleOperatorEscalationRequestV1,
    ) -> Result<rsi_common::manager_tier_routing::ManagerTierEscalationHopV1> {
        let result = self
            .request("RuleOperatorEscalation", serde_json::to_value(request)?)
            .await?;
        Ok(serde_json::from_value(result)?)
    }
    pub async fn acknowledge_operator_notice(
        &mut self,
        message_id: uuid::Uuid,
    ) -> Result<rsi_common::manager_tier_routing::OperatorNoticeV1> {
        let result = self
            .request(
                "AcknowledgeOperatorNotice",
                serde_json::to_value(
                    rsi_common::manager_tier_routing::AcknowledgeOperatorNoticeRequestV1 {
                        message_id,
                    },
                )?,
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }
    pub async fn answer_harness_manager_decision(
        &mut self,
        request: rsi_common::harness_manager_v2::AnswerHarnessManagerDecisionRequestV2,
    ) -> Result<serde_json::Value> {
        let result = self
            .request(
                "AnswerHarnessManagerDecision",
                serde_json::to_value(request)?,
            )
            .await?;
        Ok(result)
    }

    /// Operator-only (#1415): pending decision records that are stale.
    pub async fn list_stale_manager_decisions(
        &mut self,
        request: rsi_common::harness_manager_v2::ListStaleManagerDecisionsRequestV2,
    ) -> Result<rsi_common::harness_manager_v2::ListStaleManagerDecisionsResponseV2> {
        let result = self
            .request("ListStaleManagerDecisions", serde_json::to_value(request)?)
            .await?;
        Ok(serde_json::from_value(result)?)
    }
    /// Operator-only (#1415): archive (never delete) stale decision records.
    pub async fn archive_stale_manager_decisions(
        &mut self,
        request: rsi_common::harness_manager_v2::ArchiveStaleManagerDecisionsRequestV2,
    ) -> Result<rsi_common::harness_manager_v2::ArchiveStaleManagerDecisionsResponseV2> {
        let result = self
            .request(
                "ArchiveStaleManagerDecisions",
                serde_json::to_value(request)?,
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// Launch a new session (fire-and-forget).
    /// Sends the request without blocking on the response. The TUI discovers
    /// the new session via polling. Any daemon-side errors are logged when
    /// the response is drained before the next RPC call.
    #[allow(clippy::too_many_arguments)]
    pub async fn launch_session(
        &mut self,
        query: &str,
        working_dir: Option<&Path>,
        provider: SessionProvider,
        model: Option<&str>,
        system_prompt: Option<&str>,
        project_id: Option<uuid::Uuid>,
        workflow_id: Option<uuid::Uuid>,
        effort: Option<&str>,
        sandbox: Option<rsi_common::types::SandboxSpec>,
        tags: &[String],
        workflow_id_override: Option<uuid::Uuid>,
    ) -> Result<()> {
        let params = serde_json::json!({
            "query": query,
            "working_dir": working_dir,
            "provider": provider,
            "model": model,
            "system_prompt": system_prompt,
            "project_id": project_id,
            "workflow_id": workflow_id,
            "effort": effort,
            "sandbox": sandbox,
            "tags": tags,
            "workflow_id_override": workflow_id_override,
        });
        self.fire_and_forget("LaunchSession", params).await
    }

    /// Launch with inline OpenAI-compatible credentials and wait for the
    /// daemon's semantic response, returning its assigned session ID.
    #[allow(clippy::too_many_arguments)]
    pub async fn launch_session_custom_provider_response(
        &mut self,
        query: &str,
        title: Option<&str>,
        working_dir: Option<&Path>,
        provider: SessionProvider,
        model: Option<&str>,
        system_prompt: Option<&str>,
        project_id: Option<uuid::Uuid>,
        openai_base_url: &str,
        custom_provider_id: uuid::Uuid,
        workflow_id: Option<uuid::Uuid>,
        effort: Option<&str>,
        tags: &[String],
        workflow_id_override: Option<uuid::Uuid>,
    ) -> Result<uuid::Uuid> {
        let params = launch_session_custom_provider_simple_params(
            query,
            title,
            working_dir,
            provider,
            model,
            system_prompt,
            project_id,
            openai_base_url,
            custom_provider_id,
            workflow_id,
            effort,
            tags,
            workflow_id_override,
        );
        self.request_launch_session(params).await
    }

    pub async fn launch_session_params_response(&mut self, params: Value) -> Result<uuid::Uuid> {
        self.request_launch_session(params).await
    }

    /// Launch a new session with additional options (fire-and-forget).
    /// Supports system prompt and session kind parameters for specialized sessions.
    ///
    /// This carries the full `LaunchSessionParams` surface (including
    /// `workflow_id`). The response-bearing sibling below uses the identical
    /// payload for launch paths whose UI lifecycle depends on semantic daemon
    /// acceptance.
    #[allow(clippy::too_many_arguments)]
    pub async fn launch_session_with_opts(
        &mut self,
        query: &str,
        title: Option<&str>,
        working_dir: Option<&Path>,
        provider: SessionProvider,
        model: Option<&str>,
        system_prompt: Option<&str>,
        session_kind: Option<rsi_common::types::SessionKind>,
        project_id: Option<uuid::Uuid>,
        max_retries: Option<u8>,
        effort: Option<&str>,
        parent_id: Option<uuid::Uuid>,
        sandbox: Option<rsi_common::types::SandboxSpec>,
        tags: &[String],
        workflow_id: Option<uuid::Uuid>,
        workflow_id_override: Option<uuid::Uuid>,
    ) -> Result<()> {
        let params = launch_session_with_opts_params(
            query,
            title,
            working_dir,
            provider,
            model,
            system_prompt,
            session_kind,
            project_id,
            max_retries,
            effort,
            parent_id,
            sandbox,
            tags,
            workflow_id,
            workflow_id_override,
            None,
        );
        self.fire_and_forget("LaunchSession", params).await
    }

    /// Launch a session with the full option surface and wait for semantic
    /// daemon acceptance, returning the daemon-assigned session identity.
    #[allow(clippy::too_many_arguments)]
    pub async fn launch_session_with_opts_response(
        &mut self,
        query: &str,
        title: Option<&str>,
        working_dir: Option<&Path>,
        provider: SessionProvider,
        model: Option<&str>,
        system_prompt: Option<&str>,
        session_kind: Option<rsi_common::types::SessionKind>,
        project_id: Option<uuid::Uuid>,
        max_retries: Option<u8>,
        effort: Option<&str>,
        parent_id: Option<uuid::Uuid>,
        sandbox: Option<rsi_common::types::SandboxSpec>,
        tags: &[String],
        workflow_id: Option<uuid::Uuid>,
        workflow_id_override: Option<uuid::Uuid>,
    ) -> Result<uuid::Uuid> {
        self.launch_session_with_opts_access_response(
            query,
            title,
            working_dir,
            provider,
            model,
            system_prompt,
            session_kind,
            project_id,
            max_retries,
            effort,
            parent_id,
            sandbox,
            tags,
            workflow_id,
            workflow_id_override,
            None,
        )
        .await
    }

    /// Like [`Self::launch_session_with_opts_response`], plus the operator-only CLI
    /// access mode (#2758).
    #[allow(clippy::too_many_arguments)]
    pub async fn launch_session_with_opts_access_response(
        &mut self,
        query: &str,
        title: Option<&str>,
        working_dir: Option<&Path>,
        provider: SessionProvider,
        model: Option<&str>,
        system_prompt: Option<&str>,
        session_kind: Option<rsi_common::types::SessionKind>,
        project_id: Option<uuid::Uuid>,
        max_retries: Option<u8>,
        effort: Option<&str>,
        parent_id: Option<uuid::Uuid>,
        sandbox: Option<rsi_common::types::SandboxSpec>,
        tags: &[String],
        workflow_id: Option<uuid::Uuid>,
        workflow_id_override: Option<uuid::Uuid>,
        cli_access: Option<rsi_common::harness_tool_policy::CliAccessMode>,
    ) -> Result<uuid::Uuid> {
        let params = launch_session_with_opts_params(
            query,
            title,
            working_dir,
            provider,
            model,
            system_prompt,
            session_kind,
            project_id,
            max_retries,
            effort,
            parent_id,
            sandbox,
            tags,
            workflow_id,
            workflow_id_override,
            cli_access,
        );
        self.request_launch_session(params).await
    }

    /// Interrupt a running session with the legacy HARD operator pause.
    pub async fn interrupt_session(&mut self, session_id: uuid::Uuid) -> Result<()> {
        self.interrupt_session_with_pause(session_id, true).await
    }

    /// Interrupt a running session and persist the requested operator pause strength.
    pub async fn interrupt_session_with_pause(
        &mut self,
        session_id: uuid::Uuid,
        hard: bool,
    ) -> Result<()> {
        self.request(
            "InterruptSession",
            serde_json::json!({ "session_id": session_id, "pause_level": if hard { "hard" } else { "soft" } }),
        )
        .await?;
        Ok(())
    }

    /// Read one persisted operator pause marker.
    pub async fn get_operator_pause(
        &mut self,
        session_id: uuid::Uuid,
    ) -> Result<OperatorPauseLevel> {
        Ok(self.get_operator_pause_info(session_id).await?.pause_level)
    }

    /// Read one operator pause marker with its age, setter and held succession.
    pub async fn get_operator_pause_info(
        &mut self,
        session_id: uuid::Uuid,
    ) -> Result<OperatorPauseInfo> {
        let response = self
            .request(
                "GetOperatorPause",
                serde_json::json!({ "session_id": session_id }),
            )
            .await?;
        Ok(serde_json::from_value(response)?)
    }

    /// Downgrade or clear a persisted operator pause marker.
    pub async fn set_operator_pause(
        &mut self,
        session_id: uuid::Uuid,
        pause_level: OperatorPauseLevel,
    ) -> Result<(uuid::Uuid, OperatorPauseLevel)> {
        let response = self
            .request(
                "SetOperatorPause",
                serde_json::json!({ "session_id": session_id, "pause_level": pause_level }),
            )
            .await?;
        let effective = response
            .get("session_id")
            .and_then(|value| value.as_str())
            .and_then(|value| uuid::Uuid::parse_str(value).ok())
            .unwrap_or(session_id);
        Ok((
            effective,
            serde_json::from_value(response["pause_level"].clone())?,
        ))
    }

    /// Delete a session from the daemon.
    pub async fn delete_session(&mut self, session_id: uuid::Uuid) -> Result<()> {
        self.request(
            "DeleteSession",
            serde_json::json!({ "session_id": session_id }),
        )
        .await?;
        Ok(())
    }

    /// Archive a session (soft delete — hides from list, preserves data).
    pub async fn archive_session(
        &mut self,
        session_id: uuid::Uuid,
    ) -> Result<ArchiveSessionResultV1> {
        let value = self
            .request(
                "ArchiveSession",
                serde_json::json!({ "session_id": session_id }),
            )
            .await?;
        let result: ArchiveSessionResultV1 = serde_json::from_value(value)?;
        result.validate_wire().map_err(ClientError::Protocol)?;
        Ok(result)
    }

    pub async fn get_archive_cleanup_status(
        &mut self,
        session_id: uuid::Uuid,
    ) -> Result<ArchiveCleanupStatusV1> {
        let value = self
            .request(
                "GetArchiveCleanupStatus",
                serde_json::json!({ "session_id": session_id }),
            )
            .await?;
        let status: ArchiveCleanupStatusV1 = serde_json::from_value(value)?;
        status.validate_wire().map_err(ClientError::Protocol)?;
        Ok(status)
    }

    /// Set or clear an active session's auto-archive-on-completion flag.
    pub async fn mark_pending_archive(
        &mut self,
        session_id: uuid::Uuid,
        pending: bool,
    ) -> Result<()> {
        self.request(
            "MarkPendingArchive",
            serde_json::json!({ "session_id": session_id, "pending": pending }),
        )
        .await?;
        Ok(())
    }

    /// Toggle pin state of a session. Returns the new pinned_at value (None = unpinned).
    /// The daemon always sends `pinned_at`, a time or null. An answer without
    /// it, or with any other value, does not say which state the session is
    /// in: that is an error, never read as unpinned.
    pub async fn toggle_pin(&mut self, session_id: uuid::Uuid) -> Result<Option<String>> {
        let result = self
            .request("TogglePin", serde_json::json!({ "session_id": session_id }))
            .await?;
        match result.get("pinned_at") {
            Some(Value::String(pinned_at)) => Ok(Some(pinned_at.clone())),
            Some(Value::Null) => Ok(None),
            Some(_) => Err(ClientError::Protocol(
                "the daemon's answer does not say whether the session is pinned (pinned_at is neither a time nor null)"
                    .to_string(),
            )),
            None => Err(ClientError::Protocol(
                "the daemon's answer does not say whether the session is pinned (no pinned_at field)"
                    .to_string(),
            )),
        }
    }

    /// Toggle auto-rotation disabled state. Returns the new rotation_disabled_at value.
    pub async fn toggle_rotation_disabled(
        &mut self,
        session_id: uuid::Uuid,
    ) -> Result<Option<String>> {
        let result = self
            .request(
                "ToggleRotationDisabled",
                serde_json::json!({ "session_id": session_id }),
            )
            .await?;
        Ok(result
            .get("rotation_disabled_at")
            .and_then(|v| v.as_str())
            .map(String::from))
    }

    /// Update a session's project assignment.
    pub async fn update_session_project(
        &mut self,
        session_id: uuid::Uuid,
        project_id: Option<uuid::Uuid>,
    ) -> Result<()> {
        self.request(
            "UpdateSessionProject",
            serde_json::json!({
                "session_id": session_id,
                "project_id": project_id,
            }),
        )
        .await?;
        Ok(())
    }

    /// Update a session's workflow assignment.
    pub async fn update_session_workflow(
        &mut self,
        session_id: uuid::Uuid,
        workflow_id: Option<uuid::Uuid>,
    ) -> Result<()> {
        self.request(
            "UpdateSessionWorkflow",
            serde_json::json!({
                "session_id": session_id,
                "workflow_id": workflow_id,
            }),
        )
        .await?;
        Ok(())
    }

    /// Update a session's rating on the 1–10 scale. `None` clears it.
    pub async fn update_session_rating(
        &mut self,
        session_id: uuid::Uuid,
        rating: Option<i16>,
    ) -> Result<()> {
        self.request(
            "UpdateSessionRating",
            serde_json::json!({
                "session_id": session_id,
                "rating": rating,
            }),
        )
        .await?;
        Ok(())
    }

    /// Update a session's title. The daemon answers `{ok: true}` once the
    /// title is stored; an answer of `ok: false` is an error, so a title the
    /// daemon did not store never reads as renamed. So is an answer without
    /// `ok`, or with one that is no true or false: it does not say whether
    /// the title was stored.
    pub async fn update_session_title(
        &mut self,
        session_id: uuid::Uuid,
        title: &str,
    ) -> Result<()> {
        let reply = self
            .request(
                "UpdateSessionTitle",
                serde_json::json!({
                    "session_id": session_id,
                    "title": title,
                }),
            )
            .await?;
        match reply.get("ok") {
            Some(Value::Bool(true)) => Ok(()),
            Some(Value::Bool(false)) => Err(ClientError::Protocol(
                "the daemon did not store the title (ok: false)".to_string(),
            )),
            Some(_) => Err(ClientError::Protocol(
                "the daemon's answer does not say whether the title was stored (ok is neither true nor false)"
                    .to_string(),
            )),
            None => Err(ClientError::Protocol(
                "the daemon's answer does not say whether the title was stored (no ok field)"
                    .to_string(),
            )),
        }
    }

    /// Update a session's description.
    pub async fn update_session_description(
        &mut self,
        session_id: uuid::Uuid,
        description: &str,
    ) -> Result<()> {
        self.request(
            "UpdateSessionDescription",
            serde_json::json!({
                "session_id": session_id,
                "description": description,
            }),
        )
        .await?;
        Ok(())
    }

    /// Update a session's active task context.
    pub async fn update_active_task(
        &mut self,
        session_id: uuid::Uuid,
        active_task: Option<&str>,
    ) -> Result<()> {
        self.request(
            "UpdateActiveTask",
            serde_json::json!({
                "session_id": session_id,
                "active_task": active_task,
            }),
        )
        .await?;
        Ok(())
    }

    /// Trigger context rotation on a running session (fire-and-forget).
    pub async fn rotate_session(&mut self, session_id: uuid::Uuid) -> Result<()> {
        self.fire_and_forget(
            "RotateSession",
            serde_json::json!({ "session_id": session_id }),
        )
        .await
    }

    /// #1176 operator-only: abandon a blocked rotation to a fresh replacement.
    pub async fn abandon_blocked_rotation(
        &mut self,
        params: rsi_common::rpc::AbandonBlockedRotationParams,
    ) -> Result<rsi_common::rpc::AbandonBlockedRotationResult> {
        Ok(serde_json::from_value(
            self.request("AbandonBlockedRotation", serde_json::to_value(params)?)
                .await?,
        )?)
    }

    /// #2750 operator-only: replace a failed manager seat with a successor on
    /// another provider.
    pub async fn reseat_harness_manager(
        &mut self,
        params: rsi_common::manager_reseat::ReseatHarnessManagerParams,
    ) -> Result<rsi_common::manager_reseat::ReseatHarnessManagerResult> {
        Ok(serde_json::from_value(
            self.request("ReseatHarnessManager", serde_json::to_value(params)?)
                .await?,
        )?)
    }

    /// List archived sessions, optionally filtered by project.
    pub async fn list_archived_sessions(
        &mut self,
        project_id: Option<uuid::Uuid>,
    ) -> Result<Vec<Session>> {
        let params = match project_id {
            Some(pid) => serde_json::json!({ "project_id": pid }),
            None => serde_json::json!({}),
        };
        let result = self.request("ListArchivedSessions", params).await?;
        let sessions: Vec<Session> = serde_json::from_value(result)?;
        Ok(sessions)
    }

    /// Unarchive a session (restore to Completed status).
    pub async fn unarchive_session(&mut self, session_id: uuid::Uuid) -> Result<Session> {
        let result = self
            .request(
                "UnarchiveSession",
                serde_json::json!({ "session_id": session_id }),
            )
            .await?;
        let session: Session = serde_json::from_value(result)?;
        Ok(session)
    }

    /// List deleted (trash) sessions, optionally filtered by project.
    pub async fn list_deleted_sessions(
        &mut self,
        project_id: Option<uuid::Uuid>,
    ) -> Result<Vec<Session>> {
        let params = match project_id {
            Some(pid) => serde_json::json!({ "project_id": pid }),
            None => serde_json::json!({}),
        };
        let result = self.request("ListDeletedSessions", params).await?;
        let sessions: Vec<Session> = serde_json::from_value(result)?;
        Ok(sessions)
    }

    /// Restore a session from trash (set status back to Completed).
    pub async fn undelete_session(&mut self, session_id: uuid::Uuid) -> Result<Session> {
        let result = self
            .request(
                "UndeleteSession",
                serde_json::json!({ "session_id": session_id }),
            )
            .await?;
        let session: Session = serde_json::from_value(result)?;
        Ok(session)
    }

    /// Permanently purge a session from trash (hard delete).
    pub async fn purge_session(&mut self, session_id: uuid::Uuid) -> Result<()> {
        self.request(
            "PurgeSession",
            serde_json::json!({ "session_id": session_id }),
        )
        .await?;
        Ok(())
    }

    /// Answer the question `publication_id` names and wait for the daemon's
    /// reply. A refusal is the RPC error with its `data.code`.
    ///
    /// The request is not replay-safe: it is sent again, once and on a fresh
    /// connection, only when no byte of the first attempt was written. A
    /// request whose reply was lost comes back as the transport error.
    pub async fn answer_question(
        &mut self,
        session_id: uuid::Uuid,
        response_text: String,
        publication_id: uuid::Uuid,
    ) -> Result<AnswerQuestionOutcome> {
        let params = serde_json::json!({
            "session_id": session_id,
            "response_text": response_text,
            "publication_id": publication_id,
        });
        let reply = self
            .request_with_send_retry("AnswerQuestion", params, false)
            .await?;
        Ok(parse_answer_question_reply(&reply))
    }

    /// Continue a completed/interrupted session with a follow-up query.
    /// Uses request/response so daemon errors surface to the caller.
    ///
    /// #5801: the send carries the caller's durable `idempotency_key`. The
    /// caller (the App) keeps the key across a transport error or a timeout
    /// ([`ClientError::outcome_unknown`]) and passes the same key again for the
    /// same send, so the daemon applies it once. The client holds no key: a
    /// reconnect builds a new client, and the key must outlive it.
    pub async fn continue_session(
        &mut self,
        session_id: uuid::Uuid,
        query: &str,
        idempotency_key: uuid::Uuid,
    ) -> Result<()> {
        self.request_with_send_retry(
            "ContinueSession",
            serde_json::json!({
                "session_id": session_id,
                "query": query,
                "idempotency_key": idempotency_key.to_string(),
            }),
            true,
        )
        .await?;
        Ok(())
    }

    pub async fn queue_operator_message(
        &mut self,
        session_id: uuid::Uuid,
        content: &str,
        idempotency_key: uuid::Uuid,
    ) -> Result<OperatorMessageView> {
        let response = self.request_with_send_retry("QueueOperatorMessage", serde_json::json!({
            "session_id": session_id, "content": content, "idempotency_key": idempotency_key.to_string(),
        }), true).await?;
        Ok(serde_json::from_value(response)?)
    }

    /// Fetch what the session-detail model/effort picker needs: the current
    /// tuple, the invocation fence, the allowlist and any queued switch.
    pub async fn get_session_model_switch_options(
        &mut self,
        session_id: uuid::Uuid,
    ) -> Result<rsi_common::rpc::SessionModelSwitchOptions> {
        let response = self
            .request(
                "GetSessionModelSwitchOptions",
                serde_json::json!({"session_id": session_id}),
            )
            .await?;
        Ok(serde_json::from_value(response)?)
    }

    /// Queue a model/effort switch for the session's next turn. `new_effort`
    /// of `None` selects the model's own default effort.
    pub async fn queue_session_model_update(
        &mut self,
        session_id: uuid::Uuid,
        expected_model_invocation_id: uuid::Uuid,
        new_model: &str,
        new_effort: Option<&str>,
        idempotency_key: uuid::Uuid,
    ) -> Result<Value> {
        self.request(
            "QueueSessionModelUpdate",
            serde_json::json!({
                "session_id": session_id,
                "expected_model_invocation_id": expected_model_invocation_id,
                "new_model": new_model,
                "new_effort": new_effort,
                "idempotency_key": idempotency_key.to_string(),
            }),
        )
        .await
    }

    pub async fn list_operator_messages(
        &mut self,
        session_id: uuid::Uuid,
    ) -> Result<Vec<OperatorMessageView>> {
        let response = self
            .request(
                "ListOperatorMessages",
                serde_json::json!({"session_id": session_id}),
            )
            .await?;
        Ok(serde_json::from_value(response)?)
    }

    pub async fn edit_operator_message(
        &mut self,
        message_id: uuid::Uuid,
        content: &str,
    ) -> Result<OperatorMessageView> {
        let response = self
            .request(
                "EditOperatorMessage",
                serde_json::json!({"message_id": message_id, "content": content}),
            )
            .await?;
        Ok(serde_json::from_value(response)?)
    }

    pub async fn withdraw_operator_message(
        &mut self,
        message_id: uuid::Uuid,
    ) -> Result<OperatorMessageView> {
        let response = self
            .request(
                "WithdrawOperatorMessage",
                serde_json::json!({"message_id": message_id}),
            )
            .await?;
        Ok(serde_json::from_value(response)?)
    }

    pub async fn interrupt_session_now(&mut self, session_id: uuid::Uuid) -> Result<()> {
        self.request(
            "InterruptSessionNow",
            serde_json::json!({
                "session_id": session_id, "confirmation": "INTERRUPT NOW",
            }),
        )
        .await?;
        Ok(())
    }

    pub async fn restart_daemon_drain(&mut self) -> Result<Value> {
        self.request("RestartDaemonDrain", serde_json::json!({}))
            .await
    }

    pub async fn get_drain_restart_status(&mut self) -> Result<Value> {
        self.request("GetDrainRestartStatus", serde_json::json!({}))
            .await
    }

    /// Get model segments for a session (for rendering switch dividers).
    pub async fn get_model_segments(
        &mut self,
        session_id: uuid::Uuid,
    ) -> Result<Vec<rsi_common::types::ModelSegment>> {
        let result = self
            .request(
                "GetModelSegments",
                serde_json::json!({ "session_id": session_id }),
            )
            .await?;
        let segments: Vec<rsi_common::types::ModelSegment> = serde_json::from_value(result)?;
        Ok(segments)
    }

    /// #2384: operator-only. Where a session's event rows live (`live`, `cold`
    /// or `restored`), for the "cold storage" badge.
    pub async fn get_cold_session_storage(
        &mut self,
        session_id: uuid::Uuid,
    ) -> Result<rsi_common::cold_storage::ColdSessionStorageV1> {
        let result = self
            .request(
                "GetColdSessionStorage",
                serde_json::json!({ "session_id": session_id }),
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// #2384: operator-only. Put a cold session's rows back into the live
    /// database. `already_hot` is success.
    pub async fn restore_cold_session(
        &mut self,
        session_id: uuid::Uuid,
    ) -> Result<rsi_common::cold_storage::ColdRestoreReceiptV1> {
        let result = self
            .request(
                "RestoreColdSession",
                serde_json::json!({ "session_id": session_id }),
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// #2384: operator-only. The cold-storage archive's status for Settings.
    pub async fn get_cold_archive_status(
        &mut self,
    ) -> Result<rsi_common::cold_storage::ColdArchiveStatusV1> {
        let result = self
            .request("GetColdArchiveStatus", serde_json::json!({}))
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// #2384: operator-only. Start an archive pass in the background (`stage`,
    /// `verify`; `move` and `compact` are refused until they exist).
    pub async fn run_cold_archive_now(
        &mut self,
        mode: &str,
    ) -> Result<rsi_common::cold_storage::ColdRunStartedV1> {
        let result = self
            .request("RunColdArchiveNow", serde_json::json!({ "mode": mode }))
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// #3789: operator-only. The external harness-report import status.
    pub async fn get_external_report_sync_status(
        &mut self,
    ) -> Result<rsi_common::external_report::SyncStatusV1> {
        let result = self
            .request("GetExternalReportSyncStatus", serde_json::json!({}))
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// #3789: operator-only. Run one external report import pass now.
    pub async fn sync_external_reports_now(
        &mut self,
    ) -> Result<rsi_common::external_report::SyncStatusV1> {
        let result = self
            .request("SyncExternalReportsNow", serde_json::json!({}))
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// `SeedMemoryList` (operator-only, #9598): the seed's memory items. A
    /// field of `params` that is not set is left out of the request, so the
    /// daemon's own default applies.
    ///
    /// # Errors
    ///
    /// Returns the transport or daemon RPC error.
    pub async fn seed_memory_list(
        &mut self,
        params: &rsi_common::seed_memory::SeedMemoryListParams,
    ) -> Result<rsi_common::seed_memory::SeedMemoryListResult> {
        let params = without_unset_fields(serde_json::to_value(params)?);
        let result = self.request("SeedMemoryList", params).await?;
        Ok(serde_json::from_value(result)?)
    }

    /// `SeedMemoryShow` (operator-only, #9598): one memory item, whatever its
    /// state, and whether the daemon holds it as expired.
    ///
    /// # Errors
    ///
    /// Returns the transport or daemon RPC error.
    pub async fn seed_memory_show(
        &mut self,
        id: uuid::Uuid,
    ) -> Result<rsi_common::seed_memory::SeedMemoryShowResult> {
        let params = rsi_common::seed_memory::SeedMemoryShowParams { id };
        let result = self
            .request("SeedMemoryShow", serde_json::to_value(params)?)
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// `SeedMemoryCorrect` (operator-only, #9598): put a new verified operator
    /// item in the place of an active one. A kind or scope that is not set is
    /// left out of the request: the daemon keeps the target's. The request is
    /// a write: after a lost answer it is not sent again
    /// ([`ClientError::outcome_unknown`]).
    ///
    /// # Errors
    ///
    /// Returns the transport or daemon RPC error.
    pub async fn seed_memory_correct(
        &mut self,
        params: &rsi_common::seed_memory::SeedMemoryCorrectParams,
    ) -> Result<rsi_common::seed_memory::SeedMemoryCorrectResult> {
        let params = without_unset_fields(serde_json::to_value(params)?);
        let result = self.request("SeedMemoryCorrect", params).await?;
        Ok(serde_json::from_value(result)?)
    }

    /// `SeedMemoryDelete` (operator-only, #9598): erase an item's text and
    /// leave a stub. The request is a write: after a lost answer it is not
    /// sent again ([`ClientError::outcome_unknown`]).
    ///
    /// # Errors
    ///
    /// Returns the transport or daemon RPC error.
    pub async fn seed_memory_delete(
        &mut self,
        id: uuid::Uuid,
    ) -> Result<rsi_common::seed_memory::SeedMemoryDeleteResult> {
        let params = rsi_common::seed_memory::SeedMemoryDeleteParams { id };
        let result = self
            .request("SeedMemoryDelete", serde_json::to_value(params)?)
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// `SeedMemoryNote` (#9598): store a new memory item. A field of `params`
    /// that is not set is left out of the request. The request is a write:
    /// after a lost answer it is not sent again
    /// ([`ClientError::outcome_unknown`]).
    ///
    /// # Errors
    ///
    /// Returns the transport or daemon RPC error.
    pub async fn seed_memory_note(
        &mut self,
        params: &rsi_common::seed_memory::SeedMemoryNoteParams,
    ) -> Result<rsi_common::seed_memory::SeedMemoryNoteResult> {
        let params = without_unset_fields(serde_json::to_value(params)?);
        let result = self.request("SeedMemoryNote", params).await?;
        Ok(serde_json::from_value(result)?)
    }

    /// Get the lifetime usage aggregate for the Settings -> Stats category,
    /// optionally scoped to a single project (tab-scoped filter, D1).
    ///
    /// # Errors
    /// Returns an error if the daemon RPC call fails or the response body
    /// doesn't deserialize into `UsageStats`.
    pub async fn get_usage_stats(
        &mut self,
        project_id: Option<uuid::Uuid>,
    ) -> Result<rsi_common::types::UsageStats> {
        let result = self
            .request(
                "GetUsageStats",
                serde_json::json!({ "project_id": project_id }),
            )
            .await?;
        let stats: rsi_common::types::UsageStats = serde_json::from_value(result)?;
        Ok(stats)
    }

    /// Get today's (UTC) efficiency metrics (operator-only
    /// `GetEfficiencyMetrics`), day-grouped, for Settings -> Stats.
    ///
    /// # Errors
    /// Returns an error if the daemon RPC call fails or the response body
    /// doesn't deserialize.
    pub async fn get_efficiency_metrics_today(
        &mut self,
    ) -> Result<rsi_common::rpc::EfficiencyMetricsResponse> {
        let from = chrono::Utc::now()
            .date_naive()
            .and_hms_opt(0, 0, 0)
            .map(|start| start.and_utc())
            .unwrap_or_else(chrono::Utc::now);
        let params = rsi_common::rpc::GetEfficiencyMetricsParams {
            from,
            to: from + chrono::Duration::days(1),
            group_by: rsi_common::rpc::EfficiencyMetricsGroupBy::Day,
        };
        let result = self
            .request("GetEfficiencyMetrics", serde_json::to_value(params)?)
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    pub async fn get_model_control_status(
        &mut self,
        recent_limit: Option<u32>,
    ) -> Result<rsi_common::model_control::ModelControlStatusReport> {
        let result = self
            .request(
                "GetModelControlStatus",
                serde_json::json!({ "recent_limit": recent_limit.unwrap_or(8) }),
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    pub async fn update_model_control_policy(
        &mut self,
        mode: rsi_common::model_control::ModelControlMode,
        interrupt_active: bool,
    ) -> Result<rsi_common::model_control::ModelControlPolicyUpdateReport> {
        let result = self
            .request(
                "UpdateModelControlPolicy",
                serde_json::json!({
                    "mode": mode,
                    "interrupt_active": interrupt_active
                }),
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// Sibling wrapper around the SAME `UpdateModelControlPolicy` daemon RPC
    /// as `update_model_control_policy`, but replaces the full budget-policy
    /// list instead of touching the breaker mode. Callers pass the CURRENT
    /// mode through unchanged (read from
    /// `app.cached_model_control_status.mode`) so this call has no side
    /// effect on the breaker mode — only on policies. `interrupt_active` is
    /// always `false` here: a budget-policy edit is not an emergency-stop
    /// action and must never interrupt running sessions as a side effect.
    pub async fn update_model_budget_policies(
        &mut self,
        mode: rsi_common::model_control::ModelControlMode,
        policies: Vec<rsi_common::model_control::ModelBudgetPolicy>,
    ) -> Result<rsi_common::model_control::ModelControlPolicyUpdateReport> {
        let result = self
            .request(
                "UpdateModelControlPolicy",
                serde_json::json!({
                    "mode": mode,
                    "interrupt_active": false,
                    "replace_policies": true,
                    "policies": policies
                }),
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// `ListProviderCredentials` (#694 K1b) — secret-free per-slot metadata
    /// for every `ProviderCredentialSlot`, plus the current
    /// `vault.env_compat`/`vault.check_ttl_secs` settings.
    ///
    /// # Errors
    ///
    /// Returns the transport or daemon RPC error (secret-free).
    pub async fn list_provider_credentials(
        &mut self,
    ) -> Result<rsi_common::provider_credentials::ListProviderCredentialsResult> {
        let result = self
            .request(
                rsi_common::provider_credentials::METHOD_LIST,
                serde_json::Value::Null,
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    pub async fn list_provider_accounts(
        &mut self,
    ) -> Result<rsi_common::provider_accounts::ListProviderAccountsResult> {
        let result = self
            .request(
                rsi_common::provider_accounts::METHOD_LIST,
                serde_json::Value::Null,
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    pub async fn add_provider_account(
        &mut self,
        params: rsi_common::provider_accounts::AddProviderAccountParams,
    ) -> Result<()> {
        self.request(
            rsi_common::provider_accounts::METHOD_ADD,
            serde_json::to_value(params)?,
        )
        .await?;
        Ok(())
    }

    pub async fn update_provider_account(
        &mut self,
        params: rsi_common::provider_accounts::UpdateProviderAccountParams,
    ) -> Result<()> {
        self.request(
            rsi_common::provider_accounts::METHOD_UPDATE,
            serde_json::to_value(params)?,
        )
        .await?;
        Ok(())
    }

    /// Clear the selected provider's old plan-window telemetry after switching accounts.
    ///
    /// # Errors
    /// Returns the transport or daemon RPC error.
    pub async fn clear_provider_usage_hold(
        &mut self,
        provider: rsi_common::types::SessionProvider,
        account: Option<uuid::Uuid>,
    ) -> Result<()> {
        self.request(
            "ClearProviderUsageHold",
            serde_json::to_value(rsi_common::rpc::ClearProviderUsageHoldParams {
                provider,
                account: account.map(|id| id.to_string()),
            })?,
        )
        .await?;
        Ok(())
    }

    /// `GetProviderLoginState` (operator-only, #2753): the cached CLI login
    /// state of `claude` and `codex` on the daemon host (state, method, check
    /// time and the host-side remedy).
    ///
    /// # Errors
    ///
    /// Returns the transport or daemon RPC error.
    pub async fn get_provider_login_state(
        &mut self,
    ) -> Result<rsi_common::provider_login::ProviderLoginStateResultV1> {
        let result = self
            .request(
                rsi_common::provider_login::METHOD_GET,
                serde_json::Value::Null,
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// `RefreshProviderLoginState` (operator-only, #2753): probe both CLIs now
    /// and return the new state.
    ///
    /// # Errors
    ///
    /// Returns the transport or daemon RPC error.
    pub async fn refresh_provider_login_state(
        &mut self,
    ) -> Result<rsi_common::provider_login::ProviderLoginStateResultV1> {
        let result = self
            .request(
                rsi_common::provider_login::METHOD_REFRESH,
                serde_json::Value::Null,
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// `GetProviderContractState` (operator-only, #2755): the cached CLI
    /// contract canary result of `claude` and `codex` on the daemon host
    /// (state, reason code, CLI version, check time) and the two settings.
    ///
    /// # Errors
    ///
    /// Returns the transport or daemon RPC error.
    pub async fn get_provider_contract_state(
        &mut self,
    ) -> Result<rsi_common::provider_contract::ProviderContractStateResultV1> {
        let result = self
            .request(
                rsi_common::provider_contract::METHOD_GET,
                serde_json::Value::Null,
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// `RefreshProviderContractState` (operator-only, #2755): run the canary
    /// for both CLIs now and return the new state.
    ///
    /// # Errors
    ///
    /// Returns the transport or daemon RPC error.
    pub async fn refresh_provider_contract_state(
        &mut self,
    ) -> Result<rsi_common::provider_contract::ProviderContractStateResultV1> {
        let result = self
            .request(
                rsi_common::provider_contract::METHOD_REFRESH,
                serde_json::Value::Null,
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// `OperatorTodoList` (operator-only, #1747): every open to-do item plus
    /// the items closed at or after `closed_since` (the catch-up view).
    ///
    /// # Errors
    ///
    /// Returns the transport or daemon RPC error.
    pub async fn list_operator_todos(
        &mut self,
        closed_since: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<rsi_common::operator_todos::OperatorTodoListResultV1> {
        let params = rsi_common::operator_todos::OperatorTodoListRequestV1 { closed_since };
        let result = self
            .request("OperatorTodoList", serde_json::to_value(params)?)
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// `OperatorTodoClose` (operator-only, #1747): mark one item done or
    /// dismissed.
    ///
    /// # Errors
    ///
    /// Returns the transport or daemon RPC error.
    pub async fn close_operator_todo(
        &mut self,
        todo_id: uuid::Uuid,
        status: rsi_common::operator_todos::OperatorTodoStatusV1,
    ) -> Result<rsi_common::operator_todos::OperatorTodoV1> {
        self.close_operator_todo_with_evidence(todo_id, status, None, false)
            .await
    }

    /// `OperatorTodoClose` with the operator's `note` and whether the
    /// operator's own process `observed` the thing being done (#6018: `seed todo
    /// run` after every command exited 0).
    ///
    /// # Errors
    ///
    /// Returns the transport or daemon RPC error.
    pub async fn close_operator_todo_with_evidence(
        &mut self,
        todo_id: uuid::Uuid,
        status: rsi_common::operator_todos::OperatorTodoStatusV1,
        note: Option<String>,
        observed: bool,
    ) -> Result<rsi_common::operator_todos::OperatorTodoV1> {
        let params = rsi_common::operator_todos::OperatorTodoCloseRequestV1 {
            todo_id,
            status,
            note,
            observed,
        };
        let result = self
            .request("OperatorTodoClose", serde_json::to_value(params)?)
            .await?;
        let closed: rsi_common::operator_todos::OperatorTodoCloseResultV1 =
            serde_json::from_value(result)?;
        Ok(closed.todo)
    }

    /// `OperatorTodoNote` (operator-only, #6018): record `note` on an item that
    /// stays open.
    ///
    /// # Errors
    ///
    /// Returns the transport or daemon RPC error.
    pub async fn note_operator_todo(
        &mut self,
        todo_id: uuid::Uuid,
        note: String,
    ) -> Result<rsi_common::operator_todos::OperatorTodoV1> {
        let params = rsi_common::operator_todos::OperatorTodoNoteRequestV1 { todo_id, note };
        let result = self
            .request("OperatorTodoNote", serde_json::to_value(params)?)
            .await?;
        let noted: rsi_common::operator_todos::OperatorTodoNoteResultV1 =
            serde_json::from_value(result)?;
        Ok(noted.todo)
    }

    /// `OperatorTodoReopen` (operator-only, #2950): undo the operator's own
    /// close of `todo_id` inside the undo window. The reopened item is a new
    /// open row; the result carries it.
    ///
    /// # Errors
    ///
    /// Returns the transport or daemon RPC error.
    pub async fn reopen_operator_todo(
        &mut self,
        todo_id: uuid::Uuid,
    ) -> Result<rsi_common::operator_todos::OperatorTodoV1> {
        let params = rsi_common::operator_todos::OperatorTodoReopenRequestV1 { todo_id };
        let result = self
            .request("OperatorTodoReopen", serde_json::to_value(params)?)
            .await?;
        let reopened: rsi_common::operator_todos::OperatorTodoReopenResultV1 =
            serde_json::from_value(result)?;
        Ok(reopened.todo)
    }

    /// `ListMcpServers` — metadata-only server definitions and credentials.
    ///
    /// # Errors
    ///
    /// Returns the transport or daemon RPC error (secret-free).
    pub async fn list_mcp_servers(&mut self) -> Result<rsi_common::mcp::ListMcpServersResult> {
        let result = self
            .request(rsi_common::mcp::METHOD_LIST, serde_json::Value::Null)
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    pub async fn review_mcp_tool_catalog(
        &mut self,
        params: rsi_common::mcp::ReviewMcpToolCatalogParams,
    ) -> Result<Option<rsi_common::mcp::McpToolCatalogProposal>> {
        let result = self
            .request(
                rsi_common::mcp::METHOD_REVIEW_TOOL_CATALOG,
                serde_json::to_value(params)?,
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// `UpsertMcpServer` — create or replace one nonsecret server definition.
    ///
    /// # Errors
    ///
    /// Returns the transport or daemon RPC error.
    pub async fn upsert_mcp_server(
        &mut self,
        server: rsi_common::mcp::McpServerDefinition,
    ) -> Result<()> {
        self.request(
            rsi_common::mcp::METHOD_UPSERT,
            serde_json::to_value(rsi_common::mcp::UpsertMcpServerParams { server })?,
        )
        .await?;
        Ok(())
    }

    /// `SetMcpServerEnabled` — explicitly enable or disable a definition.
    ///
    /// # Errors
    ///
    /// Returns the transport or daemon RPC error.
    pub async fn set_mcp_server_enabled(&mut self, id: String, enabled: bool) -> Result<()> {
        self.request(
            rsi_common::mcp::METHOD_SET_ENABLED,
            serde_json::to_value(rsi_common::mcp::SetMcpServerEnabledParams { id, enabled })?,
        )
        .await?;
        Ok(())
    }

    /// `SetMcpServerSecret` — store the server credential. The secret is moved
    /// directly into the request and never copied by the TUI.
    ///
    /// # Errors
    ///
    /// Returns the transport or daemon RPC error (secret-free).
    pub async fn set_mcp_server_secret(
        &mut self,
        id: String,
        secret: crate::types::McpSecretString,
    ) -> Result<rsi_common::mcp::McpCredentialMetadata> {
        let secret = secret.into_exposed();
        let result = self
            .request(
                rsi_common::mcp::METHOD_SET_SECRET,
                serde_json::json!({ "id": id, "secret": secret }),
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// `RotateMcpServerSecret` — replace the server credential.
    ///
    /// # Errors
    ///
    /// Returns the transport or daemon RPC error (secret-free).
    pub async fn rotate_mcp_server_secret(
        &mut self,
        id: String,
        secret: crate::types::McpSecretString,
    ) -> Result<rsi_common::mcp::McpCredentialMetadata> {
        let secret = secret.into_exposed();
        let result = self
            .request(
                rsi_common::mcp::METHOD_ROTATE_SECRET,
                serde_json::json!({ "id": id, "secret": secret }),
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// `ClearMcpServerSecret` — clear the credential and retain its tombstone.
    ///
    /// # Errors
    ///
    /// Returns the transport or daemon RPC error.
    pub async fn clear_mcp_server_secret(
        &mut self,
        id: String,
    ) -> Result<rsi_common::mcp::McpCredentialMetadata> {
        let result = self
            .request(
                rsi_common::mcp::METHOD_CLEAR_SECRET,
                serde_json::to_value(rsi_common::mcp::McpServerIdParams { id })?,
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// `ListProjectMcpServers` (#7516) — the read-only scan of what every
    /// project root declares, with each candidate's approval state.
    ///
    /// # Errors
    ///
    /// Returns the transport or daemon RPC error.
    pub async fn list_project_mcp_servers(
        &mut self,
    ) -> Result<rsi_common::mcp_project::ListProjectMcpServersResult> {
        let result = self
            .request(
                rsi_common::mcp_project::METHOD_LIST,
                serde_json::Value::Null,
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// `ApproveProjectMcpServer` (#7516) — approve the exact definition with
    /// `fingerprint` for one project. The daemon refuses when the project no
    /// longer declares it.
    ///
    /// # Errors
    ///
    /// Returns the transport or daemon RPC error.
    pub async fn approve_project_mcp_server(
        &mut self,
        params: rsi_common::mcp_project::ApproveProjectMcpServerParams,
    ) -> Result<rsi_common::mcp_project::ProjectMcpServerSummary> {
        let result = self
            .request(
                rsi_common::mcp_project::METHOD_APPROVE,
                serde_json::to_value(params)?,
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// `RevokeProjectMcpServerApproval` (#7516) — withdraw one project's
    /// approval of a server name; the server stops until it is approved again.
    ///
    /// # Errors
    ///
    /// Returns the transport or daemon RPC error.
    pub async fn revoke_project_mcp_server_approval(
        &mut self,
        params: rsi_common::mcp_project::RevokeProjectMcpServerParams,
    ) -> Result<rsi_common::mcp_project::RevokeProjectMcpServerResult> {
        let result = self
            .request(
                rsi_common::mcp_project::METHOD_REVOKE,
                serde_json::to_value(params)?,
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// #7646: ForgetProjectMcpServerApproval.
    ///
    /// # Errors
    ///
    /// Returns the transport or daemon RPC error.
    pub async fn forget_project_mcp_server_approval(
        &mut self,
        params: rsi_common::mcp_project::ForgetProjectMcpServerParams,
    ) -> Result<rsi_common::mcp_project::ForgetProjectMcpServerResult> {
        let result = self
            .request(
                rsi_common::mcp_project::METHOD_FORGET,
                serde_json::to_value(params)?,
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// #7646: PruneProjectMcpApprovals.
    ///
    /// # Errors
    ///
    /// Returns the transport or daemon RPC error.
    pub async fn prune_project_mcp_approvals(
        &mut self,
    ) -> Result<rsi_common::mcp_project::PruneProjectMcpApprovalsResult> {
        let result = self
            .request(
                rsi_common::mcp_project::METHOD_PRUNE,
                serde_json::Value::Null,
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// #7646: ResetProjectMcpApprovals.
    ///
    /// # Errors
    ///
    /// Returns the transport or daemon RPC error.
    pub async fn reset_project_mcp_approvals(
        &mut self,
    ) -> Result<rsi_common::mcp_project::ResetProjectMcpApprovalsResult> {
        let result = self
            .request(
                rsi_common::mcp_project::METHOD_RESET,
                serde_json::Value::Null,
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// `ListCustomProviders` (hub #3039) — the daemon's custom providers,
    /// key metadata only.
    ///
    /// # Errors
    ///
    /// Returns the transport or daemon RPC error.
    pub async fn list_custom_providers(
        &mut self,
    ) -> Result<rsi_common::operator_config::ListCustomProvidersResult> {
        let result = self
            .request(
                rsi_common::operator_config::METHOD_LIST_CUSTOM_PROVIDERS,
                Value::Null,
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// `PutCustomProvider` — create or replace one provider. A key in
    /// `params.api_key` goes to the daemon vault and is never returned.
    ///
    /// # Errors
    ///
    /// Returns the transport or daemon RPC error (secret-free).
    pub async fn put_custom_provider(
        &mut self,
        params: rsi_common::operator_config::PutCustomProviderParams,
    ) -> Result<rsi_common::operator_config::CustomProviderSummary> {
        let result = self
            .request(
                rsi_common::operator_config::METHOD_PUT_CUSTOM_PROVIDER,
                serde_json::to_value(params)?,
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// `DeleteCustomProvider` — remove a provider and its vault key.
    ///
    /// # Errors
    ///
    /// Returns the transport or daemon RPC error.
    pub async fn delete_custom_provider(
        &mut self,
        id: uuid::Uuid,
    ) -> Result<rsi_common::operator_config::DeleteCustomProviderResult> {
        let result = self
            .request(
                rsi_common::operator_config::METHOD_DELETE_CUSTOM_PROVIDER,
                serde_json::to_value(rsi_common::operator_config::CustomProviderIdParams { id })?,
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// `SetCustomProviderRoute` — run a daemon model role against a custom
    /// provider (`Some(id)`) or detach it (`None`). The daemon resolves the
    /// key itself.
    ///
    /// # Errors
    ///
    /// Returns the transport or daemon RPC error.
    pub async fn set_custom_provider_route(
        &mut self,
        role: rsi_common::operator_config::CustomProviderRole,
        id: Option<uuid::Uuid>,
    ) -> Result<rsi_common::operator_config::CustomProviderRouteResult> {
        let result = self
            .request(
                rsi_common::operator_config::METHOD_SET_CUSTOM_PROVIDER_ROUTE,
                serde_json::to_value(rsi_common::operator_config::SetCustomProviderRouteParams {
                    role,
                    id,
                })?,
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// `ListClaudeHooks` — the daemon host's `~/.claude/settings.json` hooks
    /// and the file revision a put must name.
    ///
    /// # Errors
    ///
    /// Returns the transport or daemon RPC error.
    pub async fn list_claude_hooks(
        &mut self,
    ) -> Result<rsi_common::operator_config::ClaudeHooksView> {
        let result = self
            .request(
                rsi_common::operator_config::METHOD_LIST_CLAUDE_HOOKS,
                Value::Null,
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// `PutClaudeHooks` — replace the hooks block if the file is still at
    /// `expected_revision`. A stale revision is `Ok(Err(current_revision))`
    /// (the save-conflict prompt), every other failure is `Err`.
    ///
    /// # Errors
    ///
    /// Returns the transport or daemon RPC error.
    pub async fn put_claude_hooks(
        &mut self,
        expected_revision: String,
        hooks: rsi_common::claude_hooks::ClaudeHooks,
    ) -> Result<std::result::Result<rsi_common::operator_config::ClaudeHooksView, String>> {
        let params = rsi_common::operator_config::PutClaudeHooksParams {
            expected_revision,
            hooks,
        };
        match self
            .request(
                rsi_common::operator_config::METHOD_PUT_CLAUDE_HOOKS,
                serde_json::to_value(params)?,
            )
            .await
        {
            Ok(result) => Ok(Ok(serde_json::from_value(result)?)),
            Err(ClientError::Rpc {
                data: Some(data), ..
            }) if data.get("code").and_then(Value::as_str)
                == Some(rsi_common::operator_config::CLAUDE_HOOKS_CONFLICT) =>
            {
                Ok(Err(data
                    .get("current_revision")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned()))
            }
            Err(error) => Err(error),
        }
    }

    /// `SetProviderCredential` — stores `secret` in the vault for `slot` and
    /// removes any tombstone. Returns the slot's updated secret-free
    /// metadata (the daemon runs a check right away).
    ///
    /// # Errors
    ///
    /// Returns the transport or daemon RPC error (secret-free).
    pub async fn set_provider_credential(
        &mut self,
        slot: rsi_common::provider_credentials::ProviderCredentialSlot,
        secret: String,
    ) -> Result<rsi_common::provider_credentials::ProviderCredentialMetadata> {
        let result = self
            .request(
                rsi_common::provider_credentials::METHOD_SET,
                serde_json::to_value(
                    rsi_common::provider_credentials::SetProviderCredentialParams { slot, secret },
                )?,
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// `RotateProviderCredential` — same contract as `set_provider_credential`,
    /// but preserves `rotated_from_fingerprint` metadata on the daemon side.
    ///
    /// # Errors
    ///
    /// Returns the transport or daemon RPC error (secret-free).
    pub async fn rotate_provider_credential(
        &mut self,
        slot: rsi_common::provider_credentials::ProviderCredentialSlot,
        secret: String,
    ) -> Result<rsi_common::provider_credentials::ProviderCredentialMetadata> {
        let result = self
            .request(
                rsi_common::provider_credentials::METHOD_ROTATE,
                serde_json::to_value(
                    rsi_common::provider_credentials::SetProviderCredentialParams { slot, secret },
                )?,
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// `ClearProviderCredential` — removes the vault entry for `slot` and
    /// writes a durable tombstone (suppresses env/generator fallback until
    /// the next Set/Rotate/Import).
    ///
    /// # Errors
    ///
    /// Returns the transport or daemon RPC error (secret-free).
    pub async fn clear_provider_credential(
        &mut self,
        slot: rsi_common::provider_credentials::ProviderCredentialSlot,
    ) -> Result<rsi_common::provider_credentials::ProviderCredentialMetadata> {
        let result = self
            .request(
                rsi_common::provider_credentials::METHOD_CLEAR,
                serde_json::to_value(
                    rsi_common::provider_credentials::ProviderCredentialSlotParams { slot },
                )?,
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// `CheckProviderCredential` — runs an immediate validity/credit check
    /// for `slot` and returns its updated secret-free metadata.
    ///
    /// # Errors
    ///
    /// Returns the transport or daemon RPC error (secret-free).
    pub async fn check_provider_credential(
        &mut self,
        slot: rsi_common::provider_credentials::ProviderCredentialSlot,
    ) -> Result<rsi_common::provider_credentials::ProviderCredentialMetadata> {
        let result = self
            .request(
                rsi_common::provider_credentials::METHOD_CHECK,
                serde_json::to_value(
                    rsi_common::provider_credentials::ProviderCredentialSlotParams { slot },
                )?,
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// `VerifyBedrockSetup` (#1407, operator-only): one live Bedrock call with
    /// the configured region and vault credential; the result is secret-free.
    ///
    /// # Errors
    ///
    /// Returns the transport or daemon RPC error (secret-free).
    pub async fn verify_bedrock_setup(
        &mut self,
        model: Option<String>,
    ) -> Result<rsi_common::provider_profile::BedrockSetupCheck> {
        let result = self
            .request(
                rsi_common::provider_profile::METHOD_VERIFY_BEDROCK_SETUP,
                serde_json::to_value(rsi_common::provider_profile::VerifyBedrockSetupParams {
                    model,
                })?,
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// `ImportProviderCredentialsFromEnv` — copies every importable slot's
    /// legacy env var into the vault (skips slots that already have a vault
    /// entry or a tombstone; never imports the Bedrock generator).
    ///
    /// # Errors
    ///
    /// Returns the transport or daemon RPC error (secret-free).
    pub async fn import_provider_credentials_from_env(
        &mut self,
    ) -> Result<rsi_common::provider_credentials::ImportProviderCredentialsResult> {
        let result = self
            .request(
                rsi_common::provider_credentials::METHOD_IMPORT,
                serde_json::json!({}),
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    pub async fn cancel_model_invocation(
        &mut self,
        invocation_id: uuid::Uuid,
    ) -> Result<rsi_common::model_control::CancelModelInvocationReport> {
        let result = self
            .request(
                "CancelModelInvocation",
                serde_json::json!({ "invocation_id": invocation_id }),
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// Get conversation events for a session.
    /// If `since_sequence` is Some, only events with sequence > that value are returned.
    pub async fn get_conversation(
        &mut self,
        session_id: uuid::Uuid,
        since_sequence: Option<i32>,
    ) -> Result<Vec<rsi_common::types::ConversationEvent>> {
        let mut params = serde_json::json!({ "session_id": session_id });
        if let Some(seq) = since_sequence {
            params["since_sequence"] = serde_json::json!(seq);
        }
        let result = self.request("GetConversation", params).await?;
        let events: Vec<rsi_common::types::ConversationEvent> = serde_json::from_value(result)?;
        Ok(events)
    }

    /// Get turn metrics for a session.
    pub async fn get_turn_metrics(
        &mut self,
        session_id: uuid::Uuid,
    ) -> Result<Vec<rsi_common::types::TurnMetric>> {
        let result = self
            .request(
                "GetTurnMetrics",
                serde_json::json!({ "session_id": session_id }),
            )
            .await?;
        let metrics: Vec<rsi_common::types::TurnMetric> = serde_json::from_value(result)?;
        Ok(metrics)
    }

    /// Fetch multiple conversations in a single RPC call.
    pub async fn get_conversations_batch(
        &mut self,
        cursors: Vec<ConversationFetchCursor>,
    ) -> Result<Vec<(uuid::Uuid, Vec<rsi_common::types::ConversationEvent>)>> {
        if cursors.is_empty() {
            return Ok(Vec::new());
        }
        let params = serde_json::json!({
            "requests": cursors,
        });
        let result = self.request("GetConversationsSince", params).await?;
        let response: ConversationBatchResponse = serde_json::from_value(result)?;
        Ok(response
            .conversations
            .into_iter()
            .map(|entry| (entry.session_id, entry.events))
            .collect())
    }

    // --- Project operations ---

    /// List all projects.
    pub async fn list_projects(&mut self) -> Result<Vec<Project>> {
        let result = self.request("ListProjects", Value::Null).await?;
        let projects: Vec<Project> = serde_json::from_value(result)?;
        Ok(projects)
    }

    /// List workflows, optionally filtered by project.
    pub async fn list_workflows(
        &mut self,
        project_id: Option<uuid::Uuid>,
    ) -> Result<Vec<rsi_common::types::Workflow>> {
        let params = match project_id {
            Some(pid) => serde_json::json!({ "project_id": pid.to_string() }),
            None => serde_json::json!({}),
        };
        let result = self.request("ListWorkflows", params).await?;
        Ok(serde_json::from_value(result)?)
    }

    /// Load workflow metadata plus the stored definition payload.
    pub async fn get_workflow_definition(
        &mut self,
        workflow_id: uuid::Uuid,
    ) -> Result<rsi_common::types::WorkflowDocument> {
        let result = self
            .request(
                "GetWorkflowDefinition",
                serde_json::json!({ "workflow_id": workflow_id }),
            )
            .await?;
        let response: rsi_common::rpc::GetWorkflowDefinitionResponse =
            serde_json::from_value(result)?;
        Ok(response.document)
    }

    /// Insert or update workflow metadata plus definition in one RPC.
    pub async fn upsert_workflow_definition(
        &mut self,
        document: &rsi_common::types::WorkflowDocument,
    ) -> Result<rsi_common::types::WorkflowDocument> {
        let result = self
            .request(
                "UpsertWorkflowDefinition",
                serde_json::json!({ "document": document }),
            )
            .await?;
        let response: rsi_common::rpc::UpsertWorkflowDefinitionResponse =
            serde_json::from_value(result)?;
        Ok(response.document)
    }

    /// Start workflow execution and return the execution acknowledgment.
    ///
    /// `parent_id` (P1.12): when `Some`, spawned executor sessions are placed
    /// under the given container session (Group or Epic). When `None`,
    /// sessions spawn as top-level orphans (legacy behavior).
    #[allow(clippy::too_many_arguments)]
    pub async fn execute_workflow(
        &mut self,
        workflow_id: uuid::Uuid,
        workflow: &serde_json::Value,
        input: Option<&serde_json::Value>,
        dry_run: bool,
        project_id: Option<uuid::Uuid>,
        working_dir: Option<&str>,
        parent_id: Option<uuid::Uuid>,
    ) -> Result<rsi_common::rpc::ExecuteWorkflowResponse> {
        let result = self
            .request(
                "ExecuteWorkflow",
                serde_json::json!({
                    "workflow_id": workflow_id,
                    "workflow": workflow,
                    "input": input,
                    "dry_run": dry_run,
                    "project_id": project_id,
                    "working_dir": working_dir,
                    "parent_id": parent_id,
                }),
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// Execute a stored topology and return the execution id (P1.10).
    ///
    /// Bridges the stored topology to a `WorkflowDefinition` via
    /// `topology_bridge` in the daemon and dispatches it to `graph_runner`.
    /// Acyclic topologies only — loop-bearing topologies return an error until
    /// P1.11 ships the loop-aware executor.
    ///
    /// Returns `execution_id` — poll via `get_workflow_execution`.
    pub async fn execute_topology(
        &mut self,
        topology_id: uuid::Uuid,
        project_id: Option<uuid::Uuid>,
        inputs: serde_json::Value,
        parent_id: Option<uuid::Uuid>,
    ) -> Result<uuid::Uuid> {
        Ok(self
            .execute_topology_receipt(topology_id, project_id, inputs, parent_id)
            .await?
            .0)
    }

    /// `execute_topology` plus the topology's bridged workflow id from the
    /// receipt (`None` from a daemon that predates #1753).
    pub async fn execute_topology_receipt(
        &mut self,
        topology_id: uuid::Uuid,
        project_id: Option<uuid::Uuid>,
        inputs: serde_json::Value,
        parent_id: Option<uuid::Uuid>,
    ) -> Result<(uuid::Uuid, Option<uuid::Uuid>)> {
        let result = self
            .request(
                "ExecuteTopology",
                serde_json::json!({
                    "topology_id": topology_id,
                    "project_id": project_id,
                    "inputs": inputs,
                    "parent_id": parent_id,
                }),
            )
            .await?;
        let execution_id: uuid::Uuid = serde_json::from_value(result["execution_id"].clone())?;
        let workflow_id: Option<uuid::Uuid> =
            serde_json::from_value(result["workflow_id"].clone()).unwrap_or(None);
        Ok((execution_id, workflow_id))
    }

    /// Fetch the latest snapshot for a workflow execution.
    pub async fn get_workflow_execution(
        &mut self,
        execution_id: uuid::Uuid,
    ) -> Result<rsi_common::types::WorkflowExecutionLookup> {
        let result = self
            .request(
                "GetWorkflowExecution",
                serde_json::json!({ "execution_id": execution_id }),
            )
            .await?;
        let response: rsi_common::rpc::GetWorkflowExecutionResponse =
            serde_json::from_value(result)?;
        Ok(response.lookup)
    }

    /// Request interruption for a workflow execution.
    pub async fn interrupt_workflow_execution(
        &mut self,
        execution_id: uuid::Uuid,
    ) -> Result<rsi_common::rpc::InterruptWorkflowExecutionResponse> {
        let result = self
            .request(
                "InterruptWorkflowExecution",
                serde_json::json!({ "execution_id": execution_id }),
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// Operator-only resolution of preserved topology work (#634).
    ///
    /// # Errors
    ///
    /// Transport failures, or the daemon's typed resolution refusal
    /// (`stale_row_version`, `preserved_commit_mismatch`, ...).
    pub async fn resolve_topology_attempt(
        &mut self,
        params: &rsi_common::rpc::ResolveTopologyAttemptParams,
    ) -> Result<rsi_common::rpc::ResolveTopologyAttemptResponse> {
        let result = self
            .request("ResolveTopologyAttempt", serde_json::to_value(params)?)
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// Fetch daemon health + provider availability info.
    pub async fn get_health_status(&mut self) -> Result<HealthStatusResponse> {
        Ok(self.get_health_status_with_preserved().await?.0)
    }

    /// `GetHealthStatus` with the sessions it names as preserved at start-up.
    pub async fn get_health_status_with_preserved(
        &mut self,
    ) -> Result<(HealthStatusResponse, Vec<PreservedStartupSession>)> {
        let result = self.request("GetHealthStatus", Value::Null).await?;
        let preserved = parse_preserved_startup_sessions(&result);
        let status: HealthStatusResponse = serde_json::from_value(result)?;
        Ok((status, preserved))
    }

    /// Fetch daemon protocol capabilities (feature flags for incremental polling, batch fetch, etc.).
    pub async fn get_daemon_capabilities(&mut self) -> Result<DaemonCapabilities> {
        let result = self.request("GetDaemonCapabilities", Value::Null).await?;
        // #1380: `served_methods` is no field of the wire type, so it is read
        // from the raw answer; an answer without one clears an earlier list.
        crate::served_methods::record_served_methods(
            &self.socket_path,
            crate::served_methods::parse_served_methods(&result),
        );
        let caps: DaemonCapabilities = serde_json::from_value(result)?;
        Ok(caps)
    }

    pub async fn get_project_rolling_sync(
        &mut self,
        id: uuid::Uuid,
    ) -> Result<rsi_common::project_rolling_sync::ProjectRollingSyncPreference> {
        let result = self
            .request(
                "GetProjectRollingSync",
                serde_json::to_value(
                    rsi_common::project_rolling_sync::GetProjectRollingSyncRequest { id },
                )?,
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    pub async fn set_project_rolling_sync(&mut self, id: uuid::Uuid, enabled: bool) -> Result<()> {
        self.request(
            "SetProjectRollingSync",
            serde_json::to_value(
                rsi_common::project_rolling_sync::SetProjectRollingSyncRequest { id, enabled },
            )?,
        )
        .await?;
        Ok(())
    }

    pub async fn get_project_codegraph_indexing(
        &mut self,
        id: uuid::Uuid,
    ) -> Result<rsi_common::project_codegraph_indexing::ProjectCodegraphIndexing> {
        let result = self
            .request(
                "GetProjectCodegraphIndexing",
                serde_json::to_value(
                    rsi_common::project_codegraph_indexing::GetProjectCodegraphIndexingRequest {
                        id,
                    },
                )?,
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    pub async fn set_project_codegraph_indexing(
        &mut self,
        id: uuid::Uuid,
        enabled: bool,
    ) -> Result<()> {
        self.request(
            "SetProjectCodegraphIndexing",
            serde_json::to_value(
                rsi_common::project_codegraph_indexing::SetProjectCodegraphIndexingRequest {
                    id,
                    enabled,
                },
            )?,
        )
        .await?;
        Ok(())
    }

    pub async fn set_project_codegraph_paths(
        &mut self,
        id: uuid::Uuid,
        include: Vec<String>,
        exclude: Vec<String>,
    ) -> Result<rsi_common::project_codegraph_indexing::ProjectCodegraphPaths> {
        let result = self
            .request(
                "SetProjectCodegraphPaths",
                serde_json::to_value(
                    rsi_common::project_codegraph_indexing::SetProjectCodegraphPathsRequest {
                        id,
                        include,
                        exclude,
                    },
                )?,
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    pub async fn get_project_python_policy(
        &mut self,
        id: uuid::Uuid,
    ) -> Result<rsi_common::python_policy::ProjectPythonPolicy> {
        let result = self
            .request(
                "GetProjectPythonPolicy",
                serde_json::to_value(rsi_common::python_policy::GetProjectPythonPolicyRequest {
                    id,
                })?,
            )
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    pub async fn set_project_python_policy(
        &mut self,
        id: uuid::Uuid,
        policy: rsi_common::python_policy::PythonPolicy,
    ) -> Result<()> {
        self.request(
            "SetProjectPythonPolicy",
            serde_json::to_value(rsi_common::python_policy::SetProjectPythonPolicyRequest {
                id,
                policy,
            })?,
        )
        .await?;
        Ok(())
    }

    /// Create a new project.
    pub async fn create_project(
        &mut self,
        name: &str,
        path: Option<&Path>,
        description: Option<&str>,
        color: Option<&str>,
    ) -> Result<Project> {
        let params = serde_json::json!({
            "name": name,
            "path": path,
            "description": description,
            "color": color,
        });
        let result = self.request("CreateProject", params).await?;
        let project: Project = serde_json::from_value(result)?;
        Ok(project)
    }

    /// Update an existing project.
    pub async fn update_project(
        &mut self,
        id: uuid::Uuid,
        name: Option<&str>,
        path: Option<&Path>,
        description: Option<&str>,
        color: Option<&str>,
    ) -> Result<Project> {
        let params = serde_json::json!({
            "id": id,
            "name": name,
            "path": path,
            "description": description,
            "color": color,
        });
        let result = self.request("UpdateProject", params).await?;
        let project: Project = serde_json::from_value(result)?;
        Ok(project)
    }

    /// Open the operator intake seat for `request` in `project_id` (#3787).
    pub async fn launch_intake_session(
        &mut self,
        project_id: uuid::Uuid,
        request: &str,
    ) -> Result<serde_json::Value> {
        self.request(
            "LaunchIntakeSession",
            serde_json::json!({ "project_id": project_id, "request": request }),
        )
        .await
    }

    /// Delete a project.
    pub async fn delete_project(&mut self, id: uuid::Uuid) -> Result<()> {
        self.request("DeleteProject", serde_json::json!({ "id": id }))
            .await?;
        Ok(())
    }

    /// Get FLYWHEEL.md workflow status for a project.
    /// Returns a JSON object with `exists`, `healthy`, `last_error`, `loaded_at`, `settings`, `template_length`.
    pub async fn get_project_workflow(
        &mut self,
        project_id: uuid::Uuid,
    ) -> Result<serde_json::Value> {
        self.request(
            "GetProjectWorkflow",
            serde_json::json!({ "id": project_id }),
        )
        .await
    }

    /// Create a new session label.
    pub async fn create_label(
        &mut self,
        name: &str,
        description: Option<&str>,
        project_id: Option<uuid::Uuid>,
        color: Option<&str>,
    ) -> Result<rsi_common::types::SessionLabel> {
        let params = serde_json::json!({
            "name": name,
            "description": description,
            "project_id": project_id,
            "color": color,
        });
        let result = self.request("CreateLabel", params).await?;
        let label: rsi_common::types::SessionLabel = serde_json::from_value(result)?;
        Ok(label)
    }

    /// Update an existing session label.
    pub async fn update_label(
        &mut self,
        id: uuid::Uuid,
        name: Option<&str>,
        description: Option<&str>,
        color: Option<&str>,
    ) -> Result<rsi_common::types::SessionLabel> {
        let params = serde_json::json!({
            "id": id,
            "name": name,
            "description": description,
            "color": color,
        });
        let result = self.request("UpdateLabel", params).await?;
        let label: rsi_common::types::SessionLabel = serde_json::from_value(result)?;
        Ok(label)
    }

    /// Delete a session label.
    pub async fn delete_label(&mut self, id: uuid::Uuid) -> Result<()> {
        self.request("DeleteLabel", serde_json::json!({ "id": id }))
            .await?;
        Ok(())
    }

    /// List all session labels.
    pub async fn list_labels(&mut self) -> Result<Vec<rsi_common::types::SessionLabel>> {
        let result = self.request("ListLabels", Value::Null).await?;
        let labels: Vec<rsi_common::types::SessionLabel> = serde_json::from_value(result)?;
        Ok(labels)
    }

    /// Update a session's label assignment.
    pub async fn update_session_label(
        &mut self,
        session_id: uuid::Uuid,
        group_id: Option<uuid::Uuid>,
    ) -> Result<()> {
        let params = serde_json::json!({
            "session_id": session_id,
            "group_id": group_id,
        });
        self.fire_and_forget("UpdateSessionLabel", params).await
    }

    /// Create a hierarchy container (Group or Epic). The daemon rejects leaf
    /// kinds and any (parent, kind) pair the containment matrix forbids.
    /// Returns the new container's UUID on success.
    pub async fn create_container(
        &mut self,
        kind: rsi_common::types::SessionKind,
        name: &str,
        parent_id: Option<uuid::Uuid>,
        project_id: Option<uuid::Uuid>,
        tags: &[String],
        topology_id: Option<uuid::Uuid>,
    ) -> Result<uuid::Uuid> {
        let params = serde_json::json!({
            "kind": kind,
            "name": name,
            "parent_id": parent_id,
            "project_id": project_id,
            "tags": tags,
            "topology_id": topology_id,
        });
        let result = self.request("CreateContainer", params).await?;
        let id: uuid::Uuid =
            serde_json::from_value(result.get("id").cloned().ok_or_else(|| ClientError::Rpc {
                code: -32603,
                message: "CreateContainer: missing id in response".to_string(),
                data: None,
            })?)?;
        Ok(id)
    }

    /// Reparent a session in the hierarchy. `new_parent_id = None` moves the
    /// session to the root. The daemon validates containment + cycles.
    pub async fn set_session_parent(
        &mut self,
        session_id: uuid::Uuid,
        new_parent_id: Option<uuid::Uuid>,
    ) -> Result<()> {
        let params = serde_json::json!({
            "session_id": session_id,
            "new_parent_id": new_parent_id,
        });
        self.request("SetSessionParent", params).await?;
        Ok(())
    }

    /// Set the lead session for an Epic container. `new_lead_session_id = None`
    /// clears the lead pointer.
    pub async fn set_epic_lead(
        &mut self,
        epic_id: uuid::Uuid,
        new_lead_session_id: Option<uuid::Uuid>,
    ) -> Result<()> {
        let params = serde_json::json!({
            "epic_id": epic_id,
            "new_lead_session_id": new_lead_session_id,
        });
        self.request("SetEpicLead", params).await?;
        Ok(())
    }

    /// List the direct children of a hierarchy parent. `parent_id = None`
    /// returns top-level sessions.
    pub async fn list_session_children(
        &mut self,
        parent_id: Option<uuid::Uuid>,
    ) -> Result<Vec<Session>> {
        let params = serde_json::json!({ "parent_id": parent_id });
        let result = self.request("ListSessionChildren", params).await?;
        let sessions: Vec<Session> = serde_json::from_value(result)?;
        Ok(sessions)
    }

    // ─── Tag RPC wrappers (P1.5) ───────────────────────────────────────

    /// Replace the full tag set for a session. Tags are normalized and
    /// deduplicated by the daemon. `tags` must be non-empty.
    pub async fn update_session_tags(
        &mut self,
        session_id: uuid::Uuid,
        tags: Vec<String>,
    ) -> Result<()> {
        self.request(
            "UpdateSessionTags",
            serde_json::json!({ "session_id": session_id, "tags": tags }),
        )
        .await?;
        Ok(())
    }

    /// Add a single tag to a session (idempotent).
    pub async fn add_session_tag(&mut self, session_id: uuid::Uuid, tag: &str) -> Result<()> {
        self.request(
            "AddSessionTag",
            serde_json::json!({ "session_id": session_id, "tag": tag }),
        )
        .await?;
        Ok(())
    }

    /// Remove a single tag from a session (idempotent).
    pub async fn remove_session_tag(&mut self, session_id: uuid::Uuid, tag: &str) -> Result<()> {
        self.request(
            "RemoveSessionTag",
            serde_json::json!({ "session_id": session_id, "tag": tag }),
        )
        .await?;
        Ok(())
    }

    /// List tags with session-counts, optionally filtered by prefix and/or
    /// project. Returns up to 100 tags ordered by count descending.
    pub async fn list_tags(
        &mut self,
        prefix: Option<&str>,
        project_id: Option<uuid::Uuid>,
    ) -> Result<Vec<TagWithCount>> {
        let params = serde_json::json!({ "prefix": prefix, "project_id": project_id });
        let result = self.request("ListTags", params).await?;
        let tags: Vec<TagWithCount> = serde_json::from_value(result)?;
        Ok(tags)
    }

    // ─── Topology RPC wrappers (P1.4) ──────────────────────────────────

    /// List all named topology templates, optionally filtered by a
    /// case-sensitive name prefix.
    pub async fn list_topologies(&mut self, name_prefix: Option<String>) -> Result<Vec<Topology>> {
        let params = serde_json::json!({ "name_prefix": name_prefix });
        let result = self.request("ListTopologies", params).await?;
        let topologies: Vec<Topology> = serde_json::from_value(result)?;
        Ok(topologies)
    }

    /// Create a new named topology. The daemon validates DAG well-formedness,
    /// kind legality, name uniqueness, and the MAX_ITERATIONS cap before
    /// insert. Returns the new topology's UUID.
    pub async fn create_topology(
        &mut self,
        name: &str,
        definition: TopologyDefinition,
    ) -> Result<uuid::Uuid> {
        let params = serde_json::json!({
            "name": name,
            "definition": definition,
        });
        let result = self.request("CreateTopology", params).await?;
        let id: uuid::Uuid =
            serde_json::from_value(result.get("id").cloned().ok_or_else(|| ClientError::Rpc {
                code: -32603,
                message: "CreateTopology: missing id in response".to_string(),
                data: None,
            })?)?;
        Ok(id)
    }

    /// Update a topology's name and/or definition. The daemon validates
    /// the new definition (if provided) and rejects rename-to-existing.
    pub async fn update_topology(
        &mut self,
        id: uuid::Uuid,
        name: Option<String>,
        definition: Option<TopologyDefinition>,
    ) -> Result<()> {
        let params = serde_json::json!({
            "id": id,
            "name": name,
            "definition": definition,
        });
        self.request("UpdateTopology", params).await?;
        Ok(())
    }

    /// Delete a topology. The daemon rejects when any Epic still
    /// references the topology via `workflow_id`. Clear references
    /// first; per-session `workflow_id_override` references are NOT
    /// considered (they survive as dangling pointers that resolve to
    /// `None` at read time).
    pub async fn delete_topology(&mut self, id: uuid::Uuid) -> Result<()> {
        let params = serde_json::json!({ "id": id });
        self.request("DeleteTopology", params).await?;
        Ok(())
    }

    /// Fetch a single topology by id. Returns an error if no row matches.
    pub async fn get_topology(&mut self, id: uuid::Uuid) -> Result<Topology> {
        let params = serde_json::json!({ "id": id });
        let result = self.request("GetTopology", params).await?;
        let topology: Topology = serde_json::from_value(result)?;
        Ok(topology)
    }

    /// Discover available models for the selected provider by querying the daemon.
    /// Returns a list of (model_id, display_name) tuples.
    pub async fn discover_models(
        &mut self,
        provider: SessionProvider,
    ) -> Result<Vec<(String, String)>> {
        self.refuse_if_remembered("DiscoverModels")?;
        let result = self
            .request(
                "DiscoverModels",
                serde_json::json!({ "provider": provider }),
            )
            .await?;
        let models: Vec<(String, String)> = serde_json::from_value(result)?;
        Ok(models)
    }

    /// Discover model names and provider-supplied effort ladders/defaults.
    pub async fn discover_models_with_capabilities(
        &mut self,
        provider: SessionProvider,
    ) -> Result<rsi_common::model_utils::DiscoveredModels> {
        self.refuse_if_remembered("DiscoverModels")?;
        let result = self
            .request(
                "DiscoverModels",
                serde_json::json!({ "provider": provider, "include_capabilities": true }),
            )
            .await?;
        // An older daemon ignores the opt-in field and returns legacy tuples.
        if result.is_array() {
            return Ok(rsi_common::model_utils::DiscoveredModels {
                models: serde_json::from_value(result)?,
                ..Default::default()
            });
        }
        Ok(serde_json::from_value(result)?)
    }

    /// Fetch current memory provider status from daemon.
    pub async fn memory_status(&mut self) -> Result<MemoryProviderStatus> {
        let result = self.request("MemoryStatus", Value::Null).await?;
        let status: MemoryProviderStatus = serde_json::from_value(result)?;
        Ok(status)
    }

    /// Search the memory index, optionally scoped to a project.
    ///
    /// When `project_id` is `Some`, the daemon restricts results to that
    /// project. When `None`, the search is global (matches pre-scoping
    /// behavior for manual TUI search / debug surfaces).
    pub async fn memory_search(
        &mut self,
        query: &str,
        max_results: Option<usize>,
        project_id: Option<uuid::Uuid>,
    ) -> Result<Vec<MemorySearchResult>> {
        let params = serde_json::json!({
            "query": query,
            "max_results": max_results,
            "project_id": project_id,
        });
        let result = self.request("MemorySearch", params).await?;
        let results: Vec<MemorySearchResult> = serde_json::from_value(result)?;
        Ok(results)
    }

    /// Save a completed ESP game (fire-and-forget).
    pub async fn save_esp_game(
        &mut self,
        score: u8,
        rounds_played: u8,
        total_rounds: u8,
        p_value: f64,
        round_details: &str,
    ) -> Result<()> {
        let params = serde_json::json!({
            "score": score,
            "rounds_played": rounds_played,
            "total_rounds": total_rounds,
            "p_value": p_value,
            "round_details": round_details,
        });
        self.fire_and_forget("SaveEspGame", params).await
    }

    /// List saved ESP games.
    pub async fn list_esp_games(
        &mut self,
        limit: usize,
    ) -> Result<Vec<rsi_common::types::EspGame>> {
        let params = serde_json::json!({ "limit": limit });
        let result = self.request("ListEspGames", params).await?;
        Ok(serde_json::from_value(result)?)
    }

    // --- Compiled Prompts ---

    pub async fn save_compiled_prompt(
        &mut self,
        params: rsi_common::rpc::SaveCompiledPromptParams,
    ) -> Result<()> {
        self.fire_and_forget("SaveCompiledPrompt", serde_json::to_value(params)?)
            .await
    }

    // --- Prompt files (hub #3040: operator-only, scoped to ~/.rsi-seed/prompts) ---

    /// List the prompt creator's `*.md` prompts, newest first.
    pub async fn list_prompt_files(
        &mut self,
    ) -> Result<rsi_common::prompt_files::ListPromptFilesResponseV1> {
        let result = self
            .request(rsi_common::prompt_files::METHOD_LIST, serde_json::json!({}))
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// Read one prompt by its flat `*.md` name.
    pub async fn get_prompt_file(
        &mut self,
        name: &str,
    ) -> Result<rsi_common::prompt_files::GetPromptFileResponseV1> {
        let params = serde_json::to_value(rsi_common::prompt_files::GetPromptFileRequestV1 {
            name: name.to_string(),
        })?;
        let result = self
            .request(rsi_common::prompt_files::METHOD_GET, params)
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// Write one prompt atomically; `create_only` refuses an existing name.
    pub async fn put_prompt_file(
        &mut self,
        name: &str,
        content: &str,
        create_only: bool,
    ) -> Result<rsi_common::prompt_files::PutPromptFileResponseV1> {
        let params = serde_json::to_value(rsi_common::prompt_files::PutPromptFileRequestV1 {
            name: name.to_string(),
            content: content.to_string(),
            create_only,
        })?;
        let result = self
            .request(rsi_common::prompt_files::METHOD_PUT, params)
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    /// Move one prompt to the daemon's recoverable prompt trash.
    pub async fn delete_prompt_file(
        &mut self,
        name: &str,
    ) -> Result<rsi_common::prompt_files::DeletePromptFileResponseV1> {
        let params = serde_json::to_value(rsi_common::prompt_files::DeletePromptFileRequestV1 {
            name: name.to_string(),
        })?;
        let result = self
            .request(rsi_common::prompt_files::METHOD_DELETE, params)
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    // --- Claude skills (operator-only, local #91) ---

    /// `ListSkills {user: true}`: the daemon user's `~/.claude/skills`.
    pub async fn list_user_skills(
        &mut self,
    ) -> Result<rsi_common::input_assets::ListSkillsResponseV1> {
        use rsi_common::input_assets::{ListSkillsRequestV1, METHOD_LIST_SKILLS};
        let params = serde_json::to_value(ListSkillsRequestV1 {
            user: true,
            ..Default::default()
        })?;
        let result = self.request(METHOD_LIST_SKILLS, params).await?;
        Ok(serde_json::from_value(result)?)
    }

    /// `GetSkill {user: true}`: one user skill's `SKILL.md` (bounded).
    pub async fn get_user_skill(
        &mut self,
        name: &str,
    ) -> Result<rsi_common::input_assets::GetSkillResponseV1> {
        use rsi_common::input_assets::{GetSkillRequestV1, METHOD_GET_SKILL};
        let params = serde_json::to_value(GetSkillRequestV1 {
            user: true,
            name: name.to_string(),
            ..Default::default()
        })?;
        let result = self.request(METHOD_GET_SKILL, params).await?;
        Ok(serde_json::from_value(result)?)
    }

    /// `SetSkillEnabled`: rename a user skill to or from `<name>.disabled`.
    pub async fn set_skill_enabled(
        &mut self,
        name: &str,
        enabled: bool,
    ) -> Result<rsi_common::input_assets::SetSkillEnabledResponseV1> {
        use rsi_common::input_assets::{METHOD_SET_SKILL_ENABLED, SetSkillEnabledRequestV1};
        let params = serde_json::to_value(SetSkillEnabledRequestV1 {
            name: name.to_string(),
            enabled,
        })?;
        let result = self.request(METHOD_SET_SKILL_ENABLED, params).await?;
        Ok(serde_json::from_value(result)?)
    }

    /// `DeleteSkill`: move a user skill into the daemon's skill trash.
    pub async fn delete_skill(
        &mut self,
        name: &str,
    ) -> Result<rsi_common::input_assets::DeleteSkillResponseV1> {
        use rsi_common::input_assets::{DeleteSkillRequestV1, METHOD_DELETE_SKILL};
        let params = serde_json::to_value(DeleteSkillRequestV1 {
            name: name.to_string(),
        })?;
        let result = self.request(METHOD_DELETE_SKILL, params).await?;
        Ok(serde_json::from_value(result)?)
    }

    // --- Issue workspace (operator-only generic RPCs) ---

    pub async fn create_issue_v2(
        &mut self,
        request: CreateIssueV2RequestV1,
    ) -> Result<OperatorIssueMutationResultV1> {
        let value = self
            .request("CreateIssueV2", serde_json::to_value(request)?)
            .await?;
        Ok(serde_json::from_value(value)?)
    }

    pub async fn get_issue_in_project(
        &mut self,
        request: GetIssueInProjectRequestV1,
    ) -> Result<Option<rsi_common::issue_workspace::IssueWorkspaceRowV1>> {
        let value = self
            .request("GetIssueInProject", serde_json::to_value(request)?)
            .await?;
        Ok(serde_json::from_value(value)?)
    }

    pub async fn list_issues_page(
        &mut self,
        request: ListIssuesPageRequestV1,
    ) -> Result<IssueWorkspacePageV1> {
        let value = self
            .request("ListIssuesPage", serde_json::to_value(request)?)
            .await?;
        Ok(serde_json::from_value(value)?)
    }

    pub async fn update_issue(
        &mut self,
        request: UpdateIssueRequestV1,
    ) -> Result<OperatorIssueMutationResultV1> {
        let value = self
            .request("UpdateIssue", serde_json::to_value(request)?)
            .await?;
        Ok(serde_json::from_value(value)?)
    }

    pub async fn update_issue_status_v2(
        &mut self,
        request: UpdateIssueStatusV2RequestV1,
    ) -> Result<OperatorIssueMutationResultV1> {
        let value = self
            .request("UpdateIssueStatusV2", serde_json::to_value(request)?)
            .await?;
        Ok(serde_json::from_value(value)?)
    }

    pub async fn list_issue_dependencies(
        &mut self,
        request: ListIssueDependenciesRequestV1,
    ) -> Result<IssueDependencyPageV1> {
        let value = self
            .request("ListIssueDependencies", serde_json::to_value(request)?)
            .await?;
        Ok(serde_json::from_value(value)?)
    }

    pub async fn add_issue_dependency(
        &mut self,
        request: IssueDependencyMutationRequestV1,
    ) -> Result<IssueDependencyMutationResultV1> {
        let value = self
            .request("AddIssueDependency", serde_json::to_value(request)?)
            .await?;
        Ok(serde_json::from_value(value)?)
    }

    pub async fn remove_issue_dependency(
        &mut self,
        request: IssueDependencyMutationRequestV1,
    ) -> Result<IssueDependencyMutationResultV1> {
        let value = self
            .request("RemoveIssueDependency", serde_json::to_value(request)?)
            .await?;
        Ok(serde_json::from_value(value)?)
    }

    pub async fn list_issue_events_v2(
        &mut self,
        request: ListIssueEventsV2RequestV1,
    ) -> Result<ListIssueEventsV2ResultV1> {
        let value = self
            .request("ListIssueEventsV2", serde_json::to_value(request)?)
            .await?;
        Ok(serde_json::from_value(value)?)
    }

    /// `ListIssueHandoffs` (#2420): the stored handoff records of one Issue.
    pub async fn list_issue_handoffs(
        &mut self,
        request: ListIssueHandoffsRequestV1,
    ) -> Result<ListIssueHandoffsResultV1> {
        let value = self
            .request("ListIssueHandoffs", serde_json::to_value(request)?)
            .await?;
        Ok(serde_json::from_value(value)?)
    }

    pub async fn archive_issue(
        &mut self,
        request: ArchiveIssueRequestV1,
    ) -> Result<OperatorIssueMutationResultV1> {
        let value = self
            .request("ArchiveIssue", serde_json::to_value(request)?)
            .await?;
        Ok(serde_json::from_value(value)?)
    }

    /// #5432 `GetIssueBoard`: one bounded page per live-pipeline column.
    pub async fn get_issue_board(
        &mut self,
        request: rsi_common::issue_workspace::GetIssueBoardRequestV1,
    ) -> Result<rsi_common::issue_workspace::IssueBoardV1> {
        let value = self
            .request("GetIssueBoard", serde_json::to_value(request)?)
            .await?;
        Ok(serde_json::from_value(value)?)
    }

    /// #5435 `ListInitiatives` (operator): every initiative of a project.
    pub async fn list_initiatives(
        &mut self,
        project_id: uuid::Uuid,
    ) -> Result<rsi_common::initiatives::ListInitiativesResult> {
        let request = rsi_common::initiatives::ListInitiativesParams { project_id };
        let value = self
            .request("ListInitiatives", serde_json::to_value(request)?)
            .await?;
        Ok(serde_json::from_value(value)?)
    }

    pub async fn dispatch_scope(
        &mut self,
        request: rsi_common::dispatch_scope::DispatchScopeRequest,
    ) -> Result<rsi_common::dispatch_scope::DispatchScopeRead> {
        let value = self
            .request("DispatchScope", serde_json::to_value(request)?)
            .await?;
        Ok(serde_json::from_value(value)?)
    }

    /// #8646: the switch, veto and recent placed runs of each peer that has any.
    pub async fn satellite_placements(
        &mut self,
    ) -> Result<
        std::collections::BTreeMap<
            uuid::Uuid,
            rsi_common::satellite_placement::SatellitePeerPlacementV1,
        >,
    > {
        let request = rsi_common::dispatch_scope::DispatchScopeRequest::PlacementPeers {};
        let mut value = self
            .request("DispatchScope", serde_json::to_value(request)?)
            .await?;
        Ok(serde_json::from_value(value["peers"].take())?)
    }

    /// #8646: the operator blocks or allows hub Issue placement on one peer.
    pub async fn veto_satellite_placement(
        &mut self,
        peer_id: uuid::Uuid,
        vetoed: bool,
    ) -> Result<()> {
        let request = rsi_common::dispatch_scope::DispatchScopeRequest::PlacementVeto {
            peer_id,
            vetoed,
            idempotency_key: uuid::Uuid::new_v4().to_string(),
        };
        self.request("DispatchScope", serde_json::to_value(request)?)
            .await?;
        Ok(())
    }

    /// #5435 `GetInitiative` (operator): one initiative with its children,
    /// linked Issues and newest health updates.
    pub async fn get_initiative(
        &mut self,
        request: rsi_common::initiatives::GetInitiativeParams,
    ) -> Result<rsi_common::initiatives::InitiativeDetail> {
        let value = self
            .request("GetInitiative", serde_json::to_value(request)?)
            .await?;
        Ok(serde_json::from_value(value)?)
    }

    /// #5435 `CreateInitiative` (operator).
    pub async fn create_initiative(
        &mut self,
        request: rsi_common::initiatives::CreateInitiativeParams,
    ) -> Result<rsi_common::initiatives::CreateInitiativeResult> {
        let value = self
            .request("CreateInitiative", serde_json::to_value(request)?)
            .await?;
        Ok(serde_json::from_value(value)?)
    }

    /// #5435 `UpdateInitiative` (operator): CAS on `expected_row_version`.
    pub async fn update_initiative(
        &mut self,
        request: rsi_common::initiatives::UpdateInitiativeParams,
    ) -> Result<rsi_common::initiatives::Initiative> {
        let value = self
            .request("UpdateInitiative", serde_json::to_value(request)?)
            .await?;
        Ok(serde_json::from_value(value)?)
    }

    /// #5435 `LinkInitiativeIssue` (operator): link or clear an Issue's initiative.
    pub async fn link_initiative_issue(
        &mut self,
        request: rsi_common::initiatives::LinkInitiativeIssueParams,
    ) -> Result<rsi_common::initiatives::LinkInitiativeIssueResult> {
        let value = self
            .request("LinkInitiativeIssue", serde_json::to_value(request)?)
            .await?;
        Ok(serde_json::from_value(value)?)
    }

    /// #5435 `PostInitiativeUpdate` (operator): an operator-written health update.
    pub async fn post_initiative_update(
        &mut self,
        request: rsi_common::initiatives::PostInitiativeUpdateParams,
    ) -> Result<rsi_common::initiatives::PostInitiativeUpdateResult> {
        let value = self
            .request("PostInitiativeUpdate", serde_json::to_value(request)?)
            .await?;
        Ok(serde_json::from_value(value)?)
    }

    /// #5432 `MoveIssue`: a card move under CAS; a refusal names its reason.
    pub async fn move_issue(
        &mut self,
        request: rsi_common::issue_workspace::MoveIssueRequestV1,
    ) -> Result<rsi_common::issue_workspace::MoveIssueResultV1> {
        let value = self
            .request("MoveIssue", serde_json::to_value(request)?)
            .await?;
        Ok(serde_json::from_value(value)?)
    }

    pub async fn restore_issue(
        &mut self,
        request: RestoreIssueRequestV1,
    ) -> Result<OperatorIssueMutationResultV1> {
        let value = self
            .request("RestoreIssue", serde_json::to_value(request)?)
            .await?;
        Ok(serde_json::from_value(value)?)
    }

    // --- Daemon Config ---

    pub async fn get_host_tuning(&mut self) -> Result<rsi_common::host_tuning::TuningView> {
        Ok(serde_json::from_value(
            self.request("GetHostTuning", serde_json::json!({})).await?,
        )?)
    }
    pub async fn configure_host_tuning(
        &mut self,
        params: &rsi_common::host_tuning::ConfigureHostTuning,
    ) -> Result<rsi_common::host_tuning::TuningView> {
        Ok(serde_json::from_value(
            self.request("ConfigureHostTuning", serde_json::to_value(params)?)
                .await?,
        )?)
    }
    pub async fn switch_host_preset(
        &mut self,
        params: &rsi_common::host_tuning::SwitchHostPreset,
    ) -> Result<rsi_common::host_tuning::SwitchReceipt> {
        Ok(serde_json::from_value(
            self.request("SwitchHostPreset", serde_json::to_value(params)?)
                .await?,
        )?)
    }
    pub async fn plan_host_tune(
        &mut self,
        profile: Option<rsi_common::host_tuning::HostProfile>,
    ) -> Result<rsi_common::host_tuning_plan::TunePlan> {
        let params = rsi_common::host_tuning::SwitchHostPreset::Plan { profile };
        Ok(serde_json::from_value(
            self.request("SwitchHostPreset", serde_json::to_value(params)?)
                .await?,
        )?)
    }

    /// Fetch daemon runtime configuration (feature flags).
    pub async fn get_daemon_config(&mut self) -> Result<Value> {
        self.request("GetDaemonConfig", serde_json::json!({})).await
    }

    /// Update a single daemon config field by name.
    pub async fn update_daemon_config(&mut self, field: &str, value: Value) -> Result<()> {
        self.config_write_epoch.fetch_add(1, Ordering::SeqCst);
        let result = self
            .request(
                "UpdateDaemonConfig",
                serde_json::json!({ "field": field, "value": value }),
            )
            .await;
        self.config_write_epoch.fetch_add(1, Ordering::SeqCst);
        result?;
        Ok(())
    }

    /// Update several daemon config fields in ONE request (#2236). The daemon
    /// validates every value first and applies, persists and publishes the set
    /// as one change: either every field takes effect or none does.
    pub async fn update_daemon_config_batch(&mut self, updates: &[(String, Value)]) -> Result<()> {
        let updates: Vec<Value> = updates
            .iter()
            .map(|(field, value)| serde_json::json!({ "field": field, "value": value }))
            .collect();
        self.config_write_epoch.fetch_add(1, Ordering::SeqCst);
        let result = self
            .request(
                "UpdateDaemonConfig",
                serde_json::json!({ "updates": updates }),
            )
            .await;
        self.config_write_epoch.fetch_add(1, Ordering::SeqCst);
        result?;
        Ok(())
    }

    /// Fetch one authenticated dry-run report for sandbox target-cache
    /// maintenance. Operator/TUI-only; session-attributed callers are denied
    /// by rsid before dispatch.
    pub async fn get_sandbox_storage_status(
        &mut self,
    ) -> Result<SandboxBuildCacheReclaimReportWire> {
        // Opt in to the build-target proof detail (#6134); a daemon from
        // before it ignores the key.
        let value = self
            .request(
                "GetSandboxStorageStatus",
                serde_json::json!({ "include_proof_detail": true }),
            )
            .await?;
        decode_sandbox_storage_report(value)
    }

    /// The warm target pools' newest good pool, its age in commits and disk
    /// use (#1882). Operator/TUI-only.
    pub async fn get_target_pool_status(
        &mut self,
    ) -> Result<rsi_common::target_pool::TargetPoolStatus> {
        let value = self
            .request("GetTargetPoolStatus", serde_json::json!({}))
            .await?;
        Ok(serde_json::from_value(value)?)
    }

    /// Run one bounded sandbox target-cache pass. `dry_run=true` traverses the
    /// same custody boundary without deleting cache data.
    pub async fn run_sandbox_build_cache_reclaim(
        &mut self,
        dry_run: bool,
    ) -> Result<SandboxBuildCacheReclaimReportWire> {
        let value = self
            .request(
                "RunSandboxBuildCacheReclaim",
                serde_json::json!({ "dry_run": dry_run, "include_proof_detail": true }),
            )
            .await?;
        decode_sandbox_storage_report(value)
    }

    pub async fn list_source_worktree_settlement_runs(
        &mut self,
    ) -> Result<Vec<rsi_common::cohort_settlement::SourceWorktreeSettlementRunSummaryV1>> {
        let value = self
            .request(
                "ListSourceWorktreeSettlementRuns",
                serde_json::json!({"limit":20}),
            )
            .await?;
        serde_json::from_value(value).map_err(Into::into)
    }

    pub async fn list_source_worktree_cohorts(
        &mut self,
    ) -> Result<Vec<SourceWorktreeCohortSummaryV1>> {
        let value = self
            .request(
                "ListSourceWorktreeCohorts",
                serde_json::to_value(ListSourceWorktreeCohortsParams::default())?,
            )
            .await?;
        decode_source_worktree_cohorts(value)
    }

    pub async fn audit_source_worktree_cohort(
        &mut self,
        repository_identity: String,
        after_custody_id: Option<uuid::Uuid>,
    ) -> Result<SourceWorktreeCohortAuditV1> {
        let value = self
            .request(
                "AuditSourceWorktreeCohort",
                serde_json::to_value(AuditSourceWorktreeCohortParams {
                    after_custody_id,
                    repository_identity,
                })?,
            )
            .await?;
        decode_source_worktree_audit(value)
    }

    pub async fn apply_source_worktree_cohort(
        &mut self,
        params: ApplySourceWorktreeCohortParams,
    ) -> Result<SourceWorktreeSettlementRunV1> {
        let value = self
            .request("ApplySourceWorktreeCohort", serde_json::to_value(params)?)
            .await?;
        decode_source_worktree_run(value)
    }

    pub async fn get_source_worktree_settlement_run(
        &mut self,
        run_id: uuid::Uuid,
    ) -> Result<Option<SourceWorktreeSettlementRunV1>> {
        let value = self
            .request(
                "GetSourceWorktreeSettlementRun",
                serde_json::to_value(GetSourceWorktreeSettlementRunParams { run_id })?,
            )
            .await?;
        serde_json::from_value::<Option<SourceWorktreeSettlementRunV1>>(value)?
            .map(|run| run.validate_wire().map_err(ClientError::Protocol))
            .transpose()
    }

    // --- Dialectic Query ---

    /// Query the dialectic engine for natural-language answers about accumulated knowledge.
    pub async fn query_memory(
        &mut self,
        query: &str,
        project_id: Option<uuid::Uuid>,
        conversation_history: &[(String, String)],
    ) -> Result<rsi_common::rpc::QueryMemoryResponse> {
        let params = serde_json::json!({
            "query": query,
            "project_id": project_id,
            "conversation_history": conversation_history,
        });
        let result = self.request("QueryMemory", params).await?;
        let response: rsi_common::rpc::QueryMemoryResponse = serde_json::from_value(result)?;
        Ok(response)
    }

    // --- Scheduled job methods ---

    /// One page of scheduled jobs (Issue #954 B). `cursor` continues a previous
    /// page; `include_history` also returns old disabled rows. A daemon that
    /// predates paging answers with a bare array, which is one final page.
    pub async fn list_scheduled_jobs_page(
        &mut self,
        include_history: bool,
        cursor: Option<String>,
    ) -> Result<rsi_common::rpc::ListScheduledJobsResult> {
        let params = rsi_common::rpc::ListScheduledJobsParams {
            include_history,
            limit: None,
            cursor,
        };
        let result = self
            .request("ListScheduledJobs", serde_json::to_value(&params)?)
            .await?;
        if result.is_array() {
            return Ok(rsi_common::rpc::ListScheduledJobsResult {
                jobs: serde_json::from_value(result)?,
                next_cursor: None,
                include_history,
            });
        }
        Ok(serde_json::from_value(result)?)
    }

    /// Wakes the daemon is holding while their children run (#794 S3).
    pub async fn list_scheduled_job_holds(
        &mut self,
    ) -> Result<Vec<rsi_common::child_autonomy::ScheduledJobHoldV1>> {
        let result = self.request("ListScheduledJobHolds", Value::Null).await?;
        Ok(serde_json::from_value(result)?)
    }

    pub async fn create_scheduled_job(
        &mut self,
        params: rsi_common::rpc::CreateScheduledJobParams,
    ) -> Result<rsi_common::types::ScheduledJob> {
        let result = self
            .request("CreateScheduledJob", serde_json::to_value(&params)?)
            .await?;
        Ok(serde_json::from_value(result)?)
    }

    pub async fn update_scheduled_job(
        &mut self,
        params: rsi_common::rpc::UpdateScheduledJobParams,
    ) -> Result<()> {
        self.request("UpdateScheduledJob", serde_json::to_value(&params)?)
            .await?;
        Ok(())
    }

    pub async fn delete_scheduled_job(&mut self, id: uuid::Uuid) -> Result<()> {
        self.request(
            "DeleteScheduledJob",
            serde_json::json!({"id": id.to_string()}),
        )
        .await?;
        Ok(())
    }

    pub async fn toggle_scheduled_job(&mut self, id: uuid::Uuid) -> Result<bool> {
        let result = self
            .request(
                "ToggleScheduledJob",
                serde_json::json!({"id": id.to_string()}),
            )
            .await?;
        Ok(result
            .get("enabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(false))
    }

    pub async fn trigger_scheduled_job(&mut self, id: uuid::Uuid) -> Result<()> {
        self.fire_and_forget(
            "TriggerScheduledJob",
            serde_json::json!({"id": id.to_string()}),
        )
        .await
    }
}

#[cfg(test)]
#[path = "client_reconnect_tests.rs"]
mod reconnect_tests;

#[cfg(test)]
mod tests {
    #[test]
    fn a_delivered_operator_message_is_not_pending() {
        let view = |state: &str| super::OperatorMessageView {
            id: uuid::Uuid::new_v4(),
            session_id: uuid::Uuid::new_v4(),
            content: "hello".into(),
            state: state.into(),
            created_at: String::new(),
            updated_at: String::new(),
            delivered_at: None,
            undeliverable_reason: None,
            hold_reason: None,
            hold_since: None,
            original_session_id: None,
            rebinds: Vec::new(),
        };
        for pending in ["queued", "dispatching", "effect_possible", "uncertain"] {
            assert!(view(pending).is_pending(), "{pending}");
        }
        for settled in ["delivered", "withdrawn", "undeliverable"] {
            assert!(!view(settled).is_pending(), "{settled}");
        }
    }

    #[test]
    fn a_refused_settings_field_reads_as_one_plain_line() {
        let refused = ClientError::Rpc {
            code: rsi_common::rpc::INVALID_PARAMS,
            message: "config_field_not_supported: field 'cloud_spend_stop_line_usd' is refused: the caps are published to a file".to_string(),
            data: None,
        };
        assert_eq!(
            refused.to_string(),
            "This daemon does not support changing cloud spend stop line usd."
        );
        let invalid = ClientError::Rpc {
            code: rsi_common::rpc::INVALID_PARAMS,
            message: "Invalid value for field 'x': expected bool".to_string(),
            data: None,
        };
        assert_eq!(
            invalid.to_string(),
            "RPC error (-32602): Invalid value for field 'x': expected bool"
        );
    }

    use super::*;

    #[tokio::test]
    async fn lost_queue_reply_reuses_the_message_key() {
        let dir = crate::test_support::socket_tempdir().unwrap();
        let socket = dir.path().join("daemon.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let key = uuid::Uuid::new_v4();
        let server = tokio::spawn(async move {
            let (first, _) = listener.accept().await.unwrap();
            let mut lines = BufReader::new(first).lines();
            let first: RpcRequest =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            drop(lines);
            let (second, _) = listener.accept().await.unwrap();
            let (read, mut write) = second.into_split();
            let mut lines = BufReader::new(read).lines();
            let second: RpcRequest =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(first.params, second.params);
            assert_eq!(second.params["idempotency_key"], key.to_string());
            let result = serde_json::json!({"id": uuid::Uuid::new_v4(), "session_id": second.params["session_id"], "content":"hello", "state":"queued", "created_at":"", "updated_at":"", "delivered_at":null});
            write
                .write_all(
                    format!(
                        "{}\n",
                        serde_json::json!({"jsonrpc":"2.0", "id":second.id, "result":result})
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        });
        let mut client = DaemonClient::new(socket);
        client.connect().await.unwrap();
        client
            .queue_operator_message(uuid::Uuid::new_v4(), "hello", key)
            .await
            .unwrap();
        server.await.unwrap();
    }

    #[test]
    fn a_memory_request_leaves_out_what_is_not_set_and_only_the_reads_are_replayed() {
        let target_id = uuid::Uuid::from_u128(7);
        let correct = rsi_common::seed_memory::SeedMemoryCorrectParams {
            target_id,
            text: "the corrected text".to_string(),
            kind: None,
            scope: None,
        };
        assert_eq!(
            without_unset_fields(serde_json::to_value(&correct).unwrap()),
            serde_json::json!({"target_id": target_id, "text": "the corrected text"})
        );
        let list = rsi_common::seed_memory::SeedMemoryListParams {
            kinds: Some(vec![rsi_common::seed_memory::SeedMemoryKind::Decision]),
            include_expired: true,
            ..Default::default()
        };
        assert_eq!(
            without_unset_fields(serde_json::to_value(&list).unwrap()),
            serde_json::json!({
                "kinds": ["decision"],
                "include_expired": true,
                "include_superseded": false,
                "include_deleted_stubs": false,
            })
        );
        for read in ["SeedMemoryList", "SeedMemoryShow"] {
            assert!(is_replay_safe_read(read), "{read}");
        }
        for write in ["SeedMemoryCorrect", "SeedMemoryDelete", "SeedMemoryNote"] {
            assert!(!is_replay_safe_read(write), "{write}");
        }
    }

    #[test]
    fn only_goal_reads_are_replay_safe() {
        for read in ["GoalTreeGet", "GoalTreeRender"] {
            assert!(is_replay_safe_read(read), "{read}");
        }
        for write in ["GoalTreeRun", "GoalTreeAnswer", "GoalTreeLinkIssue"] {
            assert!(!is_replay_safe_read(write), "{write}");
        }
    }

    #[tokio::test]
    async fn a_memory_note_is_sent_as_seed_memory_note_without_its_unset_fields() {
        use rsi_common::seed_memory as memory;
        let dir = crate::test_support::socket_tempdir().unwrap();
        let socket = dir.path().join("daemon.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let stored = memory::SeedMemoryItem {
            id: uuid::Uuid::from_u128(9),
            scope_kind: memory::SeedMemoryScopeKind::Personal,
            scope_project_id: None,
            kind: memory::SeedMemoryKind::Decision,
            text: "ship on Friday".to_string(),
            author_kind: memory::SeedMemoryAuthorKind::Operator,
            author_session_id: None,
            author_model: None,
            source_session_id: None,
            source_event_sequence: None,
            source_byte_start: None,
            source_byte_end: None,
            state: memory::SeedMemoryState::Verified,
            verified_by: Some("operator".to_string()),
            verified_how: Some("operator_direct".to_string()),
            verified_at: Some("2026-12-25T10:00:00Z".to_string()),
            created_at: "2026-12-25T10:00:00Z".to_string(),
            expires_at: None,
            superseded_by_id: None,
            deleted_at: None,
        };
        let answered = stored.clone();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut lines = BufReader::new(read).lines();
            let request: RpcRequest =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            let answer = serde_json::json!({
                "jsonrpc": "2.0",
                "id": request.id,
                "result": {"item": answered},
            });
            write
                .write_all(format!("{answer}\n").as_bytes())
                .await
                .unwrap();
            (request.method, request.params)
        });
        let mut client = DaemonClient::new(socket);
        client.connect().await.unwrap();
        let params = memory::SeedMemoryNoteParams {
            scope: memory::SeedMemoryScope::Personal,
            kind: memory::SeedMemoryKind::Decision,
            text: "ship on Friday".to_string(),
            author_kind: None,
            claim_operator_direct: true,
            author_session_id: None,
            author_model: None,
            source_session_id: None,
            source_event_sequence: None,
            source_byte_start: None,
            source_byte_end: None,
        };
        let result = client.seed_memory_note(&params).await.unwrap();
        assert_eq!(result.item, stored);
        let (method, sent) = server.await.unwrap();
        assert_eq!(method, "SeedMemoryNote");
        assert_eq!(
            sent,
            serde_json::json!({
                "scope": {"kind": "personal"},
                "kind": "decision",
                "text": "ship on Friday",
                "claim_operator_direct": true,
            })
        );
    }

    #[test]
    fn only_a_lost_connection_or_a_timeout_leaves_the_outcome_unknown() {
        assert!(outcome_unknown(&ClientError::Timeout(5)));
        assert!(outcome_unknown(&ClientError::ConnectionClosed));
        assert!(outcome_unknown(&ClientError::NotConnected));
        assert!(outcome_unknown(&ClientError::Io(
            std::io::ErrorKind::BrokenPipe.into()
        )));
        assert!(!outcome_unknown(&rpc_error_with(Some(
            serde_json::json!({"code": "turn_attempt_uncertain", "replayed": false})
        ))));
        assert!(!outcome_unknown(&ClientError::Protocol("x".into())));
    }

    #[test]
    fn a_refused_key_or_socket_leaves_the_outcome_unknown_but_is_not_a_transport_error() {
        for error in [ClientError::OperatorKey, ClientError::OperatorSocket] {
            assert!(outcome_unknown(&error), "{error}");
            assert!(error.outcome_unknown(), "{error}");
            assert!(!is_transport_error(&error), "{error}");
        }
    }

    #[test]
    fn the_outcome_unknown_method_agrees_with_the_classifier() {
        assert!(ClientError::Timeout(5).outcome_unknown());
        assert!(ClientError::ConnectionClosed.outcome_unknown());
        assert!(!ClientError::Protocol("x".into()).outcome_unknown());
        assert!(
            !rpc_error_with(Some(serde_json::json!({"code": "turn_attempt_uncertain"})))
                .outcome_unknown()
        );
    }

    #[tokio::test]
    async fn a_continue_sends_exactly_the_key_it_is_given() {
        let dir = crate::test_support::socket_tempdir().unwrap();
        let socket = dir.path().join("daemon.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut lines = BufReader::new(read).lines();
            let mut keys = Vec::new();
            for _ in 0..2 {
                let request: RpcRequest =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                assert_eq!(request.method, "ContinueSession");
                keys.push(
                    request.params["idempotency_key"]
                        .as_str()
                        .unwrap()
                        .to_owned(),
                );
                let reply = serde_json::json!({"jsonrpc":"2.0", "id":request.id, "result":null});
                write
                    .write_all(format!("{reply}\n").as_bytes())
                    .await
                    .unwrap();
            }
            keys
        });
        let mut client = DaemonClient::new(socket);
        client.connect().await.unwrap();
        let session = uuid::Uuid::new_v4();
        let (first, second) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        client
            .continue_session(session, "hello", first)
            .await
            .unwrap();
        client
            .continue_session(session, "hello", second)
            .await
            .unwrap();
        client.disconnect();
        let keys = server.await.unwrap();
        assert_eq!(keys, vec![first.to_string(), second.to_string()]);
    }

    #[tokio::test]
    async fn an_uncertain_answer_is_not_an_unknown_outcome_and_is_never_resent() {
        let dir = crate::test_support::socket_tempdir().unwrap();
        let socket = dir.path().join("daemon.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let invocation = uuid::Uuid::new_v4();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut lines = BufReader::new(read).lines();
            let request: RpcRequest =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            let reply = serde_json::json!({"jsonrpc":"2.0", "id":request.id, "error":{
                "code": -32000, "message": "turn_attempt_uncertain",
                "data": {"code": "turn_attempt_uncertain", "detail": "committed",
                         "invocation_id": invocation.to_string(), "replayed": true}}});
            write
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .unwrap();
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(100), lines.next_line())
                    .await
                    .is_err(),
                "no request follows an uncertain answer by itself"
            );
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(50), listener.accept())
                    .await
                    .is_err(),
                "no reconnect follows an uncertain answer"
            );
        });
        let mut client = DaemonClient::new(socket);
        client.connect().await.unwrap();
        let session = uuid::Uuid::new_v4();
        let error = client
            .continue_session(session, "hello", uuid::Uuid::new_v4())
            .await
            .unwrap_err();
        assert!(error.is_turn_attempt_uncertain());
        assert_eq!(error.data_invocation_id(), Some(invocation));
        assert_eq!(error.data_replayed(), Some(true));
        assert!(!error.outcome_unknown(), "the daemon answered");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn sends_reconnect_after_idle_socket_closes() {
        for busy in [false, true] {
            let dir = crate::test_support::socket_tempdir().unwrap();
            let socket = dir.path().join("daemon.sock");
            let listener = tokio::net::UnixListener::bind(&socket).unwrap();
            let (closed_tx, closed_rx) = tokio::sync::oneshot::channel();
            let server = tokio::spawn(async move {
                let (idle, _) = listener.accept().await.unwrap();
                drop(idle);
                closed_tx.send(()).unwrap();
                let (stream, _) = listener.accept().await.unwrap();
                let (read, mut write) = stream.into_split();
                let mut lines = BufReader::new(read).lines();
                let request: RpcRequest =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                assert_eq!(
                    request.method,
                    if busy {
                        "QueueOperatorMessage"
                    } else {
                        "ContinueSession"
                    }
                );
                let result = if busy {
                    serde_json::json!({"id": uuid::Uuid::new_v4(), "session_id": request.params["session_id"], "content":"hello", "state":"queued", "created_at":"", "updated_at":"", "delivered_at":null})
                } else {
                    Value::Null
                };
                write
                    .write_all(
                        format!(
                            "{}\n",
                            serde_json::json!({"jsonrpc":"2.0", "id":request.id, "result":result})
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
                assert!(lines.next_line().await.unwrap().is_none());
            });
            let mut client = DaemonClient::new(socket);
            client.connect().await.unwrap();
            closed_rx.await.unwrap();
            let session = uuid::Uuid::new_v4();
            if busy {
                client
                    .queue_operator_message(session, "hello", uuid::Uuid::new_v4())
                    .await
                    .unwrap();
            } else {
                client
                    .continue_session(session, "hello", uuid::Uuid::new_v4())
                    .await
                    .unwrap();
            }
            client.disconnect();
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn timeout_keeps_socket_and_next_request_ignores_late_replies() {
        // Exercise an entire stale reply, a partial line consumed before
        // cancellation, and a late RPC error. None may answer the next call.
        for (partial, stale_error) in [(false, false), (true, false), (true, true)] {
            let dir = crate::test_support::socket_tempdir().unwrap();
            let socket = dir.path().join("daemon.sock");
            let listener = tokio::net::UnixListener::bind(&socket).unwrap();
            let server = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let (read, mut write) = stream.into_split();
                let mut lines = BufReader::new(read).lines();
                let first: RpcRequest =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                let stale = if stale_error {
                    serde_json::json!({"jsonrpc":"2.0", "id":first.id,
                        "error":{"code":-32000, "message":"old failure"}})
                } else {
                    serde_json::json!({"jsonrpc":"2.0", "id":first.id, "result":"stale"})
                };
                let stale = format!("{stale}\n");
                let split = if partial { 12 } else { 0 };
                write.write_all(&stale.as_bytes()[..split]).await.unwrap();
                // Deliberately withhold the reply until the NEXT request has
                // reached this same socket; no reconnect can satisfy this.
                let next: RpcRequest =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                assert_eq!(next.method, "NextAction");
                let current = serde_json::json!({"jsonrpc":"2.0", "id":next.id, "result":"fresh"});
                let mut replies = stale.as_bytes()[split..].to_vec();
                replies.extend_from_slice(format!("{current}\n").as_bytes());
                write.write_all(&replies).await.unwrap();
            });
            let mut client = DaemonClient::new(socket);
            client.connect().await.unwrap();
            let deadline = tokio::time::timeout(
                std::time::Duration::from_millis(25),
                client.request("Slow", Value::Null),
            )
            .await;
            assert!(deadline.is_err(), "slow request reaches its deadline");
            assert!(client.is_connected());
            let next = tokio::time::timeout(
                std::time::Duration::from_secs(1),
                client.request("NextAction", Value::Null),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(next, serde_json::json!("fresh"));
            assert!(client.is_connected());
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn eof_during_reply_marks_socket_lost() {
        for partial in [false, true] {
            let dir = crate::test_support::socket_tempdir().unwrap();
            let socket = dir.path().join("daemon.sock");
            let listener = tokio::net::UnixListener::bind(&socket).unwrap();
            let server = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let (read, mut write) = stream.into_split();
                let mut lines = BufReader::new(read).lines();
                lines.next_line().await.unwrap().unwrap();
                if partial {
                    write.write_all(b"{\"jsonrpc\":").await.unwrap();
                }
                // Closing the accepted socket is transport loss even if it
                // occurs partway through a response.
            });
            let mut client = DaemonClient::new(socket);
            client.connect().await.unwrap();
            let error = tokio::time::timeout(
                std::time::Duration::from_secs(1),
                client.request("Closed", Value::Null),
            )
            .await
            .unwrap()
            .unwrap_err();
            assert!(matches!(error, ClientError::ConnectionClosed));
            assert!(client.stream.is_none());
            server.await.unwrap();
        }
    }

    /// #7516: the project MCP calls send the shared method names and typed
    /// params, and decode the daemon's typed answers.
    #[tokio::test]
    async fn project_mcp_calls_send_the_shared_methods_and_decode_the_answers() {
        use rsi_common::mcp_project::{
            ApproveProjectMcpServerParams, ForgetProjectMcpServerParams, ProjectMcpState,
            RevokeProjectMcpServerParams,
        };
        use tokio::net::UnixListener;
        let socket_path = crate::test_support::short_socket_path("project-mcp");
        let listener = UnixListener::bind(&socket_path).unwrap();
        let project = uuid::Uuid::new_v4();
        let fingerprint = "ab".repeat(32);
        let pending = serde_json::json!({
            "project_id": project,
            "project_name": "demo",
            "name": "docs",
            "source": "mcp_json",
            "definition": {
                "transport": "stdio",
                "command": "/usr/bin/docs",
                "args": ["--stdio"],
                "env_names": ["DOCS_TOKEN"],
            },
            "fingerprint": fingerprint,
            "state": "pending",
            "credential": {"id": "proj-0011", "state": "absent", "generation": 0},
        });
        let mut approved = pending.clone();
        approved["state"] = "approved".into();
        approved["approved_at"] = "2026-11-23T00:00:00Z".into();
        let root = serde_json::json!({
            "project_id": project,
            "project_name": "demo",
            "path": "/srv/demo",
            "declared": 1,
            "problems": [".codex/config.toml is not valid TOML"],
        });
        let answers = vec![
            serde_json::json!({"servers": [pending], "roots": [root]}),
            approved,
            serde_json::json!({
                "project_id": project,
                "name": "docs",
                "revoked_at": "2026-11-23T00:00:01Z",
            }),
            serde_json::json!({"project_id": project, "name": "docs", "credential_cleared": true}),
            serde_json::json!({"removed": 2, "credentials_cleared": 1, "remaining": 3}),
            serde_json::json!({"preserved_in": "mcp.project_approvals.malformed"}),
        ];
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (reader, mut writer) = stream.into_split();
            let mut reader = BufReader::new(reader);
            let mut seen = Vec::new();
            for answer in answers {
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                let request: Value = serde_json::from_str(&line).unwrap();
                let response =
                    serde_json::json!({"jsonrpc": "2.0", "id": request["id"], "result": answer});
                writer
                    .write_all(format!("{response}\n").as_bytes())
                    .await
                    .unwrap();
                seen.push(request);
            }
            seen
        });

        let mut client = DaemonClient::new(socket_path.clone()).with_session_token(None);
        client.connect().await.unwrap();
        let listed = client.list_project_mcp_servers().await.unwrap();
        assert_eq!(listed.servers.len(), 1);
        assert_eq!(listed.servers[0].state, ProjectMcpState::Pending);
        assert_eq!(listed.servers[0].fingerprint, fingerprint);
        assert_eq!(listed.roots[0].declared, 1);
        assert_eq!(listed.roots[0].problems.len(), 1);
        let summary = client
            .approve_project_mcp_server(ApproveProjectMcpServerParams {
                project_id: project,
                name: "docs".into(),
                fingerprint: fingerprint.clone(),
            })
            .await
            .unwrap();
        assert_eq!(summary.state, ProjectMcpState::Approved);
        assert!(summary.approved_at.is_some());
        let revoked = client
            .revoke_project_mcp_server_approval(RevokeProjectMcpServerParams {
                project_id: project,
                name: "docs".into(),
            })
            .await
            .unwrap();
        assert_eq!(revoked.name, "docs");
        let forgotten = client
            .forget_project_mcp_server_approval(ForgetProjectMcpServerParams {
                project_id: project,
                name: "docs".into(),
            })
            .await
            .unwrap();
        assert!(forgotten.credential_cleared);
        let pruned = client.prune_project_mcp_approvals().await.unwrap();
        assert_eq!(
            (pruned.removed, pruned.credentials_cleared, pruned.remaining),
            (2, 1, 3)
        );
        let reset = client.reset_project_mcp_approvals().await.unwrap();
        assert_eq!(reset.preserved_in, "mcp.project_approvals.malformed");

        let seen = server.await.unwrap();
        let methods: Vec<_> = seen
            .iter()
            .map(|request| request["method"].clone())
            .collect();
        assert_eq!(
            methods,
            rsi_common::mcp_project::OPERATOR_METHODS
                .iter()
                .map(|method| Value::from(*method))
                .collect::<Vec<_>>()
        );
        assert!(seen[0]["params"].is_null());
        assert_eq!(
            seen[1]["params"],
            serde_json::json!({"project_id": project, "name": "docs", "fingerprint": fingerprint})
        );
        assert_eq!(
            seen[2]["params"],
            serde_json::json!({"project_id": project, "name": "docs"})
        );
        assert_eq!(
            seen[3]["params"],
            serde_json::json!({"project_id": project, "name": "docs"})
        );
        assert!(seen[4]["params"].is_null());
        assert!(seen[5]["params"].is_null());
    }

    /// #2067: the `rsi` client forwards the session token as the request's
    /// transport-only `session_token` (never in params), so the daemon applies
    /// its refusal of operator methods to tokened callers; without a token the
    /// operator's calls are unchanged.
    #[tokio::test]
    async fn the_client_forwards_the_session_token_so_operator_methods_are_refused() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::UnixListener;
        let socket_path = crate::test_support::short_socket_path("token-forward");
        let listener = UnixListener::bind(&socket_path).unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        let log = seen.clone();
        let server = tokio::spawn(async move {
            // Mirrors the daemon's gate: a tokened caller may not call an
            // operator-only method (crates/rsid/src/rpc.rs).
            for _ in 0..2 {
                let (stream, _) = listener.accept().await.unwrap();
                let (reader, mut writer) = stream.into_split();
                let mut line = String::new();
                BufReader::new(reader).read_line(&mut line).await.unwrap();
                let request: Value = serde_json::from_str(&line).unwrap();
                log.lock().unwrap().push(request.clone());
                let response = if request.get("session_token").is_some() {
                    serde_json::json!({"jsonrpc": "2.0", "id": request["id"],
                        "error": {"code": -32602, "message": "not available to session-attributed callers"}})
                } else {
                    serde_json::json!({"jsonrpc": "2.0", "id": request["id"],
                        "result": {"enabled": true, "batch_size": 1, "entries": []}})
                };
                writer
                    .write_all(format!("{response}\n").as_bytes())
                    .await
                    .unwrap();
            }
        });
        let id = uuid::Uuid::new_v4();
        let mut tokened =
            DaemonClient::new(socket_path.clone()).with_session_token(Some("synthetic-token"));
        assert!(tokened.is_session_attributed());
        tokened.connect().await.unwrap();
        let refused = tokened.get_rolling_queue_entries(&[id]).await.unwrap_err();
        assert!(matches!(refused, ClientError::Rpc { code: -32602, .. }));
        assert!(!format!("{refused:?}").contains("synthetic-token"));
        let mut operator = DaemonClient::new(socket_path.clone()).with_session_token(None);
        operator.connect().await.unwrap();
        let answered = operator.get_rolling_queue_entries(&[id]).await.unwrap();
        assert!(answered.entries.is_empty());
        server.await.unwrap();
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0]["session_token"], "synthetic-token");
        assert!(
            seen[0]["params"]
                .to_string()
                .find("synthetic-token")
                .is_none()
        );
        assert!(seen[1].get("session_token").is_none());
        // #2068: a watch names its entries instead of reading a newest page.
        assert_eq!(seen[1]["params"]["entry_ids"], serde_json::json!([id]));
    }

    /// The environment variable that names the child run of the next test.
    const TOKEN_CHILD_MARKER: &str = "SEED_TUI_TOKEN_CHILD_SOCKET";

    /// The operator's client never reads `SEED_SESSION_TOKEN`: this test runs
    /// the child below in a fresh process whose environment carries the
    /// variable and fails if the child saw a token on the wire.
    #[test]
    fn a_session_token_in_the_environment_is_not_sent() {
        let exe = std::env::current_exe().unwrap();
        let name = module_path!()
            .split_once("::")
            .map_or("", |(_, rest)| rest)
            .to_string()
            + "::token_child";
        let marker = crate::test_support::short_socket_path("token-env");
        let output = std::process::Command::new(exe)
            .args(["--exact", &name, "--test-threads=1", "--nocapture"])
            .env(TOKEN_CHILD_MARKER, &marker)
            .env(
                rsi_common::identity::ENV_SESSION_TOKEN,
                "env-synthetic-token",
            )
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout).to_string();
        assert!(output.status.success(), "child failed: {text}");
        assert!(
            text.contains("token child checked"),
            "child did not run: {text}"
        );
    }

    /// The child of `a_session_token_in_the_environment_is_not_sent`: it does
    /// nothing in an ordinary run.
    #[tokio::test]
    async fn token_child() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::UnixListener;
        let Some(socket_path) =
            rsi_common::identity::env_var_os(TOKEN_CHILD_MARKER).map(PathBuf::from)
        else {
            return;
        };
        assert_eq!(
            rsi_common::identity::env_var(rsi_common::identity::ENV_SESSION_TOKEN)
                .ok()
                .as_deref(),
            Some("env-synthetic-token"),
            "the parent set the variable"
        );
        let listener = UnixListener::bind(&socket_path).unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (reader, mut writer) = stream.into_split();
            let mut line = String::new();
            BufReader::new(reader).read_line(&mut line).await.unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            let response = serde_json::json!({"jsonrpc": "2.0", "id": request["id"],
                "error": {"code": -32601, "message": "Method not found: GetHealthStatus"}});
            writer
                .write_all(format!("{response}\n").as_bytes())
                .await
                .unwrap();
            request
        });
        let mut client = DaemonClient::new(socket_path);
        assert!(!client.is_session_attributed());
        client.connect().await.unwrap();
        let _ = client.get_health_status().await;
        let request = server.await.unwrap();
        assert!(request.get("session_token").is_none());
        assert!(!request.to_string().contains("env-synthetic-token"));
        println!("token child checked");
    }

    #[tokio::test]
    async fn discover_models_capabilities_decode_live_metadata_and_legacy_daemons() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::UnixListener;
        let socket_path = crate::test_support::short_socket_path("model-effort");
        let listener = UnixListener::bind(&socket_path).unwrap();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (reader, mut writer) = stream.into_split();
            let mut reader = BufReader::new(reader);
            for result in [
                serde_json::json!({
                    "models": [["gpt-6.1-sol", "GPT-6.1 Sol"]],
                    "effort_capabilities": [{"model": "gpt-6.1-sol",
                        "supported_efforts": ["low", "medium", "high", "xhigh", "max", "ultra"],
                        "default_effort": "low"}]
                }),
                serde_json::json!([["gpt-6.1-sol", "GPT-6.1 Sol"]]),
            ] {
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                let request: Value = serde_json::from_str(&line).unwrap();
                assert_eq!(request["method"], "DiscoverModels");
                assert_eq!(request["params"]["include_capabilities"], true);
                assert_eq!(request["params"]["provider"], "Codex");
                writer
                    .write_all(
                        format!(
                            "{}\n",
                            serde_json::json!({
                                "jsonrpc": "2.0", "id": request["id"], "result": result
                            })
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
            }
        });
        let mut client = DaemonClient::new(socket_path.clone());
        client.connect().await.unwrap();
        let live = client
            .discover_models_with_capabilities(SessionProvider::Codex)
            .await
            .unwrap();
        assert_eq!(
            live.models,
            vec![("gpt-6.1-sol".into(), "GPT-6.1 Sol".into())]
        );
        assert_eq!(
            live.effort_capabilities[0].supported_efforts,
            ["low", "medium", "high", "xhigh", "max", "ultra"]
        );
        assert_eq!(
            live.effort_capabilities[0].default_effort.as_deref(),
            Some("low")
        );
        let legacy = client
            .discover_models_with_capabilities(SessionProvider::Codex)
            .await
            .unwrap();
        assert_eq!(legacy.models, live.models);
        assert_eq!(legacy.effort_capabilities, Vec::new());
        server.await.unwrap();
        std::fs::remove_file(socket_path).unwrap();
    }

    #[test]
    fn operator_pause_info_labels_age_level_and_held_succession() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-10-07T12:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let info: OperatorPauseInfo = serde_json::from_value(serde_json::json!({
            "session_id": uuid::Uuid::new_v4(),
            "pause_level": "hard",
            "since": "2026-09-30T12:00:00.000000000Z",
            "set_by": "operator",
            "held_succession": true,
        }))
        .unwrap();
        assert_eq!(info.seat_label(now), "HARD 7d HELD");
        assert_eq!(
            info.describe(now),
            "HARD operator pause set by operator 7d ago; a manager succession is held behind it"
        );
        let soft = OperatorPauseInfo {
            pause_level: OperatorPauseLevel::Soft,
            since: Some("2026-10-07T09:30:00Z".into()),
            set_by: Some("operator".into()),
            held_succession: false,
        };
        assert_eq!(soft.seat_label(now), "SOFT 2h");
        // An older daemon sends only the level.
        let legacy: OperatorPauseInfo =
            serde_json::from_value(serde_json::json!({"pause_level": "soft"})).unwrap();
        assert_eq!(legacy.seat_label(now), "SOFT");
        assert_eq!(
            OperatorPauseInfo::level_only(OperatorPauseLevel::None).seat_label(now),
            ""
        );
    }

    #[tokio::test]
    async fn operator_pause_rpcs_send_strength_and_decode_readback() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::UnixListener;

        let socket_path = crate::test_support::short_socket_path("operator-pause");
        let listener = UnixListener::bind(&socket_path).unwrap();
        let session_id = uuid::Uuid::new_v4();
        let effective = uuid::Uuid::new_v4();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (reader, mut writer) = stream.into_split();
            let mut reader = BufReader::new(reader);
            let mut requests = Vec::new();
            for _ in 0..4 {
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                let request: Value = serde_json::from_str(&line).unwrap();
                let result = match request["method"].as_str().unwrap() {
                    "GetOperatorPause" => {
                        serde_json::json!({"session_id": session_id, "pause_level": "hard"})
                    }
                    "SetOperatorPause" => {
                        serde_json::json!({"session_id": effective, "requested_session_id": session_id, "pause_level": "soft"})
                    }
                    _ => Value::Null,
                };
                writer
                    .write_all(
                        format!("{}\n", serde_json::json!({"jsonrpc": "2.0", "id": request["id"], "result": result})).as_bytes(),
                    )
                    .await
                    .unwrap();
                requests.push(request);
            }
            requests
        });

        let mut client = DaemonClient::new(socket_path.clone());
        client.connect().await.unwrap();
        client
            .interrupt_session_with_pause(session_id, false)
            .await
            .unwrap();
        client.interrupt_session(session_id).await.unwrap();
        assert_eq!(
            client.get_operator_pause(session_id).await.unwrap(),
            OperatorPauseLevel::Hard
        );
        assert_eq!(
            client
                .set_operator_pause(session_id, OperatorPauseLevel::Soft)
                .await
                .unwrap(),
            (effective, OperatorPauseLevel::Soft)
        );
        let requests = server.await.unwrap();
        std::fs::remove_file(socket_path).unwrap();

        assert_eq!(requests[0]["method"], "InterruptSession");
        assert_eq!(
            requests[0]["params"],
            serde_json::json!({"session_id": session_id, "pause_level": "soft"})
        );
        assert_eq!(
            requests[1]["params"],
            serde_json::json!({"session_id": session_id, "pause_level": "hard"})
        );
        assert_eq!(requests[2]["method"], "GetOperatorPause");
        assert_eq!(requests[3]["method"], "SetOperatorPause");
        assert_eq!(
            requests[3]["params"],
            serde_json::json!({"session_id": session_id, "pause_level": "soft"})
        );
    }

    fn rpc_error_with(data: Option<Value>) -> ClientError {
        ClientError::Rpc {
            code: -32000,
            message: "turn_attempt_uncertain".into(),
            data,
        }
    }

    #[test]
    fn turn_attempt_uncertain_decodes_code_invocation_and_replayed() {
        let invocation = uuid::Uuid::new_v4();
        let error = rpc_error_with(Some(serde_json::json!({
            "code": "turn_attempt_uncertain",
            "detail": "the attempt was committed",
            "invocation_id": invocation.to_string(),
            "replayed": true
        })));
        assert_eq!(error.data_code(), Some("turn_attempt_uncertain"));
        assert_eq!(error.data_invocation_id(), Some(invocation));
        assert_eq!(error.data_replayed(), Some(true));
        assert!(error.is_turn_attempt_uncertain());
        let first = rpc_error_with(Some(serde_json::json!({
            "code": "turn_attempt_uncertain",
            "invocation_id": invocation.to_string(),
            "replayed": false
        })));
        assert_eq!(first.data_replayed(), Some(false));
    }

    #[test]
    fn turn_attempt_uncertain_decoders_refuse_absent_and_malformed_data() {
        let no_data = rpc_error_with(None);
        assert_eq!(no_data.data_code(), None);
        assert_eq!(no_data.data_invocation_id(), None);
        assert_eq!(no_data.data_replayed(), None);
        assert_eq!(no_data.data_targets(), None);
        assert!(!no_data.is_turn_attempt_uncertain());
        let malformed = rpc_error_with(Some(serde_json::json!({
            "code": 7,
            "invocation_id": "not-a-uuid",
            "replayed": "yes",
            "targets": "none"
        })));
        assert_eq!(malformed.data_code(), None);
        assert_eq!(malformed.data_invocation_id(), None);
        assert_eq!(malformed.data_replayed(), None);
        assert_eq!(malformed.data_targets(), None);
        assert!(!malformed.is_turn_attempt_uncertain());
        let other_code = rpc_error_with(Some(serde_json::json!({"code": "stale_invocation"})));
        assert!(!other_code.is_turn_attempt_uncertain());
        assert!(!ClientError::NotConnected.is_turn_attempt_uncertain());
        assert_eq!(ClientError::Timeout(5).data_code(), None);
    }

    #[test]
    fn stop_targets_decode_each_entry_and_refuse_a_malformed_one() {
        let session = uuid::Uuid::new_v4();
        let invocation = uuid::Uuid::new_v4();
        let error = rpc_error_with(Some(serde_json::json!({
            "targets": [
                {"session_id": session.to_string(), "invocation_id": invocation.to_string(),
                 "state": "alive", "reason": "still running"},
                {"state": "unknown", "reason": "no probe"}
            ]
        })));
        assert_eq!(
            error.data_targets(),
            Some(vec![
                StopTargetView {
                    session_id: Some(session),
                    invocation_id: Some(invocation),
                    state: "alive".into(),
                    reason: "still running".into(),
                },
                StopTargetView {
                    session_id: None,
                    invocation_id: None,
                    state: "unknown".into(),
                    reason: "no probe".into(),
                },
            ])
        );
        let empty = rpc_error_with(Some(serde_json::json!({"targets": []})));
        assert_eq!(empty.data_targets(), Some(Vec::new()));
        let malformed = rpc_error_with(Some(serde_json::json!({
            "targets": [{"state": "clear"}]
        })));
        assert_eq!(malformed.data_targets(), None);
        let bad_id = rpc_error_with(Some(serde_json::json!({
            "targets": [{"session_id": "x", "state": "clear", "reason": "r"}]
        })));
        assert_eq!(bad_id.data_targets(), None);
    }

    #[test]
    fn pause_recorded_and_detail_decode_true_false_null_and_malformed() {
        let decode = |data: serde_json::Value| {
            let error = rpc_error_with(Some(data));
            (
                error.data_pause_recorded(),
                error.data_detail().map(str::to_owned),
            )
        };
        let detail = |text: &str| Some(text.to_owned());
        assert_eq!(
            decode(serde_json::json!({"pause_recorded": true, "detail": "d"})),
            (Some(true), detail("d"))
        );
        assert_eq!(
            decode(serde_json::json!({"pause_recorded": false, "detail": "d"})),
            (Some(false), detail("d"))
        );
        assert_eq!(
            decode(serde_json::json!({"pause_recorded": null, "detail": "d"})),
            (None, detail("d"))
        );
        assert_eq!(decode(serde_json::json!({"code": "x"})), (None, None));
        assert_eq!(
            decode(serde_json::json!({"pause_recorded": "true", "detail": 7})),
            (None, None)
        );
        assert_eq!(rpc_error_with(None).data_pause_recorded(), None);
        assert_eq!(ClientError::NotConnected.data_detail(), None);
    }

    #[test]
    fn preserved_startup_sessions_decode_valid_entries_and_skip_the_rest() {
        let first = uuid::Uuid::new_v4();
        let second = uuid::Uuid::new_v4();
        let named = |session_id, reason: &str| PreservedStartupSession {
            session_id,
            reason: reason.to_string(),
        };
        assert_eq!(
            parse_preserved_startup_sessions(&serde_json::json!({
                "startup_recovery_preserved_sessions": [
                    {"session_id": first, "invocation_id": null, "reason": "foreign scope"},
                    {"session_id": "not-a-uuid", "reason": "skipped"},
                    {"reason": "no id"},
                    "text",
                    {"session_id": second, "reason": 7},
                ]
            })),
            vec![named(first, "foreign scope"), named(second, "")]
        );
        for malformed in [
            serde_json::json!({}),
            serde_json::json!({"startup_recovery_preserved_sessions": null}),
            serde_json::json!({"startup_recovery_preserved_sessions": "all"}),
            serde_json::json!({"startup_recovery_preserved_sessions": {"session_id": first}}),
            serde_json::json!({"startup_recovery_preserved_sessions": []}),
            serde_json::json!(null),
        ] {
            assert_eq!(parse_preserved_startup_sessions(&malformed), Vec::new());
        }
    }

    #[test]
    fn the_question_publication_id_is_read_from_the_raw_session_answer() {
        let publication = uuid::Uuid::new_v4();
        assert_eq!(
            parse_pending_question_publication_id(&serde_json::json!({
                "pending_question": {"questions": []},
                "pending_question_publication_id": publication,
            })),
            Some(publication)
        );
        for none in [
            serde_json::json!({"pending_question": {"questions": []}}),
            serde_json::json!({"pending_question_publication_id": null}),
            serde_json::json!({"pending_question_publication_id": "not-a-uuid"}),
            serde_json::json!({"pending_question_publication_id": 7}),
            serde_json::json!(null),
        ] {
            assert_eq!(parse_pending_question_publication_id(&none), None, "{none}");
        }
    }

    #[test]
    fn an_accepted_answer_decodes_the_invocation_the_replay_flag_and_null() {
        let invocation = uuid::Uuid::new_v4();
        let recorded = |invocation_id, replayed| AnswerQuestionOutcome::Recorded {
            invocation_id,
            replayed,
        };
        assert_eq!(
            parse_answer_question_reply(&serde_json::json!({
                "invocation_id": invocation, "delivery": "uncertain", "replayed": false,
            })),
            recorded(Some(invocation), false)
        );
        assert_eq!(
            parse_answer_question_reply(&serde_json::json!({
                "invocation_id": invocation, "delivery": "uncertain", "replayed": true,
            })),
            recorded(Some(invocation), true)
        );
        assert_eq!(
            parse_answer_question_reply(&Value::Null),
            AnswerQuestionOutcome::OlderDaemon
        );
        // An accepted answer the terminal cannot read in full is still accepted.
        assert_eq!(
            parse_answer_question_reply(&serde_json::json!({"invocation_id": "not-a-uuid"})),
            recorded(None, false)
        );
        assert_eq!(
            parse_answer_question_reply(&serde_json::json!({"replayed": "yes"})),
            recorded(None, false)
        );
    }

    #[tokio::test]
    async fn an_answer_carries_its_publication_and_a_lost_reply_is_not_sent_again() {
        let dir = crate::test_support::socket_tempdir().unwrap();
        let socket = dir.path().join("daemon.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let invocation = uuid::Uuid::new_v4();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut lines = BufReader::new(read).lines();
            let first: RpcRequest =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            let reply = serde_json::json!({"jsonrpc":"2.0", "id":first.id, "result":{
                "invocation_id": invocation, "delivery": "uncertain", "replayed": false}});
            write
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .unwrap();
            // The second answer is read whole and its reply is lost.
            let second: RpcRequest =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            drop(lines);
            drop(write);
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(100), listener.accept())
                    .await
                    .is_err(),
                "an answer whose reply was lost is not sent again on a new connection"
            );
            (first, second)
        });
        let mut client = DaemonClient::new(socket);
        client.connect().await.unwrap();
        let (session, publication) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        let outcome = client
            .answer_question(session, "teal".to_owned(), publication)
            .await
            .unwrap();
        assert_eq!(
            outcome,
            AnswerQuestionOutcome::Recorded {
                invocation_id: Some(invocation),
                replayed: false
            }
        );
        let error = client
            .answer_question(session, "teal".to_owned(), publication)
            .await
            .unwrap_err();
        assert!(matches!(error, ClientError::ConnectionClosed), "{error}");
        assert!(error.outcome_unknown());
        let (first, second) = server.await.unwrap();
        assert_eq!(first.method, "AnswerQuestion");
        assert_eq!(
            first.params,
            serde_json::json!({
                "session_id": session,
                "response_text": "teal",
                "publication_id": publication,
            })
        );
        assert_eq!(second.params, first.params);
    }

    /// Serve one connection: answer each request with the next of `results`
    /// and hand the requests back.
    fn answer_in_turn(
        listener: tokio::net::UnixListener,
        results: Vec<Value>,
    ) -> tokio::task::JoinHandle<Vec<RpcRequest>> {
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut lines = BufReader::new(read).lines();
            let mut requests = Vec::new();
            for result in results {
                let request: RpcRequest =
                    serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                let reply = serde_json::json!({"jsonrpc":"2.0", "id":&request.id, "result":result});
                write
                    .write_all(format!("{reply}\n").as_bytes())
                    .await
                    .unwrap();
                requests.push(request);
            }
            requests
        })
    }

    // The three tests below answer as seedd does in
    // crates/seedd/src/session_edits.rs; each fixture names its line there.

    #[tokio::test]
    async fn a_rename_reply_of_ok_true_is_done_and_ok_false_is_an_error() {
        let dir = crate::test_support::socket_tempdir().unwrap();
        let socket = dir.path().join("daemon.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let server = answer_in_turn(
            listener,
            vec![
                // session_edits.rs:71, `Ok(json!({ "ok": true }))`.
                serde_json::json!({ "ok": true }),
                // The other value of that field; seedd never builds it.
                serde_json::json!({ "ok": false }),
            ],
        );
        let mut client = DaemonClient::new(socket);
        client.connect().await.unwrap();
        let session = uuid::Uuid::new_v4();
        client.update_session_title(session, "first").await.unwrap();
        let error = client
            .update_session_title(session, "second")
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Protocol error: the daemon did not store the title (ok: false)"
        );
        assert!(!error.outcome_unknown(), "the daemon answered");
        client.disconnect();
        let requests = server.await.unwrap();
        assert_eq!(requests[0].method, "UpdateSessionTitle");
        // seedd reads `session_id` and `title` (session_edits.rs:20-24).
        assert_eq!(
            requests[0].params,
            serde_json::json!({"session_id": session, "title": "first"})
        );
    }

    #[tokio::test]
    async fn a_pin_reply_decodes_a_timestamp_and_null() {
        let dir = crate::test_support::socket_tempdir().unwrap();
        let socket = dir.path().join("daemon.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        // The store's string, `Utc::now().to_rfc3339()`
        // (crates/rsid-store/src/store/sessions.rs:3073).
        let stamp = "2026-12-25T06:30:00.123456789+00:00";
        let server = answer_in_turn(
            listener,
            vec![
                // session_edits.rs:83, `Ok(json!({ "pinned_at": pinned_at }))`.
                serde_json::json!({ "pinned_at": stamp }),
                serde_json::json!({ "pinned_at": null }),
            ],
        );
        let mut client = DaemonClient::new(socket);
        client.connect().await.unwrap();
        let session = uuid::Uuid::new_v4();
        assert_eq!(
            client.toggle_pin(session).await.unwrap(),
            Some(stamp.to_owned())
        );
        assert_eq!(client.toggle_pin(session).await.unwrap(), None);
        client.disconnect();
        let requests = server.await.unwrap();
        assert_eq!(requests[0].method, "TogglePin");
        // seedd reads `session_id` (session_edits.rs:26-29).
        assert_eq!(
            requests[0].params,
            serde_json::json!({"session_id": session})
        );
    }

    #[tokio::test]
    async fn a_rename_reply_without_a_true_or_false_ok_is_an_error() {
        let dir = crate::test_support::socket_tempdir().unwrap();
        let socket = dir.path().join("daemon.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let no_field = "Protocol error: the daemon's answer does not say whether the title was stored (no ok field)";
        let no_bool = "Protocol error: the daemon's answer does not say whether the title was stored (ok is neither true nor false)";
        let cases = [
            (Value::Null, no_field),
            (serde_json::json!({}), no_field),
            (serde_json::json!({ "renamed": true }), no_field),
            (serde_json::json!({ "ok": null }), no_bool),
            (serde_json::json!({ "ok": "true" }), no_bool),
        ];
        let server = answer_in_turn(
            listener,
            cases.iter().map(|(reply, _)| reply.clone()).collect(),
        );
        let mut client = DaemonClient::new(socket);
        client.connect().await.unwrap();
        let session = uuid::Uuid::new_v4();
        for (reply, line) in &cases {
            let error = client
                .update_session_title(session, "title")
                .await
                .unwrap_err();
            assert_eq!(&error.to_string(), line, "{reply}");
            assert!(matches!(error, ClientError::Protocol(_)), "{reply}");
        }
        client.disconnect();
        assert_eq!(server.await.unwrap().len(), cases.len());
    }

    #[tokio::test]
    async fn a_pin_reply_without_a_time_or_null_pinned_at_is_an_error() {
        let dir = crate::test_support::socket_tempdir().unwrap();
        let socket = dir.path().join("daemon.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let no_field = "Protocol error: the daemon's answer does not say whether the session is pinned (no pinned_at field)";
        let no_time = "Protocol error: the daemon's answer does not say whether the session is pinned (pinned_at is neither a time nor null)";
        let cases = [
            (Value::Null, no_field),
            (serde_json::json!({}), no_field),
            (serde_json::json!({ "pinned": true }), no_field),
            (serde_json::json!({ "pinned_at": true }), no_time),
            (serde_json::json!({ "pinned_at": 1798180200 }), no_time),
        ];
        let server = answer_in_turn(
            listener,
            cases.iter().map(|(reply, _)| reply.clone()).collect(),
        );
        let mut client = DaemonClient::new(socket);
        client.connect().await.unwrap();
        let session = uuid::Uuid::new_v4();
        for (reply, line) in &cases {
            let error = client.toggle_pin(session).await.unwrap_err();
            assert_eq!(&error.to_string(), line, "{reply}");
            assert!(matches!(error, ClientError::Protocol(_)), "{reply}");
        }
        client.disconnect();
        assert_eq!(server.await.unwrap().len(), cases.len());
    }

    #[tokio::test]
    async fn the_history_lists_decode_an_empty_list_and_rows_as_seedd_sends_them() {
        use rsi_common::types::SessionStatus;
        let dir = crate::test_support::socket_tempdir().unwrap();
        let socket = dir.path().join("daemon.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let project = uuid::Uuid::new_v4();
        // The row seedd's own test stores (crates/seedd/tests/session_edits.rs:59-63),
        // read into the shared `Session`.
        let stored = |status: SessionStatus| -> Session {
            serde_json::from_value(serde_json::json!({
                "id": uuid::Uuid::new_v4(), "status": status, "project_id": project,
                "query": "fixture", "working_dir": "/tmp/seedd-work", "title": "original",
                "created_at": "2026-12-25T06:00:00Z", "updated_at": "2026-12-25T06:00:00Z",
            }))
            .unwrap()
        };
        let archived = stored(SessionStatus::Archived);
        let deleted = stored(SessionStatus::Deleted);
        // A row with only the fields that have no default.
        let bare = uuid::Uuid::new_v4();
        let server = answer_in_turn(
            listener,
            vec![
                serde_json::json!([]),
                // session_edits.rs:103, `Ok(serde_json::to_value(sessions)?)`.
                serde_json::to_value(vec![archived.clone()]).unwrap(),
                serde_json::json!([]),
                serde_json::to_value(vec![deleted.clone()]).unwrap(),
                serde_json::json!([{
                    "id": bare, "status": SessionStatus::Deleted,
                    "query": "fixture", "working_dir": "/tmp/seedd-work",
                    "created_at": "2026-12-25T06:00:00Z", "updated_at": "2026-12-25T06:00:00Z",
                }]),
            ],
        );
        let mut client = DaemonClient::new(socket);
        client.connect().await.unwrap();

        assert!(
            client
                .list_archived_sessions(None)
                .await
                .unwrap()
                .is_empty()
        );
        let rows = client.list_archived_sessions(Some(project)).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, archived.id);
        assert_eq!(rows[0].status, SessionStatus::Archived);
        assert_eq!(rows[0].title.as_deref(), Some("original"));
        assert_eq!(rows[0].project_id, Some(project));
        assert_eq!(rows[0].pinned_at, None);

        assert!(client.list_deleted_sessions(None).await.unwrap().is_empty());
        let rows = client.list_deleted_sessions(Some(project)).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, deleted.id);
        assert_eq!(rows[0].status, SessionStatus::Deleted);
        let rows = client.list_deleted_sessions(None).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, bare);
        assert_eq!(rows[0].title, None);

        client.disconnect();
        let requests = server.await.unwrap();
        let sent: Vec<(&str, &Value)> = requests
            .iter()
            .map(|request| (request.method.as_str(), &request.params))
            .collect();
        // seedd takes no params, `{}`, or `project_id` alone, and refuses any
        // other field (session_edits.rs:31-35 and 85-90).
        let (all, one) = (
            serde_json::json!({}),
            serde_json::json!({"project_id": project}),
        );
        assert_eq!(
            sent,
            [
                ("ListArchivedSessions", &all),
                ("ListArchivedSessions", &one),
                ("ListDeletedSessions", &all),
                ("ListDeletedSessions", &one),
                ("ListDeletedSessions", &all),
            ]
        );
    }

    #[test]
    fn reclaim_prepared_hint_is_narrow_and_bounded() {
        let pending = ClientError::Rpc {
            code: -32603,
            message: "sandbox_custody:reclaim_prepared".into(),
            data: Some(serde_json::json!({
                "kind": "sandbox_custody",
                "error": { "code": "reclaim_prepared" },
                "retry_after_ms": 1_000
            })),
        };
        assert_eq!(pending.reclaim_prepared_retry_ms(), Some(1_000));
        let unrelated = ClientError::Rpc {
            code: -32603,
            message: "sandbox_custody:custody_changed".into(),
            data: Some(serde_json::json!({
                "kind": "sandbox_custody",
                "error": { "code": "custody_changed" },
                "retry_after_ms": 1_000
            })),
        };
        assert_eq!(unrelated.reclaim_prepared_retry_ms(), None);
    }

    #[test]
    fn archive_cleanup_error_decoder_is_narrow_and_validated() {
        let safe = ArchiveCleanupErrorV1 {
            version: rsi_common::archive_cleanup::ARCHIVE_CLEANUP_SCHEMA_VERSION,
            safe_code: rsi_common::archive_cleanup::ArchiveCleanupSafeCodeV1::WorktreeDirty,
            run_id: None,
            phase: None,
            retryable: true,
            next_action: "Stop competing maintenance, then retry archive.".into(),
        };
        let error = ClientError::Rpc {
            code: -32071,
            message: "archive_cleanup_worktree_dirty".into(),
            data: Some(serde_json::to_value(&safe).unwrap()),
        };
        assert_eq!(error.archive_cleanup_error(), Some(safe));

        let unrelated = ClientError::Rpc {
            code: -32071,
            message: "unrelated".into(),
            data: Some(serde_json::json!({"version": 1, "detail": "raw"})),
        };
        assert!(unrelated.archive_cleanup_error().is_none());
    }

    #[test]
    fn the_default_socket_is_the_one_the_identity_module_resolves() {
        assert_eq!(
            DaemonClient::default_socket_path(),
            rsi_common::identity::resolve_socket_path()
        );
    }

    #[test]
    fn an_old_socket_variable_changes_nothing() {
        let old = [
            concat!("RSI", "_DAEMON_SOCKET_PATH"),
            concat!("RSI", "_SOCKET"),
            concat!("MOTHERSHIP", "_SOCKET"),
            concat!("FLYWHEEL", "_SOCKET"),
        ];
        for name in old {
            assert!(
                rsi_common::identity::env_var(name).is_err(),
                "{name} answered as set"
            );
            assert!(rsi_common::identity::env_var_os(name).is_none());
        }
        let refused = rsi_common::identity::env_names_refused();
        for name in old {
            assert!(
                refused.iter().any(|seen| seen == name),
                "{name} not refused"
            );
        }
        assert_eq!(
            DaemonClient::default_socket_path(),
            rsi_common::identity::resolve_socket_path()
        );
    }

    #[test]
    fn test_client_initially_disconnected() {
        let client = DaemonClient::new(PathBuf::from("/tmp/test.sock"));
        assert!(!client.is_connected());
    }

    #[test]
    fn test_client_disconnect() {
        let mut client = DaemonClient::new(PathBuf::from("/tmp/test.sock"));
        client.disconnect();
        assert!(!client.is_connected());
    }

    #[tokio::test]
    async fn get_issue_in_project_decodes_option_row_and_typed_foreign_error_over_socket() {
        use rsi_common::issue_workspace::{
            IssueWorkspaceErrorCodeV1, IssueWorkspaceReadinessV1, IssueWorkspaceRowV1,
        };
        use rsi_common::types::{Issue, IssueStatus};
        use tokio::net::UnixListener;
        use uuid::Uuid;

        let directory = crate::test_support::short_socket_dir("rsi-issue-workspace-");
        let socket_path = directory.path().join("issue-workspace.sock");
        let listener = UnixListener::bind(&socket_path).unwrap();
        let project_id = Uuid::new_v4();
        let issue_id = Uuid::new_v4();
        let missing_id = Uuid::new_v4();
        let foreign_id = Uuid::new_v4();
        let now = chrono::Utc::now();
        let row = IssueWorkspaceRowV1 {
            issue: Issue {
                id: issue_id,
                project_id,
                display_number: 91,
                title: "Socket-decoded Issue row".to_string(),
                body: "Exact nested workspace row".to_string(),
                priority: Some(2),
                labels: vec!["wire".to_string()],
                assignee: Some("operator".to_string()),
                status: IssueStatus::Open,
                created_by_session_id: None,
                idea_id: None,
                source_event_id: None,
                source_finding_ref: None,
                created_at: now,
                updated_at: now,
                closed_at: None,
                archived_at: None,
                row_version: 1,
            },
            readiness: IssueWorkspaceReadinessV1::Ready,
            open_blocker_count: 0,
            dependent_count: 2,
        };
        let expected_row = row.clone();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read_half, mut write_half) = stream.into_split();
            let mut reader = BufReader::new(read_half);
            for (expected_issue_id, response) in [
                (issue_id, Ok(serde_json::to_value(Some(row)).unwrap())),
                (missing_id, Ok(Value::Null)),
                (
                    foreign_id,
                    Err(IssueWorkspaceErrorV1 {
                        code: IssueWorkspaceErrorCodeV1::NotFoundInProject,
                        issue_id: Some(foreign_id),
                        expected_row_version: None,
                        actual_row_version: None,
                        retryable: false,
                        next_action: "refresh the project Issue list".to_string(),
                    }),
                ),
            ] {
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                let request: RpcRequest = serde_json::from_str(line.trim()).unwrap();
                assert_eq!(request.method, "GetIssueInProject");
                assert_eq!(
                    request.params.get("project_id"),
                    Some(&serde_json::json!(project_id))
                );
                assert_eq!(
                    request.params.get("issue_id"),
                    Some(&serde_json::json!(expected_issue_id))
                );
                let response = match response {
                    Ok(result) => serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": request.id,
                        "result": result
                    }),
                    Err(error) => serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": request.id,
                        "error": {
                            "code": -32602,
                            "message": "Issue is not in this project",
                            "data": error
                        }
                    }),
                };
                write_half
                    .write_all(format!("{}\n", response).as_bytes())
                    .await
                    .unwrap();
            }
        });

        let mut client = DaemonClient::new(socket_path);
        client.connect().await.unwrap();
        let selected = client
            .get_issue_in_project(GetIssueInProjectRequestV1 {
                project_id,
                issue_id,
            })
            .await
            .unwrap();
        assert_eq!(selected, Some(expected_row));
        let missing = client
            .get_issue_in_project(GetIssueInProjectRequestV1 {
                project_id,
                issue_id: missing_id,
            })
            .await
            .unwrap();
        assert_eq!(missing, None);
        let foreign = client
            .get_issue_in_project(GetIssueInProjectRequestV1 {
                project_id,
                issue_id: foreign_id,
            })
            .await
            .expect_err("foreign-project Issue must remain typed");
        assert_eq!(
            foreign.issue_workspace_error().map(|error| error.code),
            Some(IssueWorkspaceErrorCodeV1::NotFoundInProject)
        );
        server.await.unwrap();
    }

    #[test]
    fn settlement_client_accepts_v1_and_rejects_future_wire_versions() {
        let valid = serde_json::json!([{
            "schema_version": 1,
            "policy_version": 1,
            "repository_identity": "/tmp/repository/.git",
            "canonical_repo_dir": "/tmp/repository",
            "live_roots": 2,
            "terminal_roots": 1
        }]);
        let decoded = decode_source_worktree_cohorts(valid.clone()).expect("V1 cohort response");
        assert_eq!(decoded.len(), 1);

        let mut future = valid;
        future[0]["schema_version"] = serde_json::json!(2);
        assert!(
            decode_source_worktree_cohorts(future).is_err(),
            "future settlement schema must fail closed"
        );
    }

    #[test]
    fn settlement_audit_client_decodes_v1_with_a_retained_root_7315() {
        let digest = format!("sha256:{}", "a".repeat(64));
        let audit = |diagnostic: Option<&str>| {
            serde_json::json!({
                "schema_version": 1,
                "policy_version": 1,
                "repository_identity": "/tmp/repository/.git",
                "canonical_repo_dir": "/tmp/repository",
                "target_ref": null,
                "target_oid": null,
                "plan_digest": digest.clone(),
                "authorization_phrase": null,
                "writes": 0,
                "applyable": false,
                "counts": {
                    "observed": 1,
                    "eligible": 0,
                    "retained": 1,
                    "settled": 0,
                    "refused": 0,
                    "recovery_required": 0,
                    "unattempted": 0
                },
                "items": [{
                    "session_id": "01234567-89ab-cdef-0123-456789abcdef",
                    "status": "Completed",
                    "updated_at": "2026-01-01T00:00:00.000000000Z",
                    "custody_id": "11234567-89ab-cdef-0123-456789abcdef",
                    "custody_generation": 1,
                    "scheduled_dependency_count": 0,
                    "scheduled_dependency_digest":
                        "sha256:b50aed72a3b9d4061f8e64f357fb844a53b5eb2cab0e3d096ccc69df32804464",
                    "session_path_dependency_count": 0,
                    "session_path_dependency_digest":
                        "sha256:0e5423a9bb812d9269312036f215ed83396b3c8ce6df34c2c682edcbc8efddcd",
                    "sandbox_root": "/tmp/sandbox",
                    "source_ref": "refs/heads/rsi/source-7315",
                    "source_oid": null,
                    "clean_state_digest": null,
                    "proof": "none",
                    "evidence_digest": digest.clone(),
                    "disposition": "target_unavailable",
                    "diagnostic": diagnostic
                }],
                "refusal": "target_tip_unresolved: no tip"
            })
        };

        // #7315: an older daemon's baseline V1 report has no cause and must still decode.
        let baseline = decode_source_worktree_audit(audit(None)).expect("baseline V1 audit");
        assert_eq!(baseline.items.len(), 1);
        assert!(baseline.items[0].diagnostic.is_none());
        assert!(baseline.clone().validate_wire().is_ok());

        // #7315: the newer daemon names the cause inside the unchanged V1 diagnostic.
        let produced = audit(Some(
            "check=target_unavailable cause=target_tip_unresolved target_ref=none fetch=ok; \
             detail=no tip",
        ));
        let baseline_keys = [
            "clean_state_digest",
            "custody_generation",
            "custody_id",
            "diagnostic",
            "disposition",
            "evidence_digest",
            "proof",
            "sandbox_root",
            "scheduled_dependency_count",
            "scheduled_dependency_digest",
            "session_id",
            "session_path_dependency_count",
            "session_path_dependency_digest",
            "source_oid",
            "source_ref",
            "status",
            "updated_at",
        ];
        let keys = produced["items"][0]
            .as_object()
            .expect("audit item object")
            .keys()
            .map(String::as_str)
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(
            keys,
            baseline_keys.into_iter().collect(),
            "a target-unavailable root adds no field to the V1 item"
        );
        let decoded = decode_source_worktree_audit(produced).expect("produced V1 audit");
        let diagnostic = decoded.items[0]
            .diagnostic
            .as_deref()
            .expect("the retained root carries its diagnostic");
        assert_eq!(
            rsi_common::cohort_settlement::settlement_retention_cause(diagnostic),
            Some("target_tip_unresolved")
        );
    }

    #[test]
    fn sandbox_build_cache_client_decodes_v1_v2_and_rejects_malformed_success_report() {
        use rsi_common::sandbox_storage::{
            SANDBOX_BUILD_CACHE_REPORT_VERSION_V2, SandboxBuildCacheReclaimConfig,
            SandboxBuildCacheReclaimReport, SandboxBuildCacheReclaimReportV2,
            SandboxBuildCacheReclaimStopReason, SandboxFilesystemStats,
            SandboxTargetReclaimSweepV2, SandboxTargetRecoverySweepV2,
        };

        let filesystem = SandboxFilesystemStats {
            total_bytes: 100,
            available_bytes: 40,
            used_bytes: 60,
            used_percent: 60,
        };
        let report = SandboxBuildCacheReclaimReport {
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
        };
        assert!(matches!(
            decode_sandbox_storage_report(serde_json::to_value(&report).unwrap()).unwrap(),
            SandboxBuildCacheReclaimReportWire::V1(_)
        ));
        let v2 = SandboxBuildCacheReclaimReportV2 {
            version: SANDBOX_BUILD_CACHE_REPORT_VERSION_V2,
            report: report.clone(),
            candidate_sweep: SandboxTargetReclaimSweepV2 {
                cycle_before: 0,
                cycle_after: 0,
                cursor_before: None,
                cursor_after: None,
                upper_bound: None,
                page_key_digest: format!("sha256:{}", "0".repeat(64)),
                reserved: false,
                wrapped: false,
            },
            recovery_sweep: SandboxTargetRecoverySweepV2::default(),
            pass_contention: None,
            refusals: Vec::new(),
            shared_target: None,
            stray_targets: None,
            build_targets: None,
            idle_scratch_targets: None,
            computed_at: None,
            age_ms: None,
        };
        let decoded = decode_sandbox_storage_report(serde_json::to_value(v2).unwrap()).unwrap();
        assert!(matches!(decoded, SandboxBuildCacheReclaimReportWire::V2(_)));
        assert!(decoded.report().dry_run);

        // A newer daemon's field and token decode (#6134); a mistyped field
        // is still malformed.
        let mut future = serde_json::to_value(&report).unwrap();
        future["future_field"] = serde_json::json!(true);
        future["stop_reason"] = serde_json::json!("future_reason");
        let decoded = decode_sandbox_storage_report(future).unwrap();
        assert_eq!(
            decoded.report().stop_reason,
            SandboxBuildCacheReclaimStopReason::Unknown
        );
        let mut malformed = serde_json::to_value(&report).unwrap();
        malformed["dry_run"] = serde_json::json!("yes");
        assert!(matches!(
            decode_sandbox_storage_report(malformed),
            Err(ClientError::Json(_))
        ));
        let mut wrong_version = serde_json::to_value(report).unwrap();
        wrong_version["version"] = serde_json::json!(2);
        assert!(matches!(
            decode_sandbox_storage_report(wrong_version),
            Err(ClientError::Protocol(_))
        ));
    }

    #[test]
    fn launch_session_with_opts_serializes_parent_id() {
        let parent_id = uuid::Uuid::new_v4();
        let params = launch_session_with_opts_params(
            "query",
            None,
            Some(Path::new("/tmp/project")),
            SessionProvider::Claude,
            Some("sonnet"),
            Some("system"),
            Some(rsi_common::types::SessionKind::Story),
            None,
            None,
            Some("high"),
            Some(parent_id),
            None,
            &["ci".to_string()],
            None,
            None,
            None,
        );

        let decoded: rsi_common::rpc::LaunchSessionParams = serde_json::from_value(params).unwrap();
        assert_eq!(decoded.parent_id, Some(parent_id));
        assert_eq!(
            decoded.session_kind,
            Some(rsi_common::types::SessionKind::Story)
        );
    }

    #[test]
    fn launch_session_with_opts_keeps_parent_id_null_when_absent() {
        let params = launch_session_with_opts_params(
            "query",
            None,
            None,
            SessionProvider::Claude,
            None,
            None,
            Some(rsi_common::types::SessionKind::TaskRabbit),
            None,
            Some(3),
            None,
            None,
            None,
            &["ci".to_string()],
            None,
            None,
            None,
        );

        let decoded: rsi_common::rpc::LaunchSessionParams = serde_json::from_value(params).unwrap();
        assert_eq!(decoded.parent_id, None);
        assert_eq!(decoded.max_retries, Some(3));
    }

    /// ST-NEWSESSION-UNIFY: the unified launch path threads `workflow_id`
    /// through `launch_session_with_opts` (it previously lived only on the
    /// `launch_session` builder). Pin that both workflow fields round-trip and
    /// stay independent.
    #[test]
    fn launch_session_with_opts_threads_workflow_id() {
        let workflow_id = uuid::Uuid::new_v4();
        let params = launch_session_with_opts_params(
            "query",
            None,
            None,
            SessionProvider::Claude,
            None,
            None,
            Some(rsi_common::types::SessionKind::Standard),
            None,
            None,
            None,
            None,
            None,
            &["ci".to_string()],
            Some(workflow_id),
            None,
            None,
        );

        let decoded: rsi_common::rpc::LaunchSessionParams = serde_json::from_value(params).unwrap();
        assert_eq!(decoded.workflow_id, Some(workflow_id));
        assert_eq!(decoded.workflow_id_override, None);
    }

    /// #2758: a requested CLI access mode rides as the operator-only
    /// `tool_policy.cli_access`; a plain launch keeps its exact wire form.
    #[test]
    fn launch_session_with_opts_carries_cli_access_only_when_requested() {
        let params = |cli_access| {
            launch_session_with_opts_params(
                "query",
                None,
                None,
                SessionProvider::Claude,
                None,
                None,
                Some(rsi_common::types::SessionKind::Standard),
                None,
                None,
                None,
                None,
                None,
                &["ci".to_string()],
                None,
                None,
                cli_access,
            )
        };
        assert!(params(None).get("tool_policy").is_none());
        let decoded: rsi_common::rpc::LaunchSessionParams = serde_json::from_value(params(Some(
            rsi_common::harness_tool_policy::CliAccessMode::ReadOnly,
        )))
        .unwrap();
        assert_eq!(
            decoded.tool_policy.and_then(|policy| policy.cli_access),
            Some(rsi_common::harness_tool_policy::CliAccessMode::ReadOnly)
        );
    }
}

impl DaemonClient {
    /// The daemon an operator command talks to: this home's. A test-support build
    /// also reaches the checked daemon a test names with `SEED_HOME`, which a test
    /// build otherwise never reads.
    #[must_use]
    pub fn for_operator_command() -> Self {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(home) =
            rsi_common::identity::env_var_os(rsi_common::identity::ENV_HOME).map(PathBuf::from)
            && rsi_common::identity::check_socket(&home.join(rsi_common::identity::SOCKET_FILENAME))
                .is_ok()
        {
            return Self::for_test_daemon(&home);
        }
        Self::new(rsi_common::identity::resolve_socket_path())
    }

    pub async fn harness_keys(&mut self) -> Result<Vec<rsi_common::harness_keys::KeyStatus>> {
        Ok(serde_json::from_value(
            self.request("GetHarnessKeys", serde_json::json!({}))
                .await?,
        )?)
    }

    pub async fn update_harness_key(
        &mut self,
        route: &str,
        key: Option<&str>,
    ) -> Result<Vec<rsi_common::harness_keys::KeyStatus>> {
        let (method, params) = match key {
            Some(key) => (
                "SetHarnessKey",
                serde_json::json!({"route":route,"key":key}),
            ),
            None => ("ClearHarnessKey", serde_json::json!({"route":route})),
        };
        Ok(serde_json::from_value(self.request(method, params).await?)?)
    }

    /// `GoalTreeGet` (#9707): read and validate a project's goal tree and derived statuses.
    pub async fn goal_tree_get(
        &mut self,
        project_id: uuid::Uuid,
    ) -> Result<rsi_common::goal_tree::GoalTreeSnapshot> {
        let params = rsi_common::goal_tree::GoalTreeProjectParams { project_id };
        Ok(serde_json::from_value(
            self.request("GoalTreeGet", serde_json::to_value(params)?)
                .await?,
        )?)
    }

    /// `GoalTreeRun` (#9707): run every leaf's machine checks as bounded jobs at current HEAD.
    pub async fn goal_tree_run(
        &mut self,
        project_id: uuid::Uuid,
    ) -> Result<rsi_common::goal_tree::GoalTreeRunResult> {
        let params = rsi_common::goal_tree::GoalTreeProjectParams { project_id };
        Ok(serde_json::from_value(
            self.request("GoalTreeRun", serde_json::to_value(params)?)
                .await?,
        )?)
    }

    /// `GoalTreeAnswer` (#9707, operator-only): record the operator's answer to a human check.
    pub async fn goal_tree_answer(
        &mut self,
        params: &rsi_common::goal_tree::GoalTreeAnswerParams,
    ) -> Result<rsi_common::goal_tree::GoalTreeAnswerResult> {
        Ok(serde_json::from_value(
            self.request("GoalTreeAnswer", serde_json::to_value(params)?)
                .await?,
        )?)
    }

    /// `GoalTreeRender` (#9707): produce one self-contained offline HTML page for the goal tree.
    pub async fn goal_tree_render(
        &mut self,
        project_id: uuid::Uuid,
    ) -> Result<rsi_common::goal_tree::GoalTreeRenderResult> {
        let params = rsi_common::goal_tree::GoalTreeProjectParams { project_id };
        Ok(serde_json::from_value(
            self.request("GoalTreeRender", serde_json::to_value(params)?)
                .await?,
        )?)
    }

    /// `GoalTreeLinkIssue` (#9707): attach `goal-leaf:<leaf_id>` to a project Issue.
    pub async fn goal_tree_link_issue(
        &mut self,
        params: &rsi_common::goal_tree::GoalTreeLinkIssueParams,
    ) -> Result<rsi_common::goal_tree::GoalTreeLinkIssueResult> {
        Ok(serde_json::from_value(
            self.request("GoalTreeLinkIssue", serde_json::to_value(params)?)
                .await?,
        )?)
    }
}
