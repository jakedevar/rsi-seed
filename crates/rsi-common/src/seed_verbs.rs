// #9635: Closed Seed agent verb catalog (`SEED_VERBS`) and `AgentGetAuthorityCatalog` renderer.
// #9635: Kept 100% standalone inside `rsi-common` (zero external workspace crate deps) so
// #9635: `protocol-rsi-seed` stays self-contained and `seedd`, `seed-agent-mcp`, and `seed-rpc`
// #9635: derive their S1 surfaces from one table (`catalog = dispatch`).

use chrono::{DateTime, Duration, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::agent_session_events::{
    AGENT_READ_EVENTS_DEFAULT_LIMIT, AGENT_READ_EVENTS_DEFAULT_MAX_BYTES,
    AGENT_READ_EVENTS_MAX_BYTES_CEILING, AGENT_READ_EVENTS_MAX_LIMIT, AGENT_READ_EVENTS_MIN_BYTES,
};
use crate::agent_status::AgentStatusFields;
use crate::rpc::SeedIssueRef;
use crate::types::{
    EventType, IssueDependencyActionV1, IssueStatus, SessionKind, SessionProvider,
    validate_issue_status_note,
};

// #9635: Envelope version of the Seed authority catalog response.
pub const SEED_AUTHORITY_CATALOG_SCHEMA_VERSION: u32 = 1;

// #9635: Structured refusal code when an Agent* / rsi_control_* verb is outside `SEED_VERBS`.
pub const AGENT_VERB_NOT_IN_SEED: &str = "agent_verb_not_in_seed";

// #9635: Structured refusal code for malformed `AgentGetAuthorityCatalog` params (including `playbook`).
pub const AUTHORITY_CATALOG_INVALID_REQUEST: &str = "authority_catalog_invalid_request";

// #9635: Structured refusal code when `verb` names neither a `SEED_VERBS` entry nor an Agent* verb.
pub const AUTHORITY_CATALOG_UNKNOWN_VERB: &str = "authority_catalog_unknown_verb";

// #9639: Structured refusal code for malformed S2 `Agent*Issue*` params.
pub const AGENT_ISSUE_INVALID_REQUEST: &str = "agent_issue_invalid_request";

// #9649: Structured refusal codes for S2b Issue dependency and archive/restore verbs.
pub const ISSUE_DEPENDENCY_SELF: &str = "issue_dependency_self";
pub const ISSUE_DEPENDENCY_CYCLE: &str = "issue_dependency_cycle";
pub const ISSUE_ARCHIVE_REQUIRES_CREATOR: &str = "issue_archive_requires_creator";
pub const ISSUE_RESTORE_REQUIRES_CREATOR: &str = "issue_restore_requires_creator";
pub const ISSUE_ALREADY_ARCHIVED: &str = "issue_already_archived";
pub const ISSUE_NOT_TERMINAL: &str = "issue_not_terminal";
pub const ISSUE_NOT_ARCHIVED: &str = "issue_not_archived";

// #9642: Structured refusal code for malformed S3/S5 `AgentGetStatus` params.
pub const AGENT_STATUS_INVALID_REQUEST: &str = "agent_status_invalid_request";

// #9642: Structured refusal code for malformed S3/S5 `AgentReadSessionEvents` params.
pub const AGENT_READ_EVENTS_INVALID_REQUEST: &str = "agent_read_events_invalid_request";

// #9646: Structured refusal codes for S6/S4c child lifecycle verbs.
pub const AGENT_SPAWN_INVALID_REQUEST: &str = "agent_spawn_invalid_request";
pub const AGENT_SPAWN_NON_LEAF_KIND: &str = "agent_spawn_non_leaf_kind";
pub const AGENT_SPAWN_NOT_ROOT: &str = "agent_spawn_not_root";
pub const AGENT_SPAWN_CHILD_LIMIT_EXCEEDED: &str = "agent_spawn_child_limit_exceeded";
pub const AGENT_SPAWN_IDEMPOTENCY_CONFLICT: &str = "agent_spawn_idempotency_conflict";
pub const AGENT_CONTINUE_INVALID_REQUEST: &str = "agent_continue_invalid_request";
pub const AGENT_CONTINUE_SELF_FORBIDDEN: &str = "agent_continue_self_forbidden";
pub const AGENT_HALT_INVALID_REQUEST: &str = "agent_halt_invalid_request";
pub const AGENT_HALT_TARGET_REQUIRED: &str = "agent_halt_target_required";

// #9652: Structured refusal codes for S6b child messaging and terminal child archiving verbs.
pub const AGENT_SEND_INVALID_REQUEST: &str = "agent_send_invalid_request";
pub const AGENT_SEND_SELF_DENIED: &str = "agent_send_self_denied";
pub const AGENT_SEND_IDEMPOTENCY_CONFLICT: &str = "agent_send_idempotency_conflict";
pub const AGENT_ARCHIVE_INVALID_REQUEST: &str = "agent_archive_invalid_request";
pub const AGENT_ARCHIVE_SELF_DENIED: &str = "agent_archive_self_denied";
pub const AGENT_ARCHIVE_IDEMPOTENCY_CONFLICT: &str = "agent_archive_idempotency_conflict";

// #9655: Structured refusal code and parameter bounds for S6c hook-only boundary mail verbs.
pub const BOUNDARY_MAIL_INVALID_REQUEST: &str = "boundary_mail_invalid_request";
pub const BOUNDARY_MAIL_MAX_CONFIRM_IDS: usize = 16;
pub const BOUNDARY_MAIL_MAX_PROVIDER_SESSION_ID_BYTES: usize = 512;
pub const BOUNDARY_MAIL_MAX_TRANSCRIPT_PATH_BYTES: usize = 4096;

// #9661: Structured refusal codes and parameter bounds for S4b Seed wake verbs.
pub const AGENT_WAKE_INVALID_REQUEST: &str = "agent_wake_invalid_request";
pub const AGENT_WAKE_SELF_WATCH_FORBIDDEN: &str = "agent_wake_self_watch_forbidden";
pub const AGENT_WAKE_LIMIT_EXCEEDED: &str = "agent_wake_limit_exceeded";
pub const WAKE_NOT_FOUND: &str = "wake_not_found";
pub const SEED_WAKE_MIN_IN_SECONDS: u64 = 1;
pub const SEED_WAKE_MAX_IN_SECONDS: u64 = 86_400;
pub const SEED_WAKE_AT_PAST_TOLERANCE_SECS: i64 = 5;
pub const SEED_WAKE_NAME_MAX_BYTES: usize = 256;
pub const SEED_WAKE_MESSAGE_MAX_BYTES: usize = 16_384;
pub const SEED_WAKE_MAX_ACTIVE_PER_SESSION: usize = 16;
pub const SEED_WAKE_LIST_DEFAULT_LIMIT: usize = 50;
pub const SEED_WAKE_LIST_MAX_LIMIT: usize = 100;
pub const SEED_WAKE_RESERVED_NAME_PREFIX: &str = "background-process-";
// #9664: S4a bounds for `AgentScheduleWake` `mode: "when"` (`when.jobs_terminal` + `timeout_seconds`).
pub const SEED_WAKE_MAX_JOBS_TERMINAL: usize = 16;
pub const SEED_WAKE_MIN_TIMEOUT_SECS: u64 = 1;
pub const SEED_WAKE_MAX_TIMEOUT_SECS: u64 = 86_400;

// #9664: Structured refusal codes and parameter bounds for S4a Seed bounded jobs runner verbs.
pub const AGENT_JOB_INVALID_REQUEST: &str = "agent_job_invalid_request";
pub const AGENT_JOB_LIMIT_EXCEEDED: &str = "agent_job_limit_exceeded";
pub const JOB_NOT_FOUND: &str = "job_not_found";
pub const JOB_KEY_CONFLICT: &str = "job_key_conflict";
pub const JOB_ALREADY_TERMINAL: &str = "job_already_terminal";
pub const SEED_JOB_NAME_MAX_BYTES: usize = 80;
pub const SEED_JOB_DEFAULT_TIMEOUT_SECS: u64 = 600;
pub const SEED_JOB_MIN_TIMEOUT_SECS: u64 = 1;
pub const SEED_JOB_MAX_TIMEOUT_SECS: u64 = 1_800;
pub const SEED_JOB_TOKEN_MAX_BYTES: usize = 64;
pub const SEED_JOB_MAX_BINS: usize = 8;
pub const SEED_JOB_MAX_FILTERS: usize = 32;
pub const SEED_JOB_FILTER_MAX_BYTES: usize = 128;
pub const SEED_JOB_MAX_TEST_THREADS: u32 = 16;
pub const SEED_JOB_MAX_ACTIVE_PER_SESSION: usize = 8;
pub const SEED_JOB_MAX_ACTIVE_DAEMON_WIDE: usize = 16;
pub const SEED_JOB_LOG_MAX_BYTES: usize = 262_144;
pub const SEED_JOB_GET_DEFAULT_LOG_TAIL_BYTES: usize = 8_192;
pub const SEED_JOB_GET_MAX_LOG_TAIL_BYTES: usize = 65_536;
pub const SEED_JOB_LIST_DEFAULT_LIMIT: usize = 20;
pub const SEED_JOB_LIST_MAX_LIMIT: usize = 100;

// #9646: Maximum UTF-8 byte length of agent child `query` prompts (`256 KiB`).
pub const SEED_AGENT_QUERY_MAX_BYTES: usize = 262_144;

// #9652: Maximum UTF-8 byte length of `AgentSendMessage.message` (`32 KiB`), leaving headroom
// #9652: for `wrap_agent_message` framing and `&lt;` boundary neutralization under `seed.db`
// #9652: `operator_messages` `CHECK(length(content) BETWEEN 1 AND 65536)`.
pub const SEED_AGENT_MESSAGE_MAX_BYTES: usize = 32_768;

// #9646: Maximum active non-deleted, non-archived direct children per root session.
pub const SEED_SPAWN_MAX_DIRECT_CHILDREN: usize = 8;

// #9646: Maximum UTF-8 byte length for optional `AgentSpawnChild` `model`/`effort` overrides.
const MAX_SPAWN_MODEL_BYTES: usize = 256;
const MAX_SPAWN_EFFORT_BYTES: usize = 256;

// #9642: Uniform structured refusal when target session is missing, deleted, or uncontrolled.
pub const SEED_SESSION_NOT_FOUND: &str = "session_not_found";

// #9642: Structured refusal when an >=8-hex prefix matches >1 controlled non-deleted session.
pub const SEED_AMBIGUOUS_SESSION_PREFIX: &str = "ambiguous_session_prefix";

// #9642: Minimum ASCII hex digits required for a Seed `session_id` prefix.
pub const SEED_SESSION_ID_PREFIX_MIN_HEX: usize = 8;

// #9642: Maximum `event_types` filter entries accepted by `AgentReadSessionEvents`.
pub const SEED_READ_EVENTS_MAX_EVENT_TYPES: usize = 8;

// #9639: Default and maximum page limits for `AgentListIssues`.
pub const SEED_AGENT_LIST_ISSUES_DEFAULT_LIMIT: usize = 50;
pub const SEED_AGENT_LIST_ISSUES_MAX_LIMIT: usize = 100;

// #9649: Default and maximum page limits for `AgentListIssueEvents`.
pub const SEED_AGENT_LIST_ISSUE_EVENTS_DEFAULT_LIMIT: usize = 64;
pub const SEED_AGENT_LIST_ISSUE_EVENTS_MAX_LIMIT: usize = 256;

// #9639: Maximum lengths enforced across S2 Issue requests.
const MAX_TITLE_LEN: usize = 512;
const MAX_BODY_BYTES: usize = 65_536;
const MAX_HANDOFF_BYTES: usize = 65_536;
const MAX_LABELS_COUNT: usize = 64;
const MAX_LABEL_BYTES: usize = 128;
const MAX_IDEMPOTENCY_KEY_BYTES: usize = 128;
const MAX_TITLE_CONTAINS_BYTES: usize = 512;
const MAX_CURSOR_BYTES: usize = 128;

// #9635: Prefix Claude Code prepends to Seed MCP server tools (`mcp__seed-agent__`).
const SEED_MCP_TOOL_PREFIX: &str = "mcp__seed-agent__";

// #9635: Legacy MCP prefix accepted for compatibility when stripping `verb` names.
const LEGACY_MCP_TOOL_PREFIX: &str = "mcp__rsi-agent__";

// #9635: Audience classification of a Seed verb entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeedVerbKind {
    // #9635: Model-facing `Agent*` control verb exposed via MCP and `seed-rpc`.
    AgentControl,
    // #9635: Unscoped RPC-only read verb (no MCP tool).
    RpcRead,
    // #9655: Hook-only verb (no MCP tool, excluded from `AgentGetAuthorityCatalog`).
    Hook,
}

// #9635: One entry in the closed Seed verb table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SeedVerb {
    pub method: &'static str,
    pub tool_name: Option<&'static str>,
    pub kind: SeedVerbKind,
    pub summary: &'static str,
    pub description: &'static str,
    pub parameters_json: &'static str,
    pub example_json: &'static str,
}

impl SeedVerb {
    // #9635: Parse the verb's JSON schema parameters object.
    #[must_use]
    pub fn parameters(&self) -> Value {
        serde_json::from_str(self.parameters_json).expect("static SEED_VERBS schema JSON is valid")
    }

    // #9635: Parse the verb's minimal valid example params object.
    #[must_use]
    pub fn example(&self) -> Value {
        serde_json::from_str(self.example_json).expect("static SEED_VERBS example JSON is valid")
    }

    // #9635: Deterministic offline schema envelope for `seed-rpc --seed <VERB> --schema`.
    #[must_use]
    pub fn envelope_json(&self) -> String {
        let mut envelope = json!({
            "schema_version": SEED_AUTHORITY_CATALOG_SCHEMA_VERSION,
            "method": self.method,
            "description": self.description,
            "parameters": self.parameters(),
            "example": self.example(),
        });
        if let Some(tool) = self.tool_name {
            envelope["native_tool"] = Value::String(tool.to_string());
        }
        serde_json::to_string(&envelope).expect("static SEED_VERBS envelope serializes")
    }

    // #9635: Validate request parameters against this verb's narrowed S1 schema.
    // #9639: Extended to validate all 5 S2 `Agent*Issue*` verbs identically across CLI, MCP, and `seedd`.
    // #9642: Extended to validate `AgentGetStatus` and `AgentReadSessionEvents` identically across CLI, MCP, and `seedd`.
    // #9646: Extended to validate `AgentSpawnChild`, `AgentContinueChild`, and `AgentHalt` identically across CLI, MCP, and `seedd`.
    pub fn validate_params(&self, params: &Value) -> Result<(), (&'static str, String)> {
        match self.method {
            "AgentGetAuthorityCatalog" => parse_catalog_request(params).map(|_| ()),
            "AgentGetIssue" => parse_get_issue_request(params).map(|_| ()),
            "AgentListIssues" => parse_list_issues_request(params).map(|_| ()),
            "AgentCreateIssue" => parse_create_issue_request(params).map(|_| ()),
            "AgentUpdateIssue" => parse_update_issue_request(params).map(|_| ()),
            "AgentUpdateIssueStatus" => parse_update_issue_status_request(params).map(|_| ()),
            "AgentGetStatus" => parse_get_status_request(params).map(|_| ()),
            "AgentReadSessionEvents" => parse_read_session_events_request(params).map(|_| ()),
            "AgentSpawnChild" => parse_spawn_child_request(params).map(|_| ()),
            "AgentContinueChild" => parse_continue_child_request(params).map(|_| ()),
            "AgentHalt" => parse_halt_request(params).map(|_| ()),
            // #9649: Validate S2b Issue dependency, audit event, and archive/restore verbs identically across CLI, MCP, and `seedd`.
            "AgentSetIssueDependency" => parse_set_issue_dependency_request(params).map(|_| ()),
            "AgentListIssueEvents" => parse_list_issue_events_request(params).map(|_| ()),
            "AgentArchiveIssue" => parse_archive_issue_request(params).map(|_| ()),
            "AgentRestoreIssue" => parse_restore_issue_request(params).map(|_| ()),
            // #9652: Validate S6b child messaging and terminal child archiving verbs identically across CLI, MCP, and `seedd`.
            "AgentSendMessage" => parse_send_message_request(params).map(|_| ()),
            "AgentArchiveChild" => parse_archive_child_request(params).map(|_| ()),
            // #9661: Validate S4b wake scheduling, listing, and cancellation verbs identically across CLI, MCP, and `seedd`.
            "AgentScheduleWake" => parse_schedule_wake_request(params).map(|_| ()),
            "AgentListWakes" => parse_list_wakes_request(params).map(|_| ()),
            "AgentCancelWake" => parse_cancel_wake_request(params).map(|_| ()),
            // #9664: Validate S4a bounded jobs verbs identically across CLI, MCP, and `seedd`.
            "AgentSubmitJob" => parse_submit_job_request(params).map(|_| ()),
            "AgentGetJob" => parse_get_job_request(params).map(|_| ()),
            "AgentListJobs" => parse_list_jobs_request(params).map(|_| ()),
            "AgentCancelJob" => parse_cancel_job_request(params).map(|_| ()),
            // #9655: Validate S6c hook-only boundary mail verbs identically across CLI and `seedd`.
            "ClaimBoundaryMail" => parse_claim_boundary_mail_request(params),
            "ConfirmBoundaryMail" => parse_confirm_boundary_mail_request(params).map(|_| ()),
            "GetHealthStatus" | "GetDaemonCapabilities" => {
                if params.is_null() {
                    return Ok(());
                }
                let Some(map) = params.as_object() else {
                    return Err((
                        AUTHORITY_CATALOG_INVALID_REQUEST,
                        format!("{} params must be null or an empty object", self.method),
                    ));
                };
                if !map.is_empty() {
                    return Err((
                        AUTHORITY_CATALOG_INVALID_REQUEST,
                        format!("{} accepts no fields", self.method),
                    ));
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

// #9639: Closed Seed verb table (`catalog = dispatch` invariant), expanded for S2 with the
// #9649: 5 Issue verbs, for S3/S5 with `AgentGetStatus` and `AgentReadSessionEvents`, for
// #9652: S6/S4c with `AgentSpawnChild`, `AgentContinueChild`, and `AgentHalt`, for S2b
// #9649: with `AgentSetIssueDependency`, `AgentListIssueEvents`, `AgentArchiveIssue`, and
// #9661: `AgentRestoreIssue`, for S6b with `AgentSendMessage` and `AgentArchiveChild`, for
// #9664: S4b with `AgentScheduleWake`, `AgentListWakes`, and `AgentCancelWake`, for
// #9664: S4a with `AgentSubmitJob`, `AgentGetJob`, `AgentListJobs`, and `AgentCancelJob`,
// #9664: and for S6c with hook-only `ClaimBoundaryMail` and `ConfirmBoundaryMail`
// #9664: (28 entries total: 24 MCP tools + 2 RpcRead + 2 Hook; 26 cataloged).
pub const SEED_VERBS: &[SeedVerb] = &[
    SeedVerb {
        method: "AgentGetAuthorityCatalog",
        tool_name: Some("rsi_control_authority_catalog"),
        kind: SeedVerbKind::AgentControl,
        summary: "Inspect the Seed agent verbs available to this session.",
        description: "Inspect the Seed agent verbs available to this session. Pass {} for the summary catalog, {\"fields\": \"full\"} for full descriptions, or {\"verb\": \"<name>\"} for one verb's schema and example.",
        parameters_json: r#"{"type":"object","additionalProperties":false,"properties":{"fields":{"type":"string","enum":["summary","full"],"description":"Catalog detail level: summary (default) or full."},"verb":{"type":"string","description":"Optional Agent* method, rsi_control_* tool name, or mcp__seed-agent__* spelling for one verb's schema and example."}}}"#,
        example_json: r#"{}"#,
    },
    SeedVerb {
        method: "AgentGetIssue",
        tool_name: Some("rsi_control_get_issue"),
        kind: SeedVerbKind::AgentControl,
        summary: "Read one reachable project Issue by id or display_number.",
        description: "Read one unarchived project Issue reachable from this session (bound to or created by this session or a controlled descendant), including bounded handoffs and reachable dependency refs.",
        parameters_json: r#"{"type":"object","additionalProperties":false,"properties":{"id":{"oneOf":[{"type":"string","format":"uuid"},{"type":"integer","minimum":1}],"description":"Issue UUID string or positive display_number."},"issue_id":{"type":"string","format":"uuid","description":"Alternative Issue UUID selector when id is omitted."},"display_number":{"type":"integer","minimum":1,"description":"Alternative positive display_number selector when id is omitted."},"handoffs_before_sequence":{"type":"integer","minimum":1,"description":"Optional exclusive upper bound to page older handoff records."}}}"#,
        example_json: r#"{"id":1}"#,
    },
    SeedVerb {
        method: "AgentListIssues",
        tool_name: Some("rsi_control_list_issues"),
        kind: SeedVerbKind::AgentControl,
        summary: "List reachable unarchived Issues in this session's project.",
        description: "List unarchived Issues reachable from this session in its project, applying Reach before limit and cursor pagination, with optional status, labels, and case-insensitive title_contains filters.",
        parameters_json: r#"{"type":"object","additionalProperties":false,"properties":{"status":{"type":"string","enum":["Open","InProgress","Closed","Cancelled"]},"labels":{"type":"array","items":{"type":"string","minLength":1,"maxLength":128},"maxItems":64},"title_contains":{"type":"string","maxLength":512},"limit":{"type":"integer","minimum":1,"maximum":100,"default":50},"cursor":{"type":"string","minLength":1,"maxLength":128}}}"#,
        example_json: r#"{"limit":50}"#,
    },
    SeedVerb {
        method: "AgentCreateIssue",
        tool_name: Some("rsi_control_create_issue"),
        kind: SeedVerbKind::AgentControl,
        summary: "Create a new Issue in this session's project.",
        description: "Create a new unassigned Issue in this session's project with durable idempotency, redacting live session tokens and creating zero automatic dependency edges.",
        parameters_json: r#"{"type":"object","additionalProperties":false,"required":["title","idempotency_key"],"properties":{"title":{"type":"string","minLength":1,"maxLength":512},"body":{"type":"string","maxLength":65536},"priority":{"type":"integer","minimum":1,"maximum":4},"labels":{"type":"array","items":{"type":"string","minLength":1,"maxLength":128},"maxItems":64},"idempotency_key":{"type":"string","minLength":1,"maxLength":128}}}"#,
        example_json: r#"{"title":"Follow-up task","idempotency_key":"create-1"}"#,
    },
    SeedVerb {
        method: "AgentUpdateIssue",
        tool_name: Some("rsi_control_update_issue"),
        kind: SeedVerbKind::AgentControl,
        summary: "Update a reachable Issue or append a handoff record.",
        description: "Idempotently update title, append-only body, labels, and/or append a handoff record on a reachable unarchived Issue using expected_row_version CAS.",
        parameters_json: r#"{"type":"object","additionalProperties":false,"required":["expected_row_version","idempotency_key"],"properties":{"id":{"oneOf":[{"type":"string","format":"uuid"},{"type":"integer","minimum":1}]},"issue_id":{"type":"string","format":"uuid"},"display_number":{"type":"integer","minimum":1},"expected_row_version":{"type":"integer","minimum":1},"idempotency_key":{"type":"string","minLength":1,"maxLength":128},"title":{"type":"string","minLength":1,"maxLength":512},"body":{"type":"string","maxLength":65536},"labels":{"type":"array","items":{"type":"string","minLength":1,"maxLength":128},"maxItems":64},"handoff":{"type":"string","minLength":1,"maxLength":65536},"include_issue":{"type":"boolean","default":false}}}"#,
        example_json: r#"{"id":1,"expected_row_version":1,"idempotency_key":"update-1","handoff":"Checkpoint: progress"}"#,
    },
    SeedVerb {
        method: "AgentUpdateIssueStatus",
        tool_name: Some("rsi_control_update_issue_status"),
        kind: SeedVerbKind::AgentControl,
        summary: "Update status on a reachable Issue created by this session or its descendants.",
        description: "Idempotently transition status on an unarchived Issue with CreatorReach using expected_row_version CAS and an optional status note.",
        parameters_json: r#"{"type":"object","additionalProperties":false,"required":["status","expected_row_version","idempotency_key"],"properties":{"id":{"oneOf":[{"type":"string","format":"uuid"},{"type":"integer","minimum":1}]},"issue_id":{"type":"string","format":"uuid"},"display_number":{"type":"integer","minimum":1},"status":{"type":"string","enum":["Open","InProgress","Closed","Cancelled"]},"expected_row_version":{"type":"integer","minimum":1},"idempotency_key":{"type":"string","minLength":1,"maxLength":128},"note":{"type":"string","minLength":1,"maxLength":2048}}}"#,
        example_json: r#"{"id":1,"status":"Closed","expected_row_version":1,"idempotency_key":"status-1","note":"Done"}"#,
    },
    // #9642: S3/S5 status read scoped strictly to caller's non-deleted `seed_controls` cohort.
    SeedVerb {
        method: "AgentGetStatus",
        tool_name: Some("rsi_control_get_status"),
        kind: SeedVerbKind::AgentControl,
        summary: "Read bounded status, direct children, and bound Issue for this session or a controlled descendant.",
        description: "Read status for this session (default) or a controlled non-deleted descendant by canonical UUID or unique >=8-hex prefix. Live bearers are exhaustively redacted before summary 512-byte clipping; pass fields:\"full\" for full redacted text.",
        parameters_json: r#"{"type":"object","additionalProperties":false,"properties":{"session_id":{"type":["string","null"],"pattern":"^[0-9a-fA-F-]{8,36}$","default":null,"description":"Target session canonical UUID or unique prefix containing at least 8 ASCII hex digits inside your controlled cohort; omit or pass null for your own session."},"fields":{"type":["string","null"],"enum":["summary","full",null],"default":"summary","description":"Detail level: summary (default, 512-byte clipped after redaction) or full (full redacted session)."}}}"#,
        example_json: r#"{}"#,
    },
    // #9642: S3/S5 conversation event read scoped strictly to caller's non-deleted `seed_controls` cohort.
    SeedVerb {
        method: "AgentReadSessionEvents",
        tool_name: Some("rsi_control_read_session_events"),
        kind: SeedVerbKind::AgentControl,
        summary: "Read a byte-bounded, redacted page of conversation events for this session or a controlled descendant.",
        description: "Read a bounded page of conversation events for this session or a controlled non-deleted descendant by canonical UUID or unique >=8-hex prefix. Live bearers are exhaustively redacted before 2000-char field clipping and max_bytes page budgeting.",
        parameters_json: r#"{"type":"object","additionalProperties":false,"required":["session_id"],"properties":{"session_id":{"type":"string","pattern":"^[0-9a-fA-F-]{8,36}$","description":"Target session canonical UUID or unique prefix containing at least 8 ASCII hex digits inside your controlled cohort."},"after_sequence":{"type":["integer","null"],"minimum":0,"default":null,"description":"Forward page: return events with sequence > after_sequence ascending. Omit or pass null for the tail page (newest matching events, ascending)."},"limit":{"type":["integer","null"],"minimum":1,"maximum":100,"default":20,"description":"Maximum matching events to return (1..=100, default 20)."},"event_types":{"type":["array","null"],"maxItems":8,"items":{"type":"string","enum":["Message","ToolUse","ToolResult","System","Thinking","Compressed","CompletionGate"]},"default":null,"description":"Optional event_type filter list (max 8 entries)."},"max_bytes":{"type":["integer","null"],"minimum":1024,"maximum":262144,"default":32768,"description":"Page byte budget over serialized events (1024..=262144, default 32768); always returns at least 1 event when matching events exist."}}}"#,
        example_json: r#"{"session_id":"12345678-1234-4123-8123-123456789abc"}"#,
    },
    // #9646: S6/S4c root-only leaf child spawn inheriting caller's launch provenance with atomic <=8 child cap.
    SeedVerb {
        method: "AgentSpawnChild",
        tool_name: Some("rsi_control_spawn_child"),
        kind: SeedVerbKind::AgentControl,
        summary: "Spawn a leaf child session from a root session (up to 8 active direct children).",
        description: "Root-only child launch inheriting caller's current project_id and launch workspace provenance, with durable idempotency, atomic <=8 direct-child cap, optional reached Issue binding, and exhaustive bearer redaction.",
        parameters_json: r#"{"type":"object","additionalProperties":false,"required":["query","idempotency_key"],"properties":{"query":{"type":"string","minLength":1,"maxLength":262144,"description":"Task prompt for the spawned leaf child session (1..=262144 UTF-8 bytes, non-empty after trim)."},"idempotency_key":{"type":"string","minLength":1,"maxLength":128,"description":"Caller-scoped durable idempotency key (1..=128 UTF-8 bytes, NUL-free)."},"kind":{"type":["string","null"],"enum":["Standard","TaskRabbit","Bug","Story","Task","Feature","Refactor","Research",null],"default":"Standard","description":"Spawnable leaf SessionKind (default Standard; Group and Epic are refused)."},"provider":{"type":["string","null"],"enum":["Claude","Codex","Antigravity",null],"default":null,"description":"Optional CLI provider override; omit or pass null to inherit caller's CLI provider."},"model":{"type":["string","null"],"minLength":1,"maxLength":256,"default":null,"description":"Optional model override for the spawned child."},"effort":{"type":["string","null"],"minLength":1,"maxLength":256,"default":null,"description":"Optional reasoning effort override for the spawned child."},"issue":{"oneOf":[{"type":"string","format":"uuid"},{"type":"integer","minimum":1},{"type":"null"}],"default":null,"description":"Optional Issue canonical UUID or positive display_number already reached by caller to bind to the child."}}}"#,
        example_json: r#"{"query":"Run targeted verification and summarize results","idempotency_key":"spawn-1"}"#,
    },
    // #9646: S6/S4c controlled child continuation under R2 `seed_controls` (target != caller, preserves OperatorPause).
    SeedVerb {
        method: "AgentContinueChild",
        tool_name: Some("rsi_control_continue_child"),
        kind: SeedVerbKind::AgentControl,
        summary: "Continue a settled controlled child session with a follow-up prompt.",
        description: "Start a new turn on a settled controlled descendant session by canonical UUID or unique >=8-hex prefix. Never continues self and never overrides or clears an active operator pause.",
        parameters_json: r#"{"type":"object","additionalProperties":false,"required":["session_id","query"],"properties":{"session_id":{"type":"string","pattern":"^[0-9a-fA-F-]{8,36}$","description":"Target controlled child session canonical UUID or unique prefix containing at least 8 ASCII hex digits."},"query":{"type":"string","minLength":1,"maxLength":262144,"description":"Follow-up prompt for the settled child session (1..=262144 UTF-8 bytes, non-empty after trim)."}}}"#,
        example_json: r#"{"session_id":"12345678-1234-4123-8123-123456789abc","query":"Address the review feedback and rerun checks"}"#,
    },
    // #9646: S6/S4c controlled halt (child or explicit self_halt) without mutating OperatorPause.
    SeedVerb {
        method: "AgentHalt",
        tool_name: Some("rsi_control_halt"),
        kind: SeedVerbKind::AgentControl,
        summary: "Halt a controlled child session or explicitly self-halt without mutating operator pause.",
        description: "Halt a controlled session by canonical UUID or unique >=8-hex prefix, or pass self_halt:true to halt yourself. Revokes target's live token before SIGINT, disables its armed unprotected wakes, and leaves operator pause untouched.",
        parameters_json: r#"{"type":"object","additionalProperties":false,"properties":{"session_id":{"type":["string","null"],"pattern":"^[0-9a-fA-F-]{8,36}$","default":null,"description":"Target controlled session canonical UUID or unique prefix containing at least 8 ASCII hex digits; omit with self_halt:true to halt yourself."},"self_halt":{"type":["boolean","null"],"default":null,"description":"Set true to halt the caller's own session without specifying session_id."}}}"#,
        example_json: r#"{"self_halt":true}"#,
    },
    // #9649: S2b Issue dependency mutation requiring unarchived Reach on both blocked and blocker Issues.
    SeedVerb {
        method: "AgentSetIssueDependency",
        tool_name: Some("rsi_control_set_issue_dependency"),
        kind: SeedVerbKind::AgentControl,
        summary: "Add or remove a blocked_by dependency between two reachable unarchived Issues.",
        description: "Idempotently add or remove a blocked_by edge between two reachable unarchived Issues in this session's project, rejecting self-dependencies and DAG cycles.",
        parameters_json: r#"{"type":"object","additionalProperties":false,"required":["action","idempotency_key"],"properties":{"issue_id":{"type":["string","null"],"format":"uuid","default":null,"description":"Blocked Issue canonical UUID; supply exactly one of issue_id and display_number."},"display_number":{"type":["integer","null"],"minimum":1,"default":null,"description":"Blocked Issue positive display_number; supply exactly one of issue_id and display_number."},"blocked_by_issue_id":{"type":["string","null"],"format":"uuid","default":null,"description":"Blocker Issue canonical UUID; supply exactly one of blocked_by_issue_id and blocked_by_display_number."},"blocked_by_display_number":{"type":["integer","null"],"minimum":1,"default":null,"description":"Blocker Issue positive display_number; supply exactly one of blocked_by_issue_id and blocked_by_display_number."},"action":{"type":"string","enum":["add","remove"],"description":"Dependency action: add or remove."},"idempotency_key":{"type":"string","minLength":1,"maxLength":128,"description":"Caller-scoped durable idempotency key (1..=128 UTF-8 bytes, NUL-free)."}}}"#,
        example_json: r#"{"display_number":2,"blocked_by_display_number":1,"action":"add","idempotency_key":"dep-1"}"#,
    },
    // #9649: S2b bounded immutable audit event history for a reachable (or creator-archived) Issue.
    SeedVerb {
        method: "AgentListIssueEvents",
        tool_name: Some("rsi_control_list_issue_events"),
        kind: SeedVerbKind::AgentControl,
        summary: "Read bounded immutable audit events for a reachable or creator-archived Issue.",
        description: "Read a bounded ascending page of immutable Issue audit events for an unarchived reachable Issue or an archived Issue created by this session's controlled cohort, omitting unreached dependency peers and exhaustively redacting live bearers.",
        parameters_json: r#"{"type":"object","additionalProperties":false,"properties":{"issue_id":{"type":["string","null"],"format":"uuid","default":null,"description":"Target Issue canonical UUID; supply exactly one of issue_id and display_number."},"display_number":{"type":["integer","null"],"minimum":1,"default":null,"description":"Target Issue positive display_number; supply exactly one of issue_id and display_number."},"after_sequence":{"type":["integer","null"],"minimum":0,"default":0,"description":"Optional exclusive lower bound returning events with sequence > after_sequence ascending (default 0)."},"limit":{"type":["integer","null"],"minimum":1,"maximum":256,"default":64,"description":"Maximum audit events to return (1..=256, default 64)."}}}"#,
        example_json: r#"{"display_number":1}"#,
    },
    // #9649: S2b CreatorReach terminal Issue archive with CAS and durable raw-SHA-256 idempotency.
    SeedVerb {
        method: "AgentArchiveIssue",
        tool_name: Some("rsi_control_archive_issue"),
        kind: SeedVerbKind::AgentControl,
        summary: "Archive a terminal Issue created by this session or its controlled descendants.",
        description: "Idempotently archive a Closed or Cancelled Issue with CreatorReach using expected_row_version CAS and durable raw-SHA-256 idempotency.",
        parameters_json: r#"{"type":"object","additionalProperties":false,"required":["expected_row_version","idempotency_key"],"properties":{"issue_id":{"type":["string","null"],"format":"uuid","default":null,"description":"Target Issue canonical UUID; supply exactly one of issue_id and display_number."},"display_number":{"type":["integer","null"],"minimum":1,"default":null,"description":"Target Issue positive display_number; supply exactly one of issue_id and display_number."},"expected_row_version":{"type":"integer","minimum":1,"description":"Expected current row_version for compare-and-swap."},"idempotency_key":{"type":"string","minLength":1,"maxLength":128,"description":"Caller-scoped durable idempotency key (1..=128 UTF-8 bytes, NUL-free)."}}}"#,
        example_json: r#"{"display_number":1,"expected_row_version":2,"idempotency_key":"archive-1"}"#,
    },
    // #9649: S2b CreatorReach archived Issue restore with CAS and durable raw-SHA-256 idempotency.
    SeedVerb {
        method: "AgentRestoreIssue",
        tool_name: Some("rsi_control_restore_issue"),
        kind: SeedVerbKind::AgentControl,
        summary: "Restore an archived Issue created by this session or its controlled descendants.",
        description: "Idempotently restore an archived Issue with CreatorReach using expected_row_version CAS and durable raw-SHA-256 idempotency.",
        parameters_json: r#"{"type":"object","additionalProperties":false,"required":["expected_row_version","idempotency_key"],"properties":{"issue_id":{"type":["string","null"],"format":"uuid","default":null,"description":"Target Issue canonical UUID; supply exactly one of issue_id and display_number."},"display_number":{"type":["integer","null"],"minimum":1,"default":null,"description":"Target Issue positive display_number; supply exactly one of issue_id and display_number."},"expected_row_version":{"type":"integer","minimum":1,"description":"Expected current row_version for compare-and-swap."},"idempotency_key":{"type":"string","minLength":1,"maxLength":128,"description":"Caller-scoped durable idempotency key (1..=128 UTF-8 bytes, NUL-free)."}}}"#,
        example_json: r#"{"display_number":1,"expected_row_version":3,"idempotency_key":"restore-1"}"#,
    },
    // #9652: S6b controlled child messaging via `operator_messages` (`resume_idle: false`),
    // #9652: preserving `OperatorPause` and enforcing R2 `seed_controls` (`target != caller`).
    SeedVerb {
        method: "AgentSendMessage",
        tool_name: Some("rsi_control_send_message"),
        kind: SeedVerbKind::AgentControl,
        summary: "Queue a durable turn-boundary or next-turn message for a controlled child session.",
        description: "Queue a durable follow-up message for a controlled non-deleted descendant session by canonical UUID or unique >=8-hex prefix. Never sends to self, never lifts or mutates an active operator pause, and refuses targets parked on WaitingApproval.",
        parameters_json: r#"{"type":"object","additionalProperties":false,"required":["session_id","message","idempotency_key"],"properties":{"session_id":{"type":"string","pattern":"^[0-9a-fA-F-]{8,36}$","description":"Target controlled descendant session canonical UUID or unique prefix containing at least 8 ASCII hex digits."},"message":{"type":"string","minLength":1,"maxLength":32768,"description":"Follow-up message text for the controlled child session (1..=32768 UTF-8 bytes, non-empty after trim, NUL-free)."},"idempotency_key":{"type":"string","minLength":1,"maxLength":128,"description":"Caller-scoped durable idempotency key (1..=128 UTF-8 bytes, non-empty after trim, NUL-free)."}}}"#,
        example_json: r#"{"session_id":"12345678-1234-4123-8123-123456789abc","message":"Please summarize the test results when your turn finishes.","idempotency_key":"msg-1"}"#,
    },
    // #9652: S6b idempotent archiving of settled terminal controlled descendants under R2
    // #9652: `seed_controls` without resetting the root session's <=8 started-child spawn cap.
    SeedVerb {
        method: "AgentArchiveChild",
        tool_name: Some("rsi_control_archive_child"),
        kind: SeedVerbKind::AgentControl,
        summary: "Archive a settled terminal controlled child session without resetting the spawn cap.",
        description: "Idempotently archive a settled terminal controlled descendant session (Completed, Failed, or Interrupted) by canonical UUID or unique >=8-hex prefix once it has no operator pause, no pending queued or uncertain mail, and no active unarchived descendants.",
        parameters_json: r#"{"type":"object","additionalProperties":false,"required":["session_id","idempotency_key"],"properties":{"session_id":{"type":"string","pattern":"^[0-9a-fA-F-]{8,36}$","description":"Target controlled descendant session canonical UUID or unique prefix containing at least 8 ASCII hex digits."},"idempotency_key":{"type":"string","minLength":1,"maxLength":128,"description":"Caller-scoped durable idempotency key (1..=128 UTF-8 bytes, non-empty after trim, NUL-free)."}}}"#,
        example_json: r#"{"session_id":"12345678-1234-4123-8123-123456789abc","idempotency_key":"archive-child-1"}"#,
    },
    // #9661: S4b one-shot self-wake (`resume`) or controlled child terminal watch (`on_terminal`).
    // #9664: Extended with `mode: "when"` (`when: {"jobs_terminal": [...]}` + optional `timeout_seconds`).
    SeedVerb {
        method: "AgentScheduleWake",
        tool_name: Some("rsi_control_schedule_wake"),
        kind: SeedVerbKind::AgentControl,
        summary: "Schedule a one-shot self-wake, controlled child terminal watch, or jobs_terminal wait.",
        description: "Schedule one wake for this session: mode resume (default) fires once after in_seconds (1..=86400) or at (RFC3339 within now-5s..=now+86400s) once this session settles; mode on_terminal watches a controlled descendant until it settles with zero enabled wakes and zero running jobs; mode when fires once every controlled job in when.jobs_terminal (1..=16 unique canonical UUIDs) reaches a terminal state or optional timeout_seconds (1..=86400) expires. Optional name replaces an existing enabled unprotected wake of the same name within the 16-wake cap.",
        parameters_json: r#"{"type":"object","additionalProperties":false,"required":["message"],"properties":{"mode":{"type":["string","null"],"enum":["resume","on_terminal","when",null],"default":"resume","description":"One-shot wake mode: resume (default delayed self-wake), on_terminal (watch a controlled child session), or when (wait for controlled jobs_terminal)."},"in_seconds":{"type":["integer","null"],"minimum":1,"maximum":86400,"default":null,"description":"Delay in seconds (1..=86400) for mode resume; mutually exclusive with at and forbidden for on_terminal/when."},"at":{"type":["string","null"],"format":"date-time","default":null,"description":"RFC3339 fire timestamp within (now - 5s)..=(now + 86400s) for mode resume; mutually exclusive with in_seconds and forbidden for on_terminal/when."},"watch_session_id":{"type":["string","null"],"pattern":"^[0-9a-fA-F-]{8,36}$","default":null,"description":"Controlled descendant canonical UUID or unique >=8-hex prefix required for mode on_terminal and forbidden for resume/when."},"when":{"type":["object","null"],"additionalProperties":false,"required":["jobs_terminal"],"properties":{"jobs_terminal":{"type":"array","minItems":1,"maxItems":16,"uniqueItems":true,"items":{"type":"string","format":"uuid"},"description":"1..=16 unique canonical lowercase UUIDs of controlled AgentSubmitJob jobs to wait on."}},"default":null,"description":"Conditional wait predicate required for mode when and forbidden for resume/on_terminal."},"timeout_seconds":{"type":["integer","null"],"minimum":1,"maximum":86400,"default":null,"description":"Optional wall timeout in seconds (1..=86400) for mode when; forbidden for resume/on_terminal."},"name":{"type":["string","null"],"minLength":1,"maxLength":256,"default":null,"description":"Optional wake name (1..=256 bytes, trimmed non-empty, no control chars, refusing background-process- prefix); replaces an existing enabled unprotected wake of the same name."},"message":{"type":"string","minLength":1,"maxLength":16384,"description":"Required wake message (1..=16384 UTF-8 bytes, non-empty after trim, NUL-free)."}}}"#,
        example_json: r#"{"mode":"resume","in_seconds":60,"name":"check-progress","message":"Check on progress and continue."}"#,
    },
    // #9661: S4b bounded wake listing scoped strictly to caller's non-deleted `seed_controls` cohort.
    SeedVerb {
        method: "AgentListWakes",
        tool_name: Some("rsi_control_list_wakes"),
        kind: SeedVerbKind::AgentControl,
        summary: "List scheduled wakes for this session or a controlled descendant.",
        description: "List unprotected scheduled wakes owned by this session (default) or a controlled non-deleted descendant by canonical UUID or unique >=8-hex prefix, with optional include_disabled history and bounded limit (1..=100, default 50).",
        parameters_json: r#"{"type":"object","additionalProperties":false,"properties":{"session_id":{"type":["string","null"],"pattern":"^[0-9a-fA-F-]{8,36}$","default":null,"description":"Target session canonical UUID or unique >=8-hex prefix inside your controlled cohort; omit or pass null for your own session."},"include_disabled":{"type":["boolean","null"],"default":false,"description":"Include disabled wakes in the listing (default false)."},"limit":{"type":["integer","null"],"minimum":1,"maximum":100,"default":50,"description":"Maximum wake rows to return (1..=100, default 50)."}}}"#,
        example_json: r#"{}"#,
    },
    // #9661: S4b self-owned wake cancellation by canonical `job_id` or `name` (zero foreign probing).
    SeedVerb {
        method: "AgentCancelWake",
        tool_name: Some("rsi_control_cancel_wake"),
        kind: SeedVerbKind::AgentControl,
        summary: "Disable your own scheduled wake(s) by job_id or name.",
        description: "Disable your own enabled unprotected scheduled wake by canonical job_id (idempotent cancelled_count: 0 if already disabled) or all enabled unprotected wakes matching name. Foreign or protected job_ids return uniform wake_not_found.",
        parameters_json: r#"{"type":"object","additionalProperties":false,"properties":{"job_id":{"type":["string","null"],"format":"uuid","default":null,"description":"Canonical lowercase UUID of your own wake to disable; supply exactly one of job_id or name."},"name":{"type":["string","null"],"minLength":1,"maxLength":256,"default":null,"description":"Exact wake name to disable among your own enabled unprotected wakes (1..=256 bytes, trimmed non-empty, no control chars, refusing background-process- prefix); supply exactly one of job_id or name."}}}"#,
        example_json: r#"{"name":"check-progress"}"#,
    },
    // #9664: S4a confined bounded Cargo build/test job submission under R2 `seed_controls`.
    SeedVerb {
        method: "AgentSubmitJob",
        tool_name: Some("rsi_control_submit_job"),
        kind: SeedVerbKind::AgentControl,
        summary: "Submit a confined daemon-owned Cargo build or test job.",
        description: "Submit a bounded, worker-fenced Cargo build or test job (kind build or test only, typed Cargo selectors without raw shell or arbitrary --features) with durable idempotency, <=8 per-session and <=16 daemon-wide running caps, 256 KiB bearer-redacted log capture, and optional on_finish wake.",
        parameters_json: r#"{"type":"object","additionalProperties":false,"required":["kind","idempotency_key"],"properties":{"kind":{"type":"string","enum":["build","test"],"description":"Job kind: build or test only."},"idempotency_key":{"type":"string","minLength":1,"maxLength":128,"description":"Caller-scoped durable idempotency key (1..=128 UTF-8 bytes, trimmed non-empty, no ASCII control chars)."},"name":{"type":["string","null"],"minLength":1,"maxLength":80,"default":null,"description":"Optional human label (1..=80 UTF-8 bytes, trimmed non-empty, no ASCII control chars)."},"wake":{"type":["string","null"],"enum":["on_finish","none",null],"default":"on_finish","description":"Completion wake mode: on_finish (default) or none (use AgentScheduleWake mode when for batches)."},"source_session_id":{"type":["string","null"],"pattern":"^[0-9a-fA-F-]{8,36}$","default":null,"description":"Optional controlled session canonical UUID or unique >=8-hex prefix whose verified sandbox/working directory hosts the job; defaults to caller."},"timeout_seconds":{"type":["integer","null"],"minimum":1,"maximum":1800,"default":600,"description":"Wall-clock timeout in seconds (1..=1800, default 600)."},"params":{"type":["object","null"],"default":{},"description":"Typed Cargo selector object (for build: command, package, workspace, all_targets, lib, bins, test, release; for test: package, workspace, lib, test, bins, no_run, filters, test_threads, release)."}}}"#,
        example_json: r#"{"kind":"build","idempotency_key":"job-1","params":{"command":"check","workspace":true}}"#,
    },
    // #9664: S4a typed job read + bearer-redacted log tail under R2 `seed_controls` (zero probing).
    SeedVerb {
        method: "AgentGetJob",
        tool_name: Some("rsi_control_get_job"),
        kind: SeedVerbKind::AgentControl,
        summary: "Read a controlled daemon-owned job record and redacted log tail.",
        description: "Read one daemon-owned job owned by this session or a controlled descendant by canonical lowercase UUID, returning typed state, exit_code, result, and an exhaustively bearer-redacted UTF-8 log tail (0..=65536 bytes, default 8192). Missing or uncontrolled jobs return uniform job_not_found.",
        parameters_json: r#"{"type":"object","additionalProperties":false,"required":["job_id"],"properties":{"job_id":{"type":"string","format":"uuid","description":"Canonical lowercase non-nil UUID of the controlled job to inspect."},"log_tail_bytes":{"type":["integer","null"],"minimum":0,"maximum":65536,"default":8192,"description":"Maximum UTF-8 bytes to read from the tail of the redacted job log (0..=65536, default 8192)."}}}"#,
        example_json: r#"{"job_id":"12345678-1234-4123-8123-123456789abc"}"#,
    },
    // #9664: S4a bounded job listing newest first under R2 `seed_controls`.
    SeedVerb {
        method: "AgentListJobs",
        tool_name: Some("rsi_control_list_jobs"),
        kind: SeedVerbKind::AgentControl,
        summary: "List daemon-owned jobs for this session or a controlled descendant.",
        description: "List daemon-owned jobs owned by this session (default) or a controlled non-deleted descendant newest first, with optional state filter (running, succeeded, failed, lost) and bounded limit (1..=100, default 20).",
        parameters_json: r#"{"type":"object","additionalProperties":false,"properties":{"session_id":{"type":["string","null"],"pattern":"^[0-9a-fA-F-]{8,36}$","default":null,"description":"Target session canonical UUID or unique >=8-hex prefix inside your controlled cohort; omit or pass null for your own session."},"state":{"type":["string","null"],"enum":["running","succeeded","failed","lost",null],"default":null,"description":"Optional job state filter: running, succeeded, failed, or lost."},"limit":{"type":["integer","null"],"minimum":1,"maximum":100,"default":20,"description":"Maximum job rows to return newest first (1..=100, default 20)."}}}"#,
        example_json: r#"{}"#,
    },
    // #9664: S4a controlled running job process-group cancellation under R2 `seed_controls`.
    SeedVerb {
        method: "AgentCancelJob",
        tool_name: Some("rsi_control_cancel_job"),
        kind: SeedVerbKind::AgentControl,
        summary: "Cancel a running daemon-owned job in your controlled cohort.",
        description: "Stop a running daemon-owned job owned by this session or a controlled descendant by signalling its isolated process group (-SIGTERM then -SIGKILL), settling state to failed, and disabling its internal on_finish wake. Foreign or missing jobs return uniform job_not_found; already terminal controlled jobs return job_already_terminal.",
        parameters_json: r#"{"type":"object","additionalProperties":false,"required":["job_id"],"properties":{"job_id":{"type":"string","format":"uuid","description":"Canonical lowercase non-nil UUID of the controlled running job to cancel."}}}"#,
        example_json: r#"{"job_id":"12345678-1234-4123-8123-123456789abc"}"#,
    },
    SeedVerb {
        method: "GetHealthStatus",
        tool_name: None,
        kind: SeedVerbKind::RpcRead,
        summary: "Read daemon health status (worker-safe view).",
        description: "Read daemon health status without operator-only startup recovery preservation details.",
        parameters_json: r#"{"type":"object","additionalProperties":false,"properties":{}}"#,
        example_json: r#"{}"#,
    },
    SeedVerb {
        method: "GetDaemonCapabilities",
        tool_name: None,
        kind: SeedVerbKind::RpcRead,
        summary: "Read daemon capabilities and supported protocol flags.",
        description: "Read daemon capabilities and supported protocol flags.",
        parameters_json: r#"{"type":"object","additionalProperties":false,"properties":{}}"#,
        example_json: r#"{}"#,
    },
    // #9655: S6c hook-only mid-turn boundary mail claim verb (excluded from MCP and catalog).
    SeedVerb {
        method: "ClaimBoundaryMail",
        tool_name: None,
        kind: SeedVerbKind::Hook,
        summary: "Hook-only: claim pending mid-turn boundary mail for the caller's live turn.",
        description: "Hook-only: claim at most one pending mid-turn boundary message for the caller's live turn invocation.",
        parameters_json: r#"{"type":"object","additionalProperties":false,"properties":{}}"#,
        example_json: r#"{}"#,
    },
    // #9655: S6c hook-only mid-turn boundary mail confirmation verb (excluded from MCP and catalog).
    SeedVerb {
        method: "ConfirmBoundaryMail",
        tool_name: None,
        kind: SeedVerbKind::Hook,
        summary: "Hook-only: confirm boundary mail printed to the provider hook output.",
        description: "Hook-only: confirm boundary mail ids printed to the provider PostToolUse hook output so the daemon settles them delivered with monotonic transcript events.",
        parameters_json: r#"{"type":"object","additionalProperties":false,"required":["message_ids"],"properties":{"message_ids":{"type":"array","maxItems":16,"items":{"type":"string","format":"uuid"},"description":"UUIDs of boundary-claimed messages printed by the PostToolUse hook (at most 16)."},"provider_session_id":{"type":["string","null"],"maxLength":512,"default":null,"description":"Optional provider session id reported by the hook input."},"transcript_path":{"type":["string","null"],"maxLength":4096,"default":null,"description":"Optional provider transcript path reported by the hook input."}}}"#,
        example_json: r#"{"message_ids":["12345678-1234-4123-8123-123456789abc"]}"#,
    },
];

const fn str_eq(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

// #9635: Compile-time invariants: unique methods, unique tool names, and MCP prefix matches identity.
// #9655: Also enforce that hook-only verbs never expose an MCP `tool_name`.
const _: () = {
    let mut i = 0;
    while i < SEED_VERBS.len() {
        if matches!(SEED_VERBS[i].kind, SeedVerbKind::Hook) {
            assert!(SEED_VERBS[i].tool_name.is_none());
        }
        let mut j = i + 1;
        while j < SEED_VERBS.len() {
            assert!(!str_eq(SEED_VERBS[i].method, SEED_VERBS[j].method));
            if let (Some(ti), Some(tj)) = (SEED_VERBS[i].tool_name, SEED_VERBS[j].tool_name) {
                assert!(!str_eq(ti, tj));
            }
            j += 1;
        }
        i += 1;
    }
};

// #9635: Strip `mcp__seed-agent__` or `mcp__rsi-agent__` prefix from a catalog verb spelling.
#[must_use]
pub fn strip_mcp_tool_prefix(name: &str) -> &str {
    name.strip_prefix(SEED_MCP_TOOL_PREFIX)
        .or_else(|| name.strip_prefix(LEGACY_MCP_TOOL_PREFIX))
        .unwrap_or(name)
}

// #9635: Look up a `SEED_VERBS` entry by exact RPC method name.
#[must_use]
pub fn by_method(method: &str) -> Option<&'static SeedVerb> {
    SEED_VERBS.iter().find(|entry| entry.method == method)
}

// #9635: Look up a `SEED_VERBS` entry by exact MCP tool name.
#[must_use]
pub fn by_tool_name(name: &str) -> Option<&'static SeedVerb> {
    SEED_VERBS
        .iter()
        .find(|entry| entry.tool_name == Some(name))
}

// #9635: Look up a `SEED_VERBS` entry by method name, tool name, or MCP-prefixed tool name.
#[must_use]
pub fn by_method_or_tool(name: &str) -> Option<&'static SeedVerb> {
    let stripped = strip_mcp_tool_prefix(name);
    SEED_VERBS
        .iter()
        .find(|entry| entry.method == stripped || entry.tool_name == Some(stripped))
}

// #9635: Iterate `SEED_VERBS` entries that expose an MCP tool (`tool_name.is_some()`).
pub fn mcp_tools() -> impl Iterator<Item = &'static SeedVerb> {
    SEED_VERBS.iter().filter(|entry| entry.tool_name.is_some())
}

// #9655: Iterate `SEED_VERBS` entries exposed in `AgentGetAuthorityCatalog` and `seed-rpc --seed agent`
// #9655: (excludes `SeedVerbKind::Hook` entries so hook-only verbs stay uncataloged).
pub fn catalog_verbs() -> impl Iterator<Item = &'static SeedVerb> {
    SEED_VERBS
        .iter()
        .filter(|entry| entry.kind != SeedVerbKind::Hook)
}

// #9635: Requested catalog detail level for `AgentGetAuthorityCatalog`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SeedCatalogFields {
    #[default]
    Summary,
    Full,
}

// #9635: Narrowed S1 request for `AgentGetAuthorityCatalog` (rejects `playbook` and unknown fields).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeedAuthorityCatalogRequest {
    #[serde(default)]
    pub fields: Option<SeedCatalogFields>,
    #[serde(default)]
    pub verb: Option<String>,
}

fn parse_catalog_request(
    params: &Value,
) -> Result<SeedAuthorityCatalogRequest, (&'static str, String)> {
    if params.is_null() {
        return Ok(SeedAuthorityCatalogRequest::default());
    }
    serde_json::from_value::<SeedAuthorityCatalogRequest>(params.clone()).map_err(|error| {
        (
            AUTHORITY_CATALOG_INVALID_REQUEST,
            format!("invalid AgentGetAuthorityCatalog params: {error}"),
        )
    })
}

// #9639: Validate exactly one Issue selector (`id`, `issue_id`, or `display_number`).
fn resolve_issue_selector(
    id: Option<SeedIssueRef>,
    issue_id: Option<Uuid>,
    display_number: Option<i64>,
) -> Result<SeedIssueRef, (&'static str, String)> {
    let count = usize::from(id.is_some())
        + usize::from(issue_id.is_some())
        + usize::from(display_number.is_some());
    if count != 1 {
        return Err((
            AGENT_ISSUE_INVALID_REQUEST,
            "must supply exactly one of `id`, `issue_id`, or `display_number`".to_string(),
        ));
    }
    if let Some(selected) = id {
        return Ok(selected);
    }
    if let Some(uuid) = issue_id {
        if uuid.is_nil() {
            return Err((
                AGENT_ISSUE_INVALID_REQUEST,
                "`issue_id` must not be the nil UUID".to_string(),
            ));
        }
        return Ok(SeedIssueRef::Id(uuid));
    }
    let number = display_number.expect("selector count checked");
    if number < 1 {
        return Err((
            AGENT_ISSUE_INVALID_REQUEST,
            "`display_number` must be >= 1".to_string(),
        ));
    }
    Ok(SeedIssueRef::Number(number))
}

// #9639: Validate a Seed Issue title (non-empty trimmed, <= 512 chars and bytes, NUL-free).
fn validate_title(title: &str) -> Result<(), (&'static str, String)> {
    if title.trim().is_empty()
        || title.chars().count() > MAX_TITLE_LEN
        || title.len() > MAX_TITLE_LEN
        || title.contains('\0')
    {
        return Err((
            AGENT_ISSUE_INVALID_REQUEST,
            format!("`title` must be non-empty, NUL-free, and at most {MAX_TITLE_LEN} chars/bytes"),
        ));
    }
    Ok(())
}

// #9639: Validate a Seed Issue body (<= 65536 bytes, NUL-free).
fn validate_body(body: &str) -> Result<(), (&'static str, String)> {
    if body.len() > MAX_BODY_BYTES || body.contains('\0') {
        return Err((
            AGENT_ISSUE_INVALID_REQUEST,
            format!("`body` must be NUL-free and at most {MAX_BODY_BYTES} bytes"),
        ));
    }
    Ok(())
}

// #9639: Validate a Seed Issue handoff record (1..=65536 bytes, non-empty trimmed, NUL-free).
fn validate_handoff(handoff: &str) -> Result<(), (&'static str, String)> {
    if handoff.trim().is_empty()
        || handoff.is_empty()
        || handoff.len() > MAX_HANDOFF_BYTES
        || handoff.contains('\0')
    {
        return Err((
            AGENT_ISSUE_INVALID_REQUEST,
            format!("`handoff` must be non-empty, NUL-free, and 1..={MAX_HANDOFF_BYTES} bytes"),
        ));
    }
    Ok(())
}

// #9639: Validate a Seed Issue label list (<= 64 labels, each non-empty trimmed, <= 128 bytes, NUL-free).
fn validate_labels(labels: &[String]) -> Result<(), (&'static str, String)> {
    if labels.len() > MAX_LABELS_COUNT {
        return Err((
            AGENT_ISSUE_INVALID_REQUEST,
            format!("`labels` must contain at most {MAX_LABELS_COUNT} entries"),
        ));
    }
    for label in labels {
        if label.trim().is_empty() || label.len() > MAX_LABEL_BYTES || label.contains('\0') {
            return Err((
                AGENT_ISSUE_INVALID_REQUEST,
                format!("each label must be non-empty, NUL-free, and <= {MAX_LABEL_BYTES} bytes"),
            ));
        }
    }
    Ok(())
}

// #9639: Validate a Seed Issue mutation idempotency key (1..=128 bytes, non-empty trimmed, NUL-free).
fn validate_idempotency_key(key: &str) -> Result<(), (&'static str, String)> {
    if key.trim().is_empty()
        || key.is_empty()
        || key.len() > MAX_IDEMPOTENCY_KEY_BYTES
        || key.contains('\0')
    {
        return Err((
            AGENT_ISSUE_INVALID_REQUEST,
            format!(
                "`idempotency_key` must be non-empty, NUL-free, and 1..={MAX_IDEMPOTENCY_KEY_BYTES} bytes"
            ),
        ));
    }
    Ok(())
}

// #9639: Format deterministic `AgentListIssues` pagination cursor `v1:<display_number>:<uuid>`.
#[must_use]
pub fn format_seed_issue_list_cursor(display_number: i64, id: Uuid) -> String {
    format!("v1:{display_number}:{id}")
}

// #9639: Parse deterministic `AgentListIssues` pagination cursor `v1:<display_number>:<uuid>`.
pub fn parse_seed_issue_list_cursor(cursor: &str) -> Result<(i64, Uuid), (&'static str, String)> {
    if cursor.is_empty() || cursor.len() > MAX_CURSOR_BYTES || cursor.contains('\0') {
        return Err((
            AGENT_ISSUE_INVALID_REQUEST,
            "`cursor` is invalid".to_string(),
        ));
    }
    let Some(rest) = cursor.strip_prefix("v1:") else {
        return Err((
            AGENT_ISSUE_INVALID_REQUEST,
            "`cursor` has invalid version prefix".to_string(),
        ));
    };
    let Some((num_str, id_str)) = rest.split_once(':') else {
        return Err((
            AGENT_ISSUE_INVALID_REQUEST,
            "`cursor` has invalid format".to_string(),
        ));
    };
    let number: i64 = num_str.parse().map_err(|_| {
        (
            AGENT_ISSUE_INVALID_REQUEST,
            "`cursor` has invalid display_number".to_string(),
        )
    })?;
    if number < 1 {
        return Err((
            AGENT_ISSUE_INVALID_REQUEST,
            "`cursor` display_number must be >= 1".to_string(),
        ));
    }
    let id = Uuid::parse_str(id_str).map_err(|_| {
        (
            AGENT_ISSUE_INVALID_REQUEST,
            "`cursor` has invalid uuid".to_string(),
        )
    })?;
    if id.is_nil() || id_str.len() != 36 || id_str != id.hyphenated().to_string() {
        return Err((
            AGENT_ISSUE_INVALID_REQUEST,
            "`cursor` uuid must be canonical non-nil lowercase".to_string(),
        ));
    }
    Ok((number, id))
}

// #9639: Raw wire request for S2 `AgentGetIssue` (rejects `project_id`, `review_assignment_id`, unknown fields).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSeedAgentGetIssueRequest {
    #[serde(default)]
    id: Option<SeedIssueRef>,
    #[serde(default)]
    issue_id: Option<Uuid>,
    #[serde(default)]
    display_number: Option<i64>,
    #[serde(default)]
    handoffs_before_sequence: Option<u64>,
}

// #9639: Validated S2 `AgentGetIssue` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSeedAgentGetIssueRequest {
    pub selector: SeedIssueRef,
    pub handoffs_before_sequence: Option<i64>,
}

// #9639: Parse and validate S2 `AgentGetIssue` parameters.
pub fn parse_get_issue_request(
    params: &Value,
) -> Result<ParsedSeedAgentGetIssueRequest, (&'static str, String)> {
    let raw: RawSeedAgentGetIssueRequest = serde_json::from_value(params.clone()).map_err(|e| {
        (
            AGENT_ISSUE_INVALID_REQUEST,
            format!("invalid AgentGetIssue params: {e}"),
        )
    })?;
    let selector = resolve_issue_selector(raw.id, raw.issue_id, raw.display_number)?;
    let handoffs_before_sequence = match raw.handoffs_before_sequence {
        Some(seq) => {
            if seq < 1 {
                return Err((
                    AGENT_ISSUE_INVALID_REQUEST,
                    "`handoffs_before_sequence` must be >= 1".to_string(),
                ));
            }
            let seq_i64 = i64::try_from(seq).map_err(|_| {
                (
                    AGENT_ISSUE_INVALID_REQUEST,
                    "`handoffs_before_sequence` exceeds i64::MAX".to_string(),
                )
            })?;
            Some(seq_i64)
        }
        None => None,
    };
    Ok(ParsedSeedAgentGetIssueRequest {
        selector,
        handoffs_before_sequence,
    })
}

// #9639: Raw wire request for S2 `AgentListIssues` (rejects `project_id`, `archive`, `ready`, unknown fields).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSeedAgentListIssuesRequest {
    #[serde(default)]
    status: Option<IssueStatus>,
    #[serde(default)]
    labels: Option<Vec<String>>,
    #[serde(default)]
    title_contains: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    cursor: Option<String>,
}

// #9639: Validated S2 `AgentListIssues` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSeedAgentListIssuesRequest {
    pub status: Option<IssueStatus>,
    pub labels: Vec<String>,
    pub title_contains: Option<String>,
    pub limit: usize,
    pub cursor: Option<(i64, Uuid)>,
}

// #9639: Parse and validate S2 `AgentListIssues` parameters.
pub fn parse_list_issues_request(
    params: &Value,
) -> Result<ParsedSeedAgentListIssuesRequest, (&'static str, String)> {
    let raw: RawSeedAgentListIssuesRequest = if params.is_null() {
        RawSeedAgentListIssuesRequest::default()
    } else {
        serde_json::from_value(params.clone()).map_err(|e| {
            (
                AGENT_ISSUE_INVALID_REQUEST,
                format!("invalid AgentListIssues params: {e}"),
            )
        })?
    };
    let labels = raw.labels.unwrap_or_default();
    validate_labels(&labels)?;
    if let Some(ref title_contains) = raw.title_contains
        && (title_contains.len() > MAX_TITLE_CONTAINS_BYTES || title_contains.contains('\0'))
    {
        return Err((
            AGENT_ISSUE_INVALID_REQUEST,
            format!(
                "`title_contains` must be NUL-free and at most {MAX_TITLE_CONTAINS_BYTES} bytes"
            ),
        ));
    }
    let limit = raw.limit.unwrap_or(SEED_AGENT_LIST_ISSUES_DEFAULT_LIMIT);
    if !(1..=SEED_AGENT_LIST_ISSUES_MAX_LIMIT).contains(&limit) {
        return Err((
            AGENT_ISSUE_INVALID_REQUEST,
            format!("`limit` must be in 1..={SEED_AGENT_LIST_ISSUES_MAX_LIMIT}"),
        ));
    }
    let cursor = raw
        .cursor
        .as_deref()
        .map(parse_seed_issue_list_cursor)
        .transpose()?;
    Ok(ParsedSeedAgentListIssuesRequest {
        status: raw.status,
        labels,
        title_contains: raw.title_contains,
        limit,
        cursor,
    })
}

// #9639: Raw wire request for S2 `AgentCreateIssue` (rejects `project_id`, `assignee`, `harness`, `source_issue`, `distinct_from`).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSeedAgentCreateIssueRequest {
    title: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    priority: Option<i32>,
    #[serde(default)]
    labels: Option<Vec<String>>,
    idempotency_key: String,
}

// #9639: Validated S2 `AgentCreateIssue` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSeedAgentCreateIssueRequest {
    pub title: String,
    pub body: String,
    pub priority: Option<u8>,
    pub labels: Vec<String>,
    pub idempotency_key: String,
}

// #9639: Parse and validate S2 `AgentCreateIssue` parameters.
pub fn parse_create_issue_request(
    params: &Value,
) -> Result<ParsedSeedAgentCreateIssueRequest, (&'static str, String)> {
    let raw: RawSeedAgentCreateIssueRequest =
        serde_json::from_value(params.clone()).map_err(|e| {
            (
                AGENT_ISSUE_INVALID_REQUEST,
                format!("invalid AgentCreateIssue params: {e}"),
            )
        })?;
    validate_title(&raw.title)?;
    let body = raw.body.unwrap_or_default();
    validate_body(&body)?;
    let priority = match raw.priority {
        Some(p) if (1..=4).contains(&p) => Some(p as u8),
        Some(_) => {
            return Err((
                AGENT_ISSUE_INVALID_REQUEST,
                "`priority` must be in 1..=4".to_string(),
            ));
        }
        None => None,
    };
    let labels = raw.labels.unwrap_or_default();
    validate_labels(&labels)?;
    validate_idempotency_key(&raw.idempotency_key)?;
    Ok(ParsedSeedAgentCreateIssueRequest {
        title: raw.title,
        body,
        priority,
        labels,
        idempotency_key: raw.idempotency_key,
    })
}

// #9639: Raw wire request for S2 `AgentUpdateIssue` (rejects `project_id`, `assignee`, `replace_body`, `priority`, `auto_dispatch`).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSeedAgentUpdateIssueRequest {
    #[serde(default)]
    id: Option<SeedIssueRef>,
    #[serde(default)]
    issue_id: Option<Uuid>,
    #[serde(default)]
    display_number: Option<i64>,
    expected_row_version: i64,
    idempotency_key: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    labels: Option<Vec<String>>,
    #[serde(default)]
    handoff: Option<String>,
    #[serde(default)]
    include_issue: Option<bool>,
}

// #9639: Validated S2 `AgentUpdateIssue` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSeedAgentUpdateIssueRequest {
    pub selector: SeedIssueRef,
    pub expected_row_version: i64,
    pub idempotency_key: String,
    pub title: Option<String>,
    pub body: Option<String>,
    pub labels: Option<Vec<String>>,
    pub handoff: Option<String>,
    pub include_issue: bool,
}

// #9639: Parse and validate S2 `AgentUpdateIssue` parameters.
pub fn parse_update_issue_request(
    params: &Value,
) -> Result<ParsedSeedAgentUpdateIssueRequest, (&'static str, String)> {
    let raw: RawSeedAgentUpdateIssueRequest =
        serde_json::from_value(params.clone()).map_err(|e| {
            (
                AGENT_ISSUE_INVALID_REQUEST,
                format!("invalid AgentUpdateIssue params: {e}"),
            )
        })?;
    let selector = resolve_issue_selector(raw.id, raw.issue_id, raw.display_number)?;
    if raw.expected_row_version < 1 {
        return Err((
            AGENT_ISSUE_INVALID_REQUEST,
            "`expected_row_version` must be >= 1".to_string(),
        ));
    }
    validate_idempotency_key(&raw.idempotency_key)?;
    if raw.title.is_none() && raw.body.is_none() && raw.labels.is_none() && raw.handoff.is_none() {
        return Err((
            AGENT_ISSUE_INVALID_REQUEST,
            "AgentUpdateIssue requires at least one of `title`, `body`, `labels`, or `handoff`"
                .to_string(),
        ));
    }
    if let Some(ref title) = raw.title {
        validate_title(title)?;
    }
    if let Some(ref body) = raw.body {
        validate_body(body)?;
    }
    if let Some(ref labels) = raw.labels {
        validate_labels(labels)?;
    }
    if let Some(ref handoff) = raw.handoff {
        validate_handoff(handoff)?;
    }
    Ok(ParsedSeedAgentUpdateIssueRequest {
        selector,
        expected_row_version: raw.expected_row_version,
        idempotency_key: raw.idempotency_key,
        title: raw.title,
        body: raw.body,
        labels: raw.labels,
        handoff: raw.handoff,
        include_issue: raw.include_issue.unwrap_or(false),
    })
}

// #9639: Raw wire request for S2 `AgentUpdateIssueStatus` (rejects `project_id`, unknown fields).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSeedAgentUpdateIssueStatusRequest {
    #[serde(default)]
    id: Option<SeedIssueRef>,
    #[serde(default)]
    issue_id: Option<Uuid>,
    #[serde(default)]
    display_number: Option<i64>,
    status: IssueStatus,
    expected_row_version: i64,
    idempotency_key: String,
    #[serde(default)]
    note: Option<String>,
}

// #9639: Validated S2 `AgentUpdateIssueStatus` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSeedAgentUpdateIssueStatusRequest {
    pub selector: SeedIssueRef,
    pub status: IssueStatus,
    pub expected_row_version: i64,
    pub idempotency_key: String,
    pub note: Option<String>,
}

// #9639: Parse and validate S2 `AgentUpdateIssueStatus` parameters.
pub fn parse_update_issue_status_request(
    params: &Value,
) -> Result<ParsedSeedAgentUpdateIssueStatusRequest, (&'static str, String)> {
    let raw: RawSeedAgentUpdateIssueStatusRequest = serde_json::from_value(params.clone())
        .map_err(|e| {
            (
                AGENT_ISSUE_INVALID_REQUEST,
                format!("invalid AgentUpdateIssueStatus params: {e}"),
            )
        })?;
    let selector = resolve_issue_selector(raw.id, raw.issue_id, raw.display_number)?;
    if raw.expected_row_version < 1 {
        return Err((
            AGENT_ISSUE_INVALID_REQUEST,
            "`expected_row_version` must be >= 1".to_string(),
        ));
    }
    validate_idempotency_key(&raw.idempotency_key)?;
    if let Some(ref note) = raw.note {
        validate_issue_status_note(note).map_err(|detail| (AGENT_ISSUE_INVALID_REQUEST, detail))?;
    }
    Ok(ParsedSeedAgentUpdateIssueStatusRequest {
        selector,
        status: raw.status,
        expected_row_version: raw.expected_row_version,
        idempotency_key: raw.idempotency_key,
        note: raw.note,
    })
}

// #9642: Parsed session target selector for `AgentGetStatus` and `AgentReadSessionEvents`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SeedSessionSelector {
    // #9642: Full parsed UUID (canonical hyphenated or 32-hex form).
    Full(Uuid),
    // #9642: Lowercase ASCII hex prefix (8..=31 digits, hyphens removed).
    Prefix(String),
}

// #9642: Validate a Seed `session_id` string as a canonical UUID or >=8-hex prefix matching
// #9642: `^[0-9a-fA-F-]{8,36}$`, rejecting degenerate hyphen-only strings like `"--------"`.
pub fn parse_seed_session_selector(
    raw: &str,
    error_code: &'static str,
) -> Result<SeedSessionSelector, (&'static str, String)> {
    if raw.len() < SEED_SESSION_ID_PREFIX_MIN_HEX
        || raw.len() > 36
        || !raw.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
    {
        return Err((
            error_code,
            "`session_id` must match ^[0-9a-fA-F-]{8,36}$ with at least 8 ASCII hex digits"
                .to_string(),
        ));
    }
    if raw.contains('-') {
        // #9642: When hyphens are present, require canonical UUID hyphen positions (8, 13, 18, 23).
        for (idx, byte) in raw.bytes().enumerate() {
            let hyphen_slot = matches!(idx, 8 | 13 | 18 | 23);
            if hyphen_slot {
                if byte != b'-' {
                    return Err((
                        error_code,
                        "`session_id` hyphens must appear only at canonical UUID positions"
                            .to_string(),
                    ));
                }
            } else if !byte.is_ascii_hexdigit() {
                return Err((
                    error_code,
                    "`session_id` must contain only ASCII hex digits outside canonical hyphen positions"
                        .to_string(),
                ));
            }
        }
    }
    let hex: String = raw
        .bytes()
        .filter(|b| *b != b'-')
        .map(|b| (b as char).to_ascii_lowercase())
        .collect();
    if hex.len() < SEED_SESSION_ID_PREFIX_MIN_HEX {
        return Err((
            error_code,
            format!(
                "`session_id` must contain at least {SEED_SESSION_ID_PREFIX_MIN_HEX} ASCII hex digits"
            ),
        ));
    }
    if hex.len() > 32 {
        return Err((
            error_code,
            "`session_id` must contain at most 32 ASCII hex digits".to_string(),
        ));
    }
    if hex.len() == 32 {
        let uuid = Uuid::parse_str(raw).map_err(|_| {
            (
                error_code,
                "`session_id` is not a valid canonical UUID".to_string(),
            )
        })?;
        return Ok(SeedSessionSelector::Full(uuid));
    }
    Ok(SeedSessionSelector::Prefix(hex))
}

// #9642: Raw wire request for S3/S5 `AgentGetStatus`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSeedAgentGetStatusRequest {
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    fields: Option<AgentStatusFields>,
}

// #9642: Validated S3/S5 `AgentGetStatus` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSeedAgentGetStatusRequest {
    pub session_id: Option<SeedSessionSelector>,
    pub fields: AgentStatusFields,
}

// #9642: Parse and validate S3/S5 `AgentGetStatus` parameters.
pub fn parse_get_status_request(
    params: &Value,
) -> Result<ParsedSeedAgentGetStatusRequest, (&'static str, String)> {
    let raw: RawSeedAgentGetStatusRequest = if params.is_null() {
        RawSeedAgentGetStatusRequest::default()
    } else {
        serde_json::from_value(params.clone()).map_err(|e| {
            (
                AGENT_STATUS_INVALID_REQUEST,
                format!("invalid AgentGetStatus params: {e}"),
            )
        })?
    };
    let session_id = raw
        .session_id
        .as_deref()
        .map(|s| parse_seed_session_selector(s, AGENT_STATUS_INVALID_REQUEST))
        .transpose()?;
    Ok(ParsedSeedAgentGetStatusRequest {
        session_id,
        fields: raw.fields.unwrap_or_default(),
    })
}

// #9642: Parse one allowed `AgentReadSessionEvents` event type literal.
fn parse_seed_read_event_type(raw: &str) -> Result<EventType, (&'static str, String)> {
    match raw {
        "Message" => Ok(EventType::Message),
        "ToolUse" => Ok(EventType::ToolUse),
        "ToolResult" => Ok(EventType::ToolResult),
        "System" => Ok(EventType::System),
        "Thinking" => Ok(EventType::Thinking),
        "Compressed" => Ok(EventType::Compressed),
        "CompletionGate" => Ok(EventType::CompletionGate),
        other => Err((
            AGENT_READ_EVENTS_INVALID_REQUEST,
            format!("unsupported event_type `{other}`"),
        )),
    }
}

// #9642: Raw wire request for S3/S5 `AgentReadSessionEvents` (drops `final_message_full` and `full_fields`).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSeedAgentReadSessionEventsRequest {
    session_id: String,
    #[serde(default)]
    after_sequence: Option<i64>,
    #[serde(default)]
    limit: Option<i64>,
    #[serde(default)]
    event_types: Option<Vec<String>>,
    #[serde(default)]
    max_bytes: Option<i64>,
}

// #9642: Validated S3/S5 `AgentReadSessionEvents` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSeedAgentReadSessionEventsRequest {
    pub session_id: SeedSessionSelector,
    pub after_sequence: Option<i32>,
    pub limit: u32,
    pub event_types: Option<Vec<EventType>>,
    pub max_bytes: u32,
}

// #9642: Parse and validate S3/S5 `AgentReadSessionEvents` parameters.
pub fn parse_read_session_events_request(
    params: &Value,
) -> Result<ParsedSeedAgentReadSessionEventsRequest, (&'static str, String)> {
    let raw: RawSeedAgentReadSessionEventsRequest = serde_json::from_value(params.clone())
        .map_err(|e| {
            (
                AGENT_READ_EVENTS_INVALID_REQUEST,
                format!("invalid AgentReadSessionEvents params: {e}"),
            )
        })?;
    let session_id =
        parse_seed_session_selector(&raw.session_id, AGENT_READ_EVENTS_INVALID_REQUEST)?;
    let after_sequence = match raw.after_sequence {
        Some(seq) if seq >= 0 => {
            let seq_i32 = i32::try_from(seq).map_err(|_| {
                (
                    AGENT_READ_EVENTS_INVALID_REQUEST,
                    "`after_sequence` exceeds i32::MAX".to_string(),
                )
            })?;
            Some(seq_i32)
        }
        Some(_) => {
            return Err((
                AGENT_READ_EVENTS_INVALID_REQUEST,
                "`after_sequence` must be >= 0".to_string(),
            ));
        }
        None => None,
    };
    let limit = match raw.limit {
        Some(v) if (1..=i64::from(AGENT_READ_EVENTS_MAX_LIMIT)).contains(&v) => v as u32,
        Some(_) => {
            return Err((
                AGENT_READ_EVENTS_INVALID_REQUEST,
                format!("`limit` must be in 1..={AGENT_READ_EVENTS_MAX_LIMIT}"),
            ));
        }
        None => AGENT_READ_EVENTS_DEFAULT_LIMIT,
    };
    let event_types = match raw.event_types {
        Some(items) => {
            if items.len() > SEED_READ_EVENTS_MAX_EVENT_TYPES {
                return Err((
                    AGENT_READ_EVENTS_INVALID_REQUEST,
                    format!(
                        "`event_types` must contain at most {SEED_READ_EVENTS_MAX_EVENT_TYPES} entries"
                    ),
                ));
            }
            let parsed = items
                .iter()
                .map(|item| parse_seed_read_event_type(item))
                .collect::<Result<Vec<_>, _>>()?;
            Some(parsed)
        }
        None => None,
    };
    let max_bytes = match raw.max_bytes {
        Some(v)
            if (i64::from(AGENT_READ_EVENTS_MIN_BYTES)
                ..=i64::from(AGENT_READ_EVENTS_MAX_BYTES_CEILING))
                .contains(&v) =>
        {
            v as u32
        }
        Some(_) => {
            return Err((
                AGENT_READ_EVENTS_INVALID_REQUEST,
                format!(
                    "`max_bytes` must be in {AGENT_READ_EVENTS_MIN_BYTES}..={AGENT_READ_EVENTS_MAX_BYTES_CEILING}"
                ),
            ));
        }
        None => AGENT_READ_EVENTS_DEFAULT_MAX_BYTES,
    };
    Ok(ParsedSeedAgentReadSessionEventsRequest {
        session_id,
        after_sequence,
        limit,
        event_types,
        max_bytes,
    })
}

// #9646: Validate a Seed agent child `query` prompt (non-empty trimmed, 1..=262144 UTF-8 bytes, NUL-free).
fn validate_agent_query(
    query: &str,
    error_code: &'static str,
) -> Result<(), (&'static str, String)> {
    if query.trim().is_empty()
        || query.is_empty()
        || query.len() > SEED_AGENT_QUERY_MAX_BYTES
        || query.contains('\0')
    {
        return Err((
            error_code,
            format!(
                "`query` must be non-empty after trim, NUL-free, and 1..={SEED_AGENT_QUERY_MAX_BYTES} UTF-8 bytes"
            ),
        ));
    }
    Ok(())
}

// #9646: Validate `AgentSpawnChild.idempotency_key` (non-empty trimmed, 1..=128 UTF-8 bytes, NUL-free).
fn validate_spawn_idempotency_key(key: &str) -> Result<(), (&'static str, String)> {
    if key.trim().is_empty()
        || key.is_empty()
        || key.len() > MAX_IDEMPOTENCY_KEY_BYTES
        || key.contains('\0')
    {
        return Err((
            AGENT_SPAWN_INVALID_REQUEST,
            format!(
                "`idempotency_key` must be non-empty, NUL-free, and 1..={MAX_IDEMPOTENCY_KEY_BYTES} UTF-8 bytes"
            ),
        ));
    }
    Ok(())
}

// #9646: Parse a spawnable leaf `SessionKind`, refusing `Group`/`Epic` with `agent_spawn_non_leaf_kind`.
fn parse_spawn_leaf_kind(raw: &str) -> Result<SessionKind, (&'static str, String)> {
    match raw {
        "Standard" => Ok(SessionKind::Standard),
        "TaskRabbit" => Ok(SessionKind::TaskRabbit),
        "Bug" => Ok(SessionKind::Bug),
        "Story" => Ok(SessionKind::Story),
        "Task" => Ok(SessionKind::Task),
        "Feature" => Ok(SessionKind::Feature),
        "Refactor" => Ok(SessionKind::Refactor),
        "Research" => Ok(SessionKind::Research),
        "Group" | "Epic" => Err((
            AGENT_SPAWN_NON_LEAF_KIND,
            format!("`kind` `{raw}` is a container kind; AgentSpawnChild only spawns leaf kinds"),
        )),
        other => Err((
            AGENT_SPAWN_INVALID_REQUEST,
            format!("unsupported `kind` `{other}`"),
        )),
    }
}

// #9646: Parse an optional CLI `SessionProvider` override for `AgentSpawnChild`.
fn parse_spawn_cli_provider(raw: &str) -> Result<SessionProvider, (&'static str, String)> {
    match raw {
        "Claude" => Ok(SessionProvider::Claude),
        "Codex" => Ok(SessionProvider::Codex),
        "Antigravity" => Ok(SessionProvider::Antigravity),
        other => Err((
            AGENT_SPAWN_INVALID_REQUEST,
            format!("unsupported CLI `provider` `{other}`; expected Claude, Codex, or Antigravity"),
        )),
    }
}

// #9646: Raw wire request for S6/S4c `AgentSpawnChild` (rejects all dropped fields via `deny_unknown_fields`).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSeedAgentSpawnChildRequest {
    query: String,
    idempotency_key: String,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    effort: Option<String>,
    #[serde(default)]
    issue: Option<SeedIssueRef>,
}

// #9646: Validated S6/S4c `AgentSpawnChild` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSeedAgentSpawnChildRequest {
    pub query: String,
    pub idempotency_key: String,
    pub kind: SessionKind,
    pub provider: Option<SessionProvider>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub issue: Option<SeedIssueRef>,
}

// #9646: Parse and validate S6/S4c `AgentSpawnChild` parameters identically across CLI, MCP, and `seedd`.
pub fn parse_spawn_child_request(
    params: &Value,
) -> Result<ParsedSeedAgentSpawnChildRequest, (&'static str, String)> {
    // #9646: Reject positional JSON arrays and non-object values explicitly (serde tuple fallback).
    if !params.is_object() {
        return Err((
            AGENT_SPAWN_INVALID_REQUEST,
            "AgentSpawnChild params must be a JSON object".to_string(),
        ));
    }
    let raw: RawSeedAgentSpawnChildRequest =
        serde_json::from_value(params.clone()).map_err(|e| {
            (
                AGENT_SPAWN_INVALID_REQUEST,
                format!("invalid AgentSpawnChild params: {e}"),
            )
        })?;
    validate_agent_query(&raw.query, AGENT_SPAWN_INVALID_REQUEST)?;
    validate_spawn_idempotency_key(&raw.idempotency_key)?;
    let kind = match raw.kind.as_deref() {
        Some(k) => parse_spawn_leaf_kind(k)?,
        None => SessionKind::Standard,
    };
    let provider = raw
        .provider
        .as_deref()
        .map(parse_spawn_cli_provider)
        .transpose()?;
    if let Some(ref model) = raw.model
        && (model.trim().is_empty() || model.len() > MAX_SPAWN_MODEL_BYTES || model.contains('\0'))
    {
        return Err((
            AGENT_SPAWN_INVALID_REQUEST,
            format!(
                "`model` must be non-empty after trim, NUL-free, and <= {MAX_SPAWN_MODEL_BYTES} bytes"
            ),
        ));
    }
    if let Some(ref effort) = raw.effort
        && (effort.trim().is_empty()
            || effort.len() > MAX_SPAWN_EFFORT_BYTES
            || effort.contains('\0'))
    {
        return Err((
            AGENT_SPAWN_INVALID_REQUEST,
            format!(
                "`effort` must be non-empty after trim, NUL-free, and <= {MAX_SPAWN_EFFORT_BYTES} bytes"
            ),
        ));
    }
    Ok(ParsedSeedAgentSpawnChildRequest {
        query: raw.query,
        idempotency_key: raw.idempotency_key,
        kind,
        provider,
        model: raw.model,
        effort: raw.effort,
        issue: raw.issue,
    })
}

// #9646: Raw wire request for S6/S4c `AgentContinueChild` (drops `target_session_id`, `expected_*`, `idempotency_key`).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSeedAgentContinueChildRequest {
    session_id: String,
    query: String,
}

// #9646: Validated S6/S4c `AgentContinueChild` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSeedAgentContinueChildRequest {
    pub session_id: SeedSessionSelector,
    pub query: String,
}

// #9646: Parse and validate S6/S4c `AgentContinueChild` parameters identically across CLI, MCP, and `seedd`.
pub fn parse_continue_child_request(
    params: &Value,
) -> Result<ParsedSeedAgentContinueChildRequest, (&'static str, String)> {
    // #9646: Reject positional JSON arrays and non-object values explicitly (serde tuple fallback).
    if !params.is_object() {
        return Err((
            AGENT_CONTINUE_INVALID_REQUEST,
            "AgentContinueChild params must be a JSON object".to_string(),
        ));
    }
    let raw: RawSeedAgentContinueChildRequest =
        serde_json::from_value(params.clone()).map_err(|e| {
            (
                AGENT_CONTINUE_INVALID_REQUEST,
                format!("invalid AgentContinueChild params: {e}"),
            )
        })?;
    let session_id = parse_seed_session_selector(&raw.session_id, AGENT_CONTINUE_INVALID_REQUEST)?;
    validate_agent_query(&raw.query, AGENT_CONTINUE_INVALID_REQUEST)?;
    Ok(ParsedSeedAgentContinueChildRequest {
        session_id,
        query: raw.query,
    })
}

// #9646: Raw wire request for S6/S4c `AgentHalt` (explicit `session_id` or `self_halt: true`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSeedAgentHaltRequest {
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    self_halt: Option<bool>,
}

// #9646: Validated S6/S4c `AgentHalt` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSeedAgentHaltRequest {
    pub session_id: Option<SeedSessionSelector>,
    pub self_halt: Option<bool>,
}

// #9646: Parse and validate S6/S4c `AgentHalt` parameters identically across CLI, MCP, and `seedd`.
pub fn parse_halt_request(
    params: &Value,
) -> Result<ParsedSeedAgentHaltRequest, (&'static str, String)> {
    // #9646: Reject positional JSON arrays and non-object values explicitly (serde tuple fallback).
    if !params.is_null() && !params.is_object() {
        return Err((
            AGENT_HALT_INVALID_REQUEST,
            "AgentHalt params must be null or a JSON object".to_string(),
        ));
    }
    let raw: RawSeedAgentHaltRequest = if params.is_null() {
        RawSeedAgentHaltRequest::default()
    } else {
        serde_json::from_value(params.clone()).map_err(|e| {
            (
                AGENT_HALT_INVALID_REQUEST,
                format!("invalid AgentHalt params: {e}"),
            )
        })?
    };
    let session_id = raw
        .session_id
        .as_deref()
        .map(|s| parse_seed_session_selector(s, AGENT_HALT_INVALID_REQUEST))
        .transpose()?;
    if session_id.is_none() && raw.self_halt != Some(true) {
        return Err((
            AGENT_HALT_TARGET_REQUIRED,
            "AgentHalt requires an explicit `session_id` or `self_halt: true`".to_string(),
        ));
    }
    Ok(ParsedSeedAgentHaltRequest {
        session_id,
        self_halt: raw.self_halt,
    })
}

// #9649: Parse a canonical lowercase hyphenated non-nil UUID string for S2b Issue selectors.
fn parse_canonical_non_nil_issue_uuid(
    raw: &str,
    field_name: &str,
) -> Result<Uuid, (&'static str, String)> {
    let id = Uuid::parse_str(raw).map_err(|_| {
        (
            AGENT_ISSUE_INVALID_REQUEST,
            format!("`{field_name}` must be a canonical non-nil lowercase UUID"),
        )
    })?;
    if id.is_nil() || raw.len() != 36 || raw != id.hyphenated().to_string() {
        return Err((
            AGENT_ISSUE_INVALID_REQUEST,
            format!("`{field_name}` must be a canonical non-nil lowercase UUID"),
        ));
    }
    Ok(id)
}

// #9649: Validate exactly one S2b selector pair (`id_field` vs `number_field`).
fn resolve_s2b_issue_selector(
    issue_id: Option<String>,
    display_number: Option<i64>,
    id_field: &str,
    number_field: &str,
) -> Result<SeedIssueRef, (&'static str, String)> {
    match (issue_id, display_number) {
        (Some(raw_id), None) => {
            let uuid = parse_canonical_non_nil_issue_uuid(&raw_id, id_field)?;
            Ok(SeedIssueRef::Id(uuid))
        }
        (None, Some(number)) => {
            if number < 1 {
                return Err((
                    AGENT_ISSUE_INVALID_REQUEST,
                    format!("`{number_field}` must be >= 1"),
                ));
            }
            Ok(SeedIssueRef::Number(number))
        }
        _ => Err((
            AGENT_ISSUE_INVALID_REQUEST,
            format!("must supply exactly one of `{id_field}` and `{number_field}`"),
        )),
    }
}

// #9649: Raw wire request for S2b `AgentSetIssueDependency` (rejects `project_id` and unknown fields).
// #9649: Deserializes `action` strictly as a JSON string so serde enum map forms like `{"add":null}` fail.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSeedAgentSetIssueDependencyRequest {
    #[serde(default)]
    issue_id: Option<String>,
    #[serde(default)]
    display_number: Option<i64>,
    #[serde(default)]
    blocked_by_issue_id: Option<String>,
    #[serde(default)]
    blocked_by_display_number: Option<i64>,
    action: String,
    idempotency_key: String,
}

// #9649: Validated S2b `AgentSetIssueDependency` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSeedAgentSetIssueDependencyRequest {
    pub blocked: SeedIssueRef,
    pub blocker: SeedIssueRef,
    pub action: IssueDependencyActionV1,
    pub idempotency_key: String,
}

// #9649: Parse and validate S2b `AgentSetIssueDependency` parameters identically across CLI, MCP, and `seedd`.
pub fn parse_set_issue_dependency_request(
    params: &Value,
) -> Result<ParsedSeedAgentSetIssueDependencyRequest, (&'static str, String)> {
    // #9649: Reject positional JSON arrays and non-object values explicitly (serde tuple fallback).
    if !params.is_object() {
        return Err((
            AGENT_ISSUE_INVALID_REQUEST,
            "AgentSetIssueDependency params must be a JSON object".to_string(),
        ));
    }
    let raw: RawSeedAgentSetIssueDependencyRequest = serde_json::from_value(params.clone())
        .map_err(|e| {
            (
                AGENT_ISSUE_INVALID_REQUEST,
                format!("invalid AgentSetIssueDependency params: {e}"),
            )
        })?;
    let blocked = resolve_s2b_issue_selector(
        raw.issue_id,
        raw.display_number,
        "issue_id",
        "display_number",
    )?;
    let blocker = resolve_s2b_issue_selector(
        raw.blocked_by_issue_id,
        raw.blocked_by_display_number,
        "blocked_by_issue_id",
        "blocked_by_display_number",
    )?;
    // #9649: Parse `action` strictly from `"add"` or `"remove"` JSON strings (never serde object forms).
    // #9649: Uses a fixed constant diagnostic so arbitrary caller text is never reflected back.
    let action = match raw.action.as_str() {
        "add" => IssueDependencyActionV1::Add,
        "remove" => IssueDependencyActionV1::Remove,
        _ => {
            return Err((
                AGENT_ISSUE_INVALID_REQUEST,
                "action must be \"add\" or \"remove\"".to_string(),
            ));
        }
    };
    validate_idempotency_key(&raw.idempotency_key)?;
    Ok(ParsedSeedAgentSetIssueDependencyRequest {
        blocked,
        blocker,
        action,
        idempotency_key: raw.idempotency_key,
    })
}

// #9649: Raw wire request for S2b `AgentListIssueEvents` (rejects `project_id` and unknown fields).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSeedAgentListIssueEventsRequest {
    #[serde(default)]
    issue_id: Option<String>,
    #[serde(default)]
    display_number: Option<i64>,
    #[serde(default)]
    after_sequence: Option<i64>,
    #[serde(default)]
    limit: Option<i64>,
}

// #9649: Validated S2b `AgentListIssueEvents` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSeedAgentListIssueEventsRequest {
    pub selector: SeedIssueRef,
    pub after_sequence: i64,
    pub limit: usize,
}

// #9649: Parse and validate S2b `AgentListIssueEvents` parameters identically across CLI, MCP, and `seedd`.
pub fn parse_list_issue_events_request(
    params: &Value,
) -> Result<ParsedSeedAgentListIssueEventsRequest, (&'static str, String)> {
    // #9649: Reject positional JSON arrays and non-object values explicitly (serde tuple fallback).
    if !params.is_object() {
        return Err((
            AGENT_ISSUE_INVALID_REQUEST,
            "AgentListIssueEvents params must be a JSON object".to_string(),
        ));
    }
    let raw: RawSeedAgentListIssueEventsRequest =
        serde_json::from_value(params.clone()).map_err(|e| {
            (
                AGENT_ISSUE_INVALID_REQUEST,
                format!("invalid AgentListIssueEvents params: {e}"),
            )
        })?;
    let selector = resolve_s2b_issue_selector(
        raw.issue_id,
        raw.display_number,
        "issue_id",
        "display_number",
    )?;
    let after_sequence = match raw.after_sequence {
        Some(seq) if seq >= 0 => seq,
        Some(_) => {
            return Err((
                AGENT_ISSUE_INVALID_REQUEST,
                "`after_sequence` must be >= 0".to_string(),
            ));
        }
        None => 0,
    };
    let limit = match raw.limit {
        Some(v) if (1..=SEED_AGENT_LIST_ISSUE_EVENTS_MAX_LIMIT as i64).contains(&v) => v as usize,
        Some(_) => {
            return Err((
                AGENT_ISSUE_INVALID_REQUEST,
                format!("`limit` must be in 1..={SEED_AGENT_LIST_ISSUE_EVENTS_MAX_LIMIT}"),
            ));
        }
        None => SEED_AGENT_LIST_ISSUE_EVENTS_DEFAULT_LIMIT,
    };
    Ok(ParsedSeedAgentListIssueEventsRequest {
        selector,
        after_sequence,
        limit,
    })
}

// #9649: Raw wire request for S2b `AgentArchiveIssue` and `AgentRestoreIssue` (drops `project_id`).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSeedAgentIssueArchiveCasRequest {
    #[serde(default)]
    issue_id: Option<String>,
    #[serde(default)]
    display_number: Option<i64>,
    expected_row_version: i64,
    idempotency_key: String,
}

// #9649: Validated S2b `AgentArchiveIssue` / `AgentRestoreIssue` CAS request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSeedAgentIssueArchiveCasRequest {
    pub selector: SeedIssueRef,
    pub expected_row_version: i64,
    pub idempotency_key: String,
}

// #9649: Shared strict parser for S2b `AgentArchiveIssue` and `AgentRestoreIssue`.
fn parse_issue_archive_cas_request(
    method: &str,
    params: &Value,
) -> Result<ParsedSeedAgentIssueArchiveCasRequest, (&'static str, String)> {
    // #9649: Reject positional JSON arrays and non-object values explicitly (serde tuple fallback).
    if !params.is_object() {
        return Err((
            AGENT_ISSUE_INVALID_REQUEST,
            format!("{method} params must be a JSON object"),
        ));
    }
    let raw: RawSeedAgentIssueArchiveCasRequest =
        serde_json::from_value(params.clone()).map_err(|e| {
            (
                AGENT_ISSUE_INVALID_REQUEST,
                format!("invalid {method} params: {e}"),
            )
        })?;
    let selector = resolve_s2b_issue_selector(
        raw.issue_id,
        raw.display_number,
        "issue_id",
        "display_number",
    )?;
    if raw.expected_row_version < 1 {
        return Err((
            AGENT_ISSUE_INVALID_REQUEST,
            "`expected_row_version` must be >= 1".to_string(),
        ));
    }
    validate_idempotency_key(&raw.idempotency_key)?;
    Ok(ParsedSeedAgentIssueArchiveCasRequest {
        selector,
        expected_row_version: raw.expected_row_version,
        idempotency_key: raw.idempotency_key,
    })
}

// #9649: Parse and validate S2b `AgentArchiveIssue` parameters identically across CLI, MCP, and `seedd`.
pub fn parse_archive_issue_request(
    params: &Value,
) -> Result<ParsedSeedAgentIssueArchiveCasRequest, (&'static str, String)> {
    parse_issue_archive_cas_request("AgentArchiveIssue", params)
}

// #9649: Parse and validate S2b `AgentRestoreIssue` parameters identically across CLI, MCP, and `seedd`.
pub fn parse_restore_issue_request(
    params: &Value,
) -> Result<ParsedSeedAgentIssueArchiveCasRequest, (&'static str, String)> {
    parse_issue_archive_cas_request("AgentRestoreIssue", params)
}

// #9652: Validate a caller-scoped idempotency key (non-empty after trim, 1..=128 UTF-8 bytes, NUL-free)
// #9652: returning the verb-specific invalid request error code.
fn validate_seed_idempotency_key(
    key: &str,
    error_code: &'static str,
) -> Result<(), (&'static str, String)> {
    if key.trim().is_empty()
        || key.is_empty()
        || key.len() > MAX_IDEMPOTENCY_KEY_BYTES
        || key.contains('\0')
    {
        return Err((
            error_code,
            format!(
                "`idempotency_key` must be non-empty after trim, NUL-free, and 1..={MAX_IDEMPOTENCY_KEY_BYTES} UTF-8 bytes"
            ),
        ));
    }
    Ok(())
}

// #9652: Raw wire request for S6b `AgentSendMessage` (rejects `target_session_id`, `expires_at`, unknown fields).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSeedAgentSendMessageRequest {
    session_id: String,
    message: String,
    idempotency_key: String,
}

// #9652: Validated S6b `AgentSendMessage` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSeedAgentSendMessageRequest {
    pub session_id: SeedSessionSelector,
    pub message: String,
    pub idempotency_key: String,
}

// #9652: Parse and validate S6b `AgentSendMessage` parameters identically across CLI, MCP, and `seedd`.
pub fn parse_send_message_request(
    params: &Value,
) -> Result<ParsedSeedAgentSendMessageRequest, (&'static str, String)> {
    // #9652: Reject positional JSON arrays and non-object values explicitly (serde tuple fallback).
    if !params.is_object() {
        return Err((
            AGENT_SEND_INVALID_REQUEST,
            "AgentSendMessage params must be a JSON object".to_string(),
        ));
    }
    // #9652: Fixed constant diagnostic so arbitrary caller-supplied unknown JSON keys/values
    // #9652: (which could carry a live bearer) are never reflected in error strings.
    let raw: RawSeedAgentSendMessageRequest =
        serde_json::from_value(params.clone()).map_err(|_| {
            (
            AGENT_SEND_INVALID_REQUEST,
            "invalid AgentSendMessage params: unexpected or malformed fields; check verb schema"
                .to_string(),
        )
        })?;
    let session_id = parse_seed_session_selector(&raw.session_id, AGENT_SEND_INVALID_REQUEST)?;
    if raw.message.trim().is_empty()
        || raw.message.is_empty()
        || raw.message.len() > SEED_AGENT_MESSAGE_MAX_BYTES
        || raw.message.contains('\0')
    {
        return Err((
            AGENT_SEND_INVALID_REQUEST,
            format!(
                "`message` must be non-empty after trim, NUL-free, and 1..={SEED_AGENT_MESSAGE_MAX_BYTES} UTF-8 bytes"
            ),
        ));
    }
    validate_seed_idempotency_key(&raw.idempotency_key, AGENT_SEND_INVALID_REQUEST)?;
    Ok(ParsedSeedAgentSendMessageRequest {
        session_id,
        message: raw.message,
        idempotency_key: raw.idempotency_key,
    })
}

// #9652: Raw wire request for S6b `AgentArchiveChild` (rejects `target_session_id`, `expected_*`, unknown fields).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSeedAgentArchiveChildRequest {
    session_id: String,
    idempotency_key: String,
}

// #9652: Validated S6b `AgentArchiveChild` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSeedAgentArchiveChildRequest {
    pub session_id: SeedSessionSelector,
    pub idempotency_key: String,
}

// #9652: Parse and validate S6b `AgentArchiveChild` parameters identically across CLI, MCP, and `seedd`.
pub fn parse_archive_child_request(
    params: &Value,
) -> Result<ParsedSeedAgentArchiveChildRequest, (&'static str, String)> {
    // #9652: Reject positional JSON arrays and non-object values explicitly (serde tuple fallback).
    if !params.is_object() {
        return Err((
            AGENT_ARCHIVE_INVALID_REQUEST,
            "AgentArchiveChild params must be a JSON object".to_string(),
        ));
    }
    // #9652: Fixed constant diagnostic so arbitrary caller-supplied unknown JSON keys/values
    // #9652: (which could carry a live bearer) are never reflected in error strings.
    let raw: RawSeedAgentArchiveChildRequest =
        serde_json::from_value(params.clone()).map_err(|_| {
            (
                AGENT_ARCHIVE_INVALID_REQUEST,
                "invalid AgentArchiveChild params: unexpected or malformed fields; check verb schema"
                    .to_string(),
            )
        })?;
    let session_id = parse_seed_session_selector(&raw.session_id, AGENT_ARCHIVE_INVALID_REQUEST)?;
    validate_seed_idempotency_key(&raw.idempotency_key, AGENT_ARCHIVE_INVALID_REQUEST)?;
    Ok(ParsedSeedAgentArchiveChildRequest {
        session_id,
        idempotency_key: raw.idempotency_key,
    })
}

// #9661: Validate a Seed wake name (1..=256 UTF-8 bytes, trimmed non-empty, zero ASCII
// #9661: control characters including NUL, and refusing `background-process-` prefix).
fn validate_seed_wake_name(name: &str) -> Result<(), (&'static str, String)> {
    if name.is_empty()
        || name.len() > SEED_WAKE_NAME_MAX_BYTES
        || name.trim().is_empty()
        || name.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return Err((
            AGENT_WAKE_INVALID_REQUEST,
            format!(
                "`name` must be non-empty after trim, free of ASCII control characters, and 1..={SEED_WAKE_NAME_MAX_BYTES} UTF-8 bytes"
            ),
        ));
    }
    if name
        .to_ascii_lowercase()
        .starts_with(SEED_WAKE_RESERVED_NAME_PREFIX)
        || name
            .trim()
            .to_ascii_lowercase()
            .starts_with(SEED_WAKE_RESERVED_NAME_PREFIX)
    {
        return Err((
            AGENT_WAKE_INVALID_REQUEST,
            format!(
                "`name` must not start with reserved prefix `{SEED_WAKE_RESERVED_NAME_PREFIX}`"
            ),
        ));
    }
    Ok(())
}

// #9661: Parse a canonical lowercase hyphenated non-nil UUID string for S4b `AgentCancelWake.job_id`.
fn parse_canonical_non_nil_wake_uuid(raw: &str) -> Result<Uuid, (&'static str, String)> {
    let id = Uuid::parse_str(raw).map_err(|_| {
        (
            AGENT_WAKE_INVALID_REQUEST,
            "`job_id` must be a canonical non-nil lowercase UUID".to_string(),
        )
    })?;
    if id.is_nil() || raw.len() != 36 || raw != id.hyphenated().to_string() {
        return Err((
            AGENT_WAKE_INVALID_REQUEST,
            "`job_id` must be a canonical non-nil lowercase UUID".to_string(),
        ));
    }
    Ok(id)
}

// #9661: Raw wire request for S4b `AgentScheduleWake` (rejects `idempotency_key`, `every_seconds`,
// #9664: `fresh`, `program_guard`, and all other unknown fields; S4a adds `when` and `timeout_seconds`
// #9664: strictly for `mode: "when"`).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSeedAgentScheduleWakeRequest {
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    in_seconds: Option<u64>,
    #[serde(default)]
    at: Option<String>,
    #[serde(default)]
    watch_session_id: Option<String>,
    #[serde(default)]
    when: Option<Value>,
    #[serde(default)]
    timeout_seconds: Option<u64>,
    #[serde(default)]
    name: Option<String>,
    message: String,
}

// #9664: Raw wire shape of `AgentScheduleWake.when` strictly allowing only `jobs_terminal`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSeedWakeWhen {
    jobs_terminal: Vec<String>,
}

// #9661: Parsed one-shot schedule or child-terminal trigger for S4b `AgentScheduleWake`.
// #9664: Extended with S4a `WhenJobsTerminal` for `mode: "when"`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SeedWakeSchedule {
    // #9661: Delayed self-wake (`mode: "resume"`) scheduled relative to commit time (`1..=86_400s`).
    ResumeInSeconds(u64),
    // #9661: Delayed self-wake (`mode: "resume"`) scheduled at an explicit clamped UTC timestamp.
    ResumeAt(DateTime<Utc>),
    // #9661: Controlled descendant terminal watch (`mode: "on_terminal"`).
    OnTerminal(SeedSessionSelector),
    // #9664: Controlled job-batch terminal wait (`mode: "when"`, `when.jobs_terminal`).
    WhenJobsTerminal {
        job_ids: Vec<Uuid>,
        timeout_seconds: Option<u64>,
    },
}

// #9661: Validated S4b `AgentScheduleWake` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSeedAgentScheduleWakeRequest {
    pub schedule: SeedWakeSchedule,
    pub name: Option<String>,
    pub message: String,
}

// #9661: Parse and validate S4b `AgentScheduleWake` parameters against an explicit `now` timestamp
// #9661: with strictly non-echoing diagnostics across CLI, MCP, and `seedd`.
pub fn parse_schedule_wake_request_at(
    params: &Value,
    now: DateTime<Utc>,
) -> Result<ParsedSeedAgentScheduleWakeRequest, (&'static str, String)> {
    // #9661: Reject positional JSON arrays and non-object values explicitly (serde tuple fallback).
    if !params.is_object() {
        return Err((
            AGENT_WAKE_INVALID_REQUEST,
            "AgentScheduleWake params must be a JSON object".to_string(),
        ));
    }
    // #9661: Fixed constant diagnostic so arbitrary caller-supplied unknown JSON keys/values
    // #9661: (including leaked session bearers or dropped fields) are never echoed in error strings.
    let raw: RawSeedAgentScheduleWakeRequest =
        serde_json::from_value(params.clone()).map_err(|_| {
            (
                AGENT_WAKE_INVALID_REQUEST,
                "invalid AgentScheduleWake params: unexpected or malformed fields; check verb schema"
                    .to_string(),
            )
        })?;
    if raw.message.is_empty()
        || raw.message.trim().is_empty()
        || raw.message.len() > SEED_WAKE_MESSAGE_MAX_BYTES
        || raw.message.contains('\0')
    {
        return Err((
            AGENT_WAKE_INVALID_REQUEST,
            format!(
                "`message` must be non-empty after trim, NUL-free, and 1..={SEED_WAKE_MESSAGE_MAX_BYTES} UTF-8 bytes"
            ),
        ));
    }
    if let Some(ref name) = raw.name {
        validate_seed_wake_name(name)?;
    }

    let schedule = match raw.mode.as_deref() {
        None | Some("resume") => {
            if raw.watch_session_id.is_some() {
                return Err((
                    AGENT_WAKE_INVALID_REQUEST,
                    "`watch_session_id` is forbidden when `mode` is \"resume\"".to_string(),
                ));
            }
            if raw.when.is_some() || raw.timeout_seconds.is_some() {
                return Err((
                    AGENT_WAKE_INVALID_REQUEST,
                    "conditional wait fields are only allowed when `mode` is \"when\"".to_string(),
                ));
            }
            match (raw.in_seconds, raw.at.as_deref()) {
                (Some(secs), None) => {
                    if !(SEED_WAKE_MIN_IN_SECONDS..=SEED_WAKE_MAX_IN_SECONDS).contains(&secs) {
                        return Err((
                            AGENT_WAKE_INVALID_REQUEST,
                            format!(
                                "`in_seconds` must be in {SEED_WAKE_MIN_IN_SECONDS}..={SEED_WAKE_MAX_IN_SECONDS}"
                            ),
                        ));
                    }
                    SeedWakeSchedule::ResumeInSeconds(secs)
                }
                (None, Some(at_raw)) => {
                    if at_raw.is_empty()
                        || at_raw.len() > 64
                        || at_raw.bytes().any(|b| b < 0x20 || b == 0x7f)
                    {
                        return Err((
                            AGENT_WAKE_INVALID_REQUEST,
                            "`at` must be a valid RFC3339 timestamp".to_string(),
                        ));
                    }
                    let parsed = DateTime::parse_from_rfc3339(at_raw)
                        .map_err(|_| {
                            (
                                AGENT_WAKE_INVALID_REQUEST,
                                "`at` must be a valid RFC3339 timestamp".to_string(),
                            )
                        })?
                        .with_timezone(&Utc);
                    let min_at = now - Duration::seconds(SEED_WAKE_AT_PAST_TOLERANCE_SECS);
                    let max_at = now + Duration::seconds(SEED_WAKE_MAX_IN_SECONDS as i64);
                    if parsed < min_at || parsed > max_at {
                        return Err((
                            AGENT_WAKE_INVALID_REQUEST,
                            format!(
                                "`at` must fall within (now - {SEED_WAKE_AT_PAST_TOLERANCE_SECS}s)..=(now + {SEED_WAKE_MAX_IN_SECONDS}s)"
                            ),
                        ));
                    }
                    let clamped = if parsed <= now { now } else { parsed };
                    SeedWakeSchedule::ResumeAt(clamped)
                }
                _ => {
                    return Err((
                        AGENT_WAKE_INVALID_REQUEST,
                        "mode \"resume\" requires exactly one of `in_seconds` or `at`".to_string(),
                    ));
                }
            }
        }
        Some("on_terminal") => {
            if raw.in_seconds.is_some() || raw.at.is_some() {
                return Err((
                    AGENT_WAKE_INVALID_REQUEST,
                    "`in_seconds` and `at` are forbidden when `mode` is \"on_terminal\""
                        .to_string(),
                ));
            }
            if raw.when.is_some() || raw.timeout_seconds.is_some() {
                return Err((
                    AGENT_WAKE_INVALID_REQUEST,
                    "conditional wait fields are only allowed when `mode` is \"when\"".to_string(),
                ));
            }
            let Some(ref raw_watch) = raw.watch_session_id else {
                return Err((
                    AGENT_WAKE_INVALID_REQUEST,
                    "mode \"on_terminal\" requires `watch_session_id`".to_string(),
                ));
            };
            let selector = parse_seed_session_selector(raw_watch, AGENT_WAKE_INVALID_REQUEST)?;
            SeedWakeSchedule::OnTerminal(selector)
        }
        Some("when") => {
            // #9664: Forbid timing/child-watch fields when `mode` is `"when"`.
            if raw.in_seconds.is_some() || raw.at.is_some() || raw.watch_session_id.is_some() {
                return Err((
                    AGENT_WAKE_INVALID_REQUEST,
                    "`in_seconds`, `at`, and `watch_session_id` are forbidden when `mode` is \"when\""
                        .to_string(),
                ));
            }
            let Some(when_val) = raw.when else {
                return Err((
                    AGENT_WAKE_INVALID_REQUEST,
                    "mode \"when\" requires `when` with `jobs_terminal`".to_string(),
                ));
            };
            if !when_val.is_object() {
                return Err((
                    AGENT_WAKE_INVALID_REQUEST,
                    "`when` must be a JSON object containing only `jobs_terminal`".to_string(),
                ));
            }
            // #9664: Fixed non-echoing diagnostic so unsupported `when.*` keys never echo raw input.
            let parsed_when: RawSeedWakeWhen = serde_json::from_value(when_val).map_err(|_| {
                (
                    AGENT_WAKE_INVALID_REQUEST,
                    "invalid `when` predicate: only `jobs_terminal` is supported".to_string(),
                )
            })?;
            if parsed_when.jobs_terminal.is_empty()
                || parsed_when.jobs_terminal.len() > SEED_WAKE_MAX_JOBS_TERMINAL
            {
                return Err((
                    AGENT_WAKE_INVALID_REQUEST,
                    format!(
                        "`when.jobs_terminal` must contain 1..={SEED_WAKE_MAX_JOBS_TERMINAL} unique canonical UUIDs"
                    ),
                ));
            }
            let mut job_ids = Vec::with_capacity(parsed_when.jobs_terminal.len());
            for raw_job_id in &parsed_when.jobs_terminal {
                let id = parse_canonical_non_nil_wake_uuid(raw_job_id)?;
                if job_ids.contains(&id) {
                    return Err((
                        AGENT_WAKE_INVALID_REQUEST,
                        "`when.jobs_terminal` must not contain duplicate job IDs".to_string(),
                    ));
                }
                job_ids.push(id);
            }
            if let Some(secs) = raw.timeout_seconds
                && !(SEED_WAKE_MIN_TIMEOUT_SECS..=SEED_WAKE_MAX_TIMEOUT_SECS).contains(&secs)
            {
                return Err((
                    AGENT_WAKE_INVALID_REQUEST,
                    format!(
                        "`timeout_seconds` must be in {SEED_WAKE_MIN_TIMEOUT_SECS}..={SEED_WAKE_MAX_TIMEOUT_SECS}"
                    ),
                ));
            }
            SeedWakeSchedule::WhenJobsTerminal {
                job_ids,
                timeout_seconds: raw.timeout_seconds,
            }
        }
        Some(_) => {
            return Err((
                AGENT_WAKE_INVALID_REQUEST,
                "`mode` must be \"resume\", \"on_terminal\", or \"when\"".to_string(),
            ));
        }
    };

    Ok(ParsedSeedAgentScheduleWakeRequest {
        schedule,
        name: raw.name,
        message: raw.message,
    })
}

// #9661: Parse and validate S4b `AgentScheduleWake` parameters using current UTC time.
pub fn parse_schedule_wake_request(
    params: &Value,
) -> Result<ParsedSeedAgentScheduleWakeRequest, (&'static str, String)> {
    parse_schedule_wake_request_at(params, Utc::now())
}

// #9661: Raw wire request for S4b `AgentListWakes` (rejects unknown fields without echoing).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSeedAgentListWakesRequest {
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    include_disabled: Option<bool>,
    #[serde(default)]
    limit: Option<i64>,
}

// #9661: Validated S4b `AgentListWakes` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSeedAgentListWakesRequest {
    pub session_id: Option<SeedSessionSelector>,
    pub include_disabled: bool,
    pub limit: usize,
}

// #9661: Parse and validate S4b `AgentListWakes` parameters identically across CLI, MCP, and `seedd`.
pub fn parse_list_wakes_request(
    params: &Value,
) -> Result<ParsedSeedAgentListWakesRequest, (&'static str, String)> {
    // #9661: Reject positional JSON arrays and non-object/non-null values explicitly.
    if !params.is_null() && !params.is_object() {
        return Err((
            AGENT_WAKE_INVALID_REQUEST,
            "AgentListWakes params must be null or a JSON object".to_string(),
        ));
    }
    let raw: RawSeedAgentListWakesRequest = if params.is_null() {
        RawSeedAgentListWakesRequest::default()
    } else {
        serde_json::from_value(params.clone()).map_err(|_| {
            (
                AGENT_WAKE_INVALID_REQUEST,
                "invalid AgentListWakes params: unexpected or malformed fields; check verb schema"
                    .to_string(),
            )
        })?
    };
    let session_id = raw
        .session_id
        .as_deref()
        .map(|s| parse_seed_session_selector(s, AGENT_WAKE_INVALID_REQUEST))
        .transpose()?;
    let limit = match raw.limit {
        Some(v) if (1..=SEED_WAKE_LIST_MAX_LIMIT as i64).contains(&v) => v as usize,
        Some(_) => {
            return Err((
                AGENT_WAKE_INVALID_REQUEST,
                format!("`limit` must be in 1..={SEED_WAKE_LIST_MAX_LIMIT}"),
            ));
        }
        None => SEED_WAKE_LIST_DEFAULT_LIMIT,
    };
    Ok(ParsedSeedAgentListWakesRequest {
        session_id,
        include_disabled: raw.include_disabled.unwrap_or(false),
        limit,
    })
}

// #9661: Raw wire request for S4b `AgentCancelWake` (rejects unknown fields without echoing).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSeedAgentCancelWakeRequest {
    #[serde(default)]
    job_id: Option<String>,
    #[serde(default)]
    name: Option<String>,
}

// #9661: Validated selector for S4b `AgentCancelWake`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SeedWakeCancelSelector {
    JobId(Uuid),
    Name(String),
}

// #9661: Parse and validate S4b `AgentCancelWake` parameters identically across CLI, MCP, and `seedd`.
pub fn parse_cancel_wake_request(
    params: &Value,
) -> Result<SeedWakeCancelSelector, (&'static str, String)> {
    // #9661: Reject positional JSON arrays and non-object values explicitly.
    if !params.is_object() {
        return Err((
            AGENT_WAKE_INVALID_REQUEST,
            "AgentCancelWake params must be a JSON object".to_string(),
        ));
    }
    let raw: RawSeedAgentCancelWakeRequest =
        serde_json::from_value(params.clone()).map_err(|_| {
            (
                AGENT_WAKE_INVALID_REQUEST,
                "invalid AgentCancelWake params: unexpected or malformed fields; check verb schema"
                    .to_string(),
            )
        })?;
    match (raw.job_id, raw.name) {
        (Some(raw_id), None) => Ok(SeedWakeCancelSelector::JobId(
            parse_canonical_non_nil_wake_uuid(&raw_id)?,
        )),
        (None, Some(name)) => {
            validate_seed_wake_name(&name)?;
            Ok(SeedWakeCancelSelector::Name(name))
        }
        _ => Err((
            AGENT_WAKE_INVALID_REQUEST,
            "AgentCancelWake requires exactly one of `job_id` or `name`".to_string(),
        )),
    }
}

// #9655: Parse and validate S6c hook-only `ClaimBoundaryMail` params (`null` or `{}` only,
// #9655: bearer-safe fixed diagnostic never echoing caller-supplied keys or values).
pub fn parse_claim_boundary_mail_request(params: &Value) -> Result<(), (&'static str, String)> {
    if params.is_null() {
        return Ok(());
    }
    let Some(map) = params.as_object() else {
        return Err((
            BOUNDARY_MAIL_INVALID_REQUEST,
            "ClaimBoundaryMail params must be null or an empty JSON object".to_string(),
        ));
    };
    if !map.is_empty() {
        return Err((
            BOUNDARY_MAIL_INVALID_REQUEST,
            "ClaimBoundaryMail accepts no fields".to_string(),
        ));
    }
    Ok(())
}

// #9655: Parse and validate S6c hook-only `ConfirmBoundaryMail` params (`ConfirmBoundaryMailParams`,
// #9655: <= 16 UUIDs, optional NUL-free bounded `provider_session_id` / `transcript_path`, and
// #9655: bearer-safe fixed diagnostics that never echo unknown keys or caller values).
pub fn parse_confirm_boundary_mail_request(
    params: &Value,
) -> Result<crate::boundary_mail_hook::ConfirmBoundaryMailParams, (&'static str, String)> {
    // #9655: Reject positional JSON arrays and non-object values explicitly (serde tuple fallback).
    if !params.is_object() {
        return Err((
            BOUNDARY_MAIL_INVALID_REQUEST,
            "ConfirmBoundaryMail params must be a JSON object".to_string(),
        ));
    }
    let raw: crate::boundary_mail_hook::ConfirmBoundaryMailParams =
        serde_json::from_value(params.clone()).map_err(|_| {
            (
            BOUNDARY_MAIL_INVALID_REQUEST,
            "invalid ConfirmBoundaryMail params: unexpected or malformed fields; check verb schema"
                .to_string(),
        )
        })?;
    if raw.message_ids.len() > BOUNDARY_MAIL_MAX_CONFIRM_IDS {
        return Err((
            BOUNDARY_MAIL_INVALID_REQUEST,
            format!("`message_ids` must contain at most {BOUNDARY_MAIL_MAX_CONFIRM_IDS} entries"),
        ));
    }
    if let Some(ref provider_session_id) = raw.provider_session_id
        && (provider_session_id.contains('\0')
            || provider_session_id.len() > BOUNDARY_MAIL_MAX_PROVIDER_SESSION_ID_BYTES)
    {
        return Err((
            BOUNDARY_MAIL_INVALID_REQUEST,
            format!(
                "`provider_session_id` must be NUL-free and at most {BOUNDARY_MAIL_MAX_PROVIDER_SESSION_ID_BYTES} UTF-8 bytes"
            ),
        ));
    }
    if let Some(ref transcript_path) = raw.transcript_path
        && (transcript_path.contains('\0')
            || transcript_path.len() > BOUNDARY_MAIL_MAX_TRANSCRIPT_PATH_BYTES)
    {
        return Err((
            BOUNDARY_MAIL_INVALID_REQUEST,
            format!(
                "`transcript_path` must be NUL-free and at most {BOUNDARY_MAIL_MAX_TRANSCRIPT_PATH_BYTES} UTF-8 bytes"
            ),
        ));
    }
    Ok(raw)
}

// #9664: Validate a plain Cargo package/target token (`1..=64` ASCII bytes, leading `[A-Za-z0-9_]`,
// #9664: remaining `[A-Za-z0-9_-]`; NEVER leading `-`, path separators, whitespace, or control chars).
#[must_use]
pub fn is_valid_seed_job_token(token: &str) -> bool {
    let bytes = token.as_bytes();
    if bytes.is_empty() || bytes.len() > SEED_JOB_TOKEN_MAX_BYTES {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_alphanumeric() || first == b'_') {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
}

// #9664: Parse a canonical lowercase hyphenated non-nil UUID string for S4a job IDs.
fn parse_canonical_non_nil_job_uuid(raw: &str) -> Result<Uuid, (&'static str, String)> {
    let id = Uuid::parse_str(raw).map_err(|_| {
        (
            AGENT_JOB_INVALID_REQUEST,
            "`job_id` must be a canonical non-nil lowercase UUID".to_string(),
        )
    })?;
    if id.is_nil() || raw.len() != 36 || raw != id.hyphenated().to_string() {
        return Err((
            AGENT_JOB_INVALID_REQUEST,
            "`job_id` must be a canonical non-nil lowercase UUID".to_string(),
        ));
    }
    Ok(id)
}

// #9664: Validate a bounded NUL-free, control-char-free trimmed non-empty string for job fields.
fn validate_seed_job_text(
    raw: &str,
    field: &'static str,
    max_bytes: usize,
) -> Result<(), (&'static str, String)> {
    if raw.is_empty()
        || raw.len() > max_bytes
        || raw.trim().is_empty()
        || raw.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return Err((
            AGENT_JOB_INVALID_REQUEST,
            format!(
                "`{field}` must be trimmed non-empty, free of ASCII control characters, and 1..={max_bytes} UTF-8 bytes"
            ),
        ));
    }
    Ok(())
}

// #9664: Validate an optional `bins` array (`0..=8` unique plain Cargo target tokens).
fn validate_seed_job_bins(bins: Vec<String>) -> Result<Vec<String>, (&'static str, String)> {
    if bins.len() > SEED_JOB_MAX_BINS {
        return Err((
            AGENT_JOB_INVALID_REQUEST,
            format!("`params.bins` must contain at most {SEED_JOB_MAX_BINS} unique tokens"),
        ));
    }
    let mut out = Vec::with_capacity(bins.len());
    for bin in bins {
        if !is_valid_seed_job_token(&bin) {
            return Err((
                AGENT_JOB_INVALID_REQUEST,
                "`params.bins` entries must be plain Cargo target tokens (no leading `-` or path chars)"
                    .to_string(),
            ));
        }
        if out.contains(&bin) {
            return Err((
                AGENT_JOB_INVALID_REQUEST,
                "`params.bins` must not contain duplicate entries".to_string(),
            ));
        }
        out.push(bin);
    }
    Ok(out)
}

// #9664: Completion wake policy for S4a `AgentSubmitJob`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SeedJobWake {
    #[default]
    OnFinish,
    None,
}

impl SeedJobWake {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OnFinish => "on_finish",
            Self::None => "none",
        }
    }
}

// #9664: Typed Cargo build subcommand for S4a `kind == "build"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SeedJobBuildCommand {
    #[default]
    Check,
    Build,
    Clippy,
}

impl SeedJobBuildCommand {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Check => "check",
            Self::Build => "build",
            Self::Clippy => "clippy",
        }
    }
}

// #9664: Job lifecycle state filter/value for S4a `AgentListJobs` and `main.agent_jobs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeedJobState {
    Running,
    Succeeded,
    Failed,
    Lost,
}

impl SeedJobState {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Lost => "lost",
        }
    }
}

// #9664: Validated typed Cargo build selector for S4a `AgentSubmitJob` (`kind == "build"`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeedJobBuildParams {
    pub command: SeedJobBuildCommand,
    pub package: Option<String>,
    pub workspace: bool,
    pub all_targets: bool,
    pub lib: bool,
    pub bins: Vec<String>,
    pub test: Option<String>,
    pub release: bool,
}

// #9664: Validated typed Cargo test selector for S4a `AgentSubmitJob` (`kind == "test"`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeedJobTestParams {
    pub package: Option<String>,
    pub workspace: bool,
    pub lib: bool,
    pub test: Option<String>,
    pub bins: Vec<String>,
    pub no_run: bool,
    pub filters: Vec<String>,
    pub test_threads: Option<u32>,
    pub release: bool,
}

// #9664: Typed job specification (`build` or `test` only) for S4a `AgentSubmitJob`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SeedJobSpec {
    Build(SeedJobBuildParams),
    Test(SeedJobTestParams),
}

impl SeedJobSpec {
    #[must_use]
    pub const fn kind_str(&self) -> &'static str {
        match self {
            Self::Build(_) => "build",
            Self::Test(_) => "test",
        }
    }

    // #9664: Canonical JSON representation used for deterministic idempotency hashing and storage.
    #[must_use]
    pub fn canonical_json(&self) -> Value {
        match self {
            Self::Build(b) => json!({
                "command": b.command.as_str(),
                "package": b.package,
                "workspace": b.workspace,
                "all_targets": b.all_targets,
                "lib": b.lib,
                "bins": b.bins,
                "test": b.test,
                "release": b.release,
            }),
            Self::Test(t) => json!({
                "package": t.package,
                "workspace": t.workspace,
                "lib": t.lib,
                "test": t.test,
                "bins": t.bins,
                "no_run": t.no_run,
                "filters": t.filters,
                "test_threads": t.test_threads,
                "release": t.release,
            }),
        }
    }
}

// #9664: Raw wire request for S4a `AgentSubmitJob` (forbids unknown keys without echoing).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSeedAgentSubmitJobRequest {
    kind: String,
    idempotency_key: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    wake: Option<String>,
    #[serde(default)]
    source_session_id: Option<String>,
    #[serde(default)]
    timeout_seconds: Option<u64>,
    #[serde(default)]
    params: Option<Value>,
}

// #9664: Raw wire shape of `AgentSubmitJob.params` when `kind == "build"`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSeedJobBuildParams {
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    package: Option<String>,
    #[serde(default)]
    workspace: Option<bool>,
    #[serde(default)]
    all_targets: Option<bool>,
    #[serde(default)]
    lib: Option<bool>,
    #[serde(default)]
    bins: Option<Vec<String>>,
    #[serde(default)]
    test: Option<String>,
    #[serde(default)]
    release: Option<bool>,
}

// #9664: Raw wire shape of `AgentSubmitJob.params` when `kind == "test"`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSeedJobTestParams {
    #[serde(default)]
    package: Option<String>,
    #[serde(default)]
    workspace: Option<bool>,
    #[serde(default)]
    lib: Option<bool>,
    #[serde(default)]
    test: Option<String>,
    #[serde(default)]
    bins: Option<Vec<String>>,
    #[serde(default)]
    no_run: Option<bool>,
    #[serde(default)]
    filters: Option<Vec<String>>,
    #[serde(default)]
    test_threads: Option<u32>,
    #[serde(default)]
    release: Option<bool>,
}

// #9664: Validated S4a `AgentSubmitJob` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSeedAgentSubmitJobRequest {
    pub idempotency_key: String,
    pub name: Option<String>,
    pub wake: SeedJobWake,
    pub source_session_id: Option<SeedSessionSelector>,
    pub timeout_seconds: u64,
    pub spec: SeedJobSpec,
}

// #9664: Parse and validate S4a `AgentSubmitJob` parameters identically across CLI, MCP, and `seedd`
// #9664: with strictly non-echoing diagnostics and flag-smuggling prevention.
pub fn parse_submit_job_request(
    params: &Value,
) -> Result<ParsedSeedAgentSubmitJobRequest, (&'static str, String)> {
    if !params.is_object() {
        return Err((
            AGENT_JOB_INVALID_REQUEST,
            "AgentSubmitJob params must be a JSON object".to_string(),
        ));
    }
    let raw: RawSeedAgentSubmitJobRequest =
        serde_json::from_value(params.clone()).map_err(|_| {
            (
                AGENT_JOB_INVALID_REQUEST,
                "invalid AgentSubmitJob params: unexpected or malformed fields; check verb schema"
                    .to_string(),
            )
        })?;
    validate_seed_job_text(
        &raw.idempotency_key,
        "idempotency_key",
        MAX_IDEMPOTENCY_KEY_BYTES,
    )?;
    if let Some(ref name) = raw.name {
        validate_seed_job_text(name, "name", SEED_JOB_NAME_MAX_BYTES)?;
    }
    let wake = match raw.wake.as_deref() {
        None | Some("on_finish") => SeedJobWake::OnFinish,
        Some("none") => SeedJobWake::None,
        Some(_) => {
            return Err((
                AGENT_JOB_INVALID_REQUEST,
                "`wake` must be \"on_finish\" or \"none\"".to_string(),
            ));
        }
    };
    let source_session_id = raw
        .source_session_id
        .as_deref()
        .map(|s| parse_seed_session_selector(s, AGENT_JOB_INVALID_REQUEST))
        .transpose()?;
    let timeout_seconds = match raw.timeout_seconds {
        None => SEED_JOB_DEFAULT_TIMEOUT_SECS,
        Some(secs) if (SEED_JOB_MIN_TIMEOUT_SECS..=SEED_JOB_MAX_TIMEOUT_SECS).contains(&secs) => {
            secs
        }
        Some(_) => {
            return Err((
                AGENT_JOB_INVALID_REQUEST,
                format!(
                    "`timeout_seconds` must be in {SEED_JOB_MIN_TIMEOUT_SECS}..={SEED_JOB_MAX_TIMEOUT_SECS}"
                ),
            ));
        }
    };
    let inner_val = match raw.params {
        None | Some(Value::Null) => Value::Object(serde_json::Map::new()),
        Some(val) if val.is_object() => val,
        Some(_) => {
            return Err((
                AGENT_JOB_INVALID_REQUEST,
                "`params` must be a JSON object".to_string(),
            ));
        }
    };

    let spec = match raw.kind.as_str() {
        "build" => {
            let b: RawSeedJobBuildParams = serde_json::from_value(inner_val).map_err(|_| {
                (
                    AGENT_JOB_INVALID_REQUEST,
                    "invalid build `params`: unexpected or malformed fields; check verb schema"
                        .to_string(),
                )
            })?;
            let command = match b.command.as_deref() {
                None | Some("check") => SeedJobBuildCommand::Check,
                Some("build") => SeedJobBuildCommand::Build,
                Some("clippy") => SeedJobBuildCommand::Clippy,
                Some(_) => {
                    return Err((
                        AGENT_JOB_INVALID_REQUEST,
                        "`params.command` must be \"check\", \"build\", or \"clippy\"".to_string(),
                    ));
                }
            };
            let workspace = b.workspace.unwrap_or(false);
            if let Some(ref pkg) = b.package {
                if !is_valid_seed_job_token(pkg) {
                    return Err((
                        AGENT_JOB_INVALID_REQUEST,
                        "`params.package` must be a plain Cargo package token (no leading `-` or path chars)"
                            .to_string(),
                    ));
                }
                if workspace {
                    return Err((
                        AGENT_JOB_INVALID_REQUEST,
                        "`params.workspace: true` and `params.package` are mutually exclusive"
                            .to_string(),
                    ));
                }
            }
            if let Some(ref test_name) = b.test
                && !is_valid_seed_job_token(test_name)
            {
                return Err((
                    AGENT_JOB_INVALID_REQUEST,
                    "`params.test` must be a plain Cargo test target token (no leading `-` or path chars)"
                        .to_string(),
                ));
            }
            let bins = validate_seed_job_bins(b.bins.unwrap_or_default())?;
            SeedJobSpec::Build(SeedJobBuildParams {
                command,
                package: b.package,
                workspace,
                all_targets: b.all_targets.unwrap_or(false),
                lib: b.lib.unwrap_or(false),
                bins,
                test: b.test,
                release: b.release.unwrap_or(false),
            })
        }
        "test" => {
            let t: RawSeedJobTestParams = serde_json::from_value(inner_val).map_err(|_| {
                (
                    AGENT_JOB_INVALID_REQUEST,
                    "invalid test `params`: unexpected or malformed fields; check verb schema"
                        .to_string(),
                )
            })?;
            let workspace = t.workspace.unwrap_or(false);
            if let Some(ref pkg) = t.package {
                if !is_valid_seed_job_token(pkg) {
                    return Err((
                        AGENT_JOB_INVALID_REQUEST,
                        "`params.package` must be a plain Cargo package token (no leading `-` or path chars)"
                            .to_string(),
                    ));
                }
                if workspace {
                    return Err((
                        AGENT_JOB_INVALID_REQUEST,
                        "`params.workspace: true` and `params.package` are mutually exclusive"
                            .to_string(),
                    ));
                }
            }
            if let Some(ref test_name) = t.test
                && !is_valid_seed_job_token(test_name)
            {
                return Err((
                    AGENT_JOB_INVALID_REQUEST,
                    "`params.test` must be a plain Cargo test target token (no leading `-` or path chars)"
                        .to_string(),
                ));
            }
            let bins = validate_seed_job_bins(t.bins.unwrap_or_default())?;
            let filters = t.filters.unwrap_or_default();
            if filters.len() > SEED_JOB_MAX_FILTERS {
                return Err((
                    AGENT_JOB_INVALID_REQUEST,
                    format!("`params.filters` must contain at most {SEED_JOB_MAX_FILTERS} entries"),
                ));
            }
            for filter in &filters {
                validate_seed_job_text(filter, "params.filters", SEED_JOB_FILTER_MAX_BYTES)?;
                // #9664: Forbid leading `-` (including after whitespace) so libtest flags cannot be smuggled.
                if filter.starts_with('-') || filter.trim_start().starts_with('-') {
                    return Err((
                        AGENT_JOB_INVALID_REQUEST,
                        "`params.filters` entries must not start with `-`".to_string(),
                    ));
                }
            }
            if let Some(threads) = t.test_threads
                && !(1..=SEED_JOB_MAX_TEST_THREADS).contains(&threads)
            {
                return Err((
                    AGENT_JOB_INVALID_REQUEST,
                    format!("`params.test_threads` must be in 1..={SEED_JOB_MAX_TEST_THREADS}"),
                ));
            }
            SeedJobSpec::Test(SeedJobTestParams {
                package: t.package,
                workspace,
                lib: t.lib.unwrap_or(false),
                test: t.test,
                bins,
                no_run: t.no_run.unwrap_or(false),
                filters,
                test_threads: t.test_threads,
                release: t.release.unwrap_or(false),
            })
        }
        _ => {
            return Err((
                AGENT_JOB_INVALID_REQUEST,
                "`kind` must be \"build\" or \"test\"".to_string(),
            ));
        }
    };

    Ok(ParsedSeedAgentSubmitJobRequest {
        idempotency_key: raw.idempotency_key,
        name: raw.name,
        wake,
        source_session_id,
        timeout_seconds,
        spec,
    })
}

// #9664: Raw wire request for S4a `AgentGetJob` (forbids unknown keys without echoing).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSeedAgentGetJobRequest {
    job_id: String,
    #[serde(default)]
    log_tail_bytes: Option<u64>,
}

// #9664: Validated S4a `AgentGetJob` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSeedAgentGetJobRequest {
    pub job_id: Uuid,
    pub log_tail_bytes: usize,
}

// #9664: Parse and validate S4a `AgentGetJob` parameters identically across CLI, MCP, and `seedd`.
pub fn parse_get_job_request(
    params: &Value,
) -> Result<ParsedSeedAgentGetJobRequest, (&'static str, String)> {
    if !params.is_object() {
        return Err((
            AGENT_JOB_INVALID_REQUEST,
            "AgentGetJob params must be a JSON object".to_string(),
        ));
    }
    let raw: RawSeedAgentGetJobRequest = serde_json::from_value(params.clone()).map_err(|_| {
        (
            AGENT_JOB_INVALID_REQUEST,
            "invalid AgentGetJob params: unexpected or malformed fields; check verb schema"
                .to_string(),
        )
    })?;
    let job_id = parse_canonical_non_nil_job_uuid(&raw.job_id)?;
    let log_tail_bytes = match raw.log_tail_bytes {
        None => SEED_JOB_GET_DEFAULT_LOG_TAIL_BYTES,
        Some(n) if n <= SEED_JOB_GET_MAX_LOG_TAIL_BYTES as u64 => n as usize,
        Some(_) => {
            return Err((
                AGENT_JOB_INVALID_REQUEST,
                format!("`log_tail_bytes` must be in 0..={SEED_JOB_GET_MAX_LOG_TAIL_BYTES}"),
            ));
        }
    };
    Ok(ParsedSeedAgentGetJobRequest {
        job_id,
        log_tail_bytes,
    })
}

// #9664: Raw wire request for S4a `AgentListJobs` (forbids unknown keys without echoing).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSeedAgentListJobsRequest {
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    limit: Option<i64>,
}

// #9664: Validated S4a `AgentListJobs` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSeedAgentListJobsRequest {
    pub session_id: Option<SeedSessionSelector>,
    pub state: Option<SeedJobState>,
    pub limit: usize,
}

// #9664: Parse and validate S4a `AgentListJobs` parameters identically across CLI, MCP, and `seedd`.
pub fn parse_list_jobs_request(
    params: &Value,
) -> Result<ParsedSeedAgentListJobsRequest, (&'static str, String)> {
    if !params.is_null() && !params.is_object() {
        return Err((
            AGENT_JOB_INVALID_REQUEST,
            "AgentListJobs params must be null or a JSON object".to_string(),
        ));
    }
    let raw: RawSeedAgentListJobsRequest = if params.is_null() {
        RawSeedAgentListJobsRequest::default()
    } else {
        serde_json::from_value(params.clone()).map_err(|_| {
            (
                AGENT_JOB_INVALID_REQUEST,
                "invalid AgentListJobs params: unexpected or malformed fields; check verb schema"
                    .to_string(),
            )
        })?
    };
    let session_id = raw
        .session_id
        .as_deref()
        .map(|s| parse_seed_session_selector(s, AGENT_JOB_INVALID_REQUEST))
        .transpose()?;
    let state = match raw.state.as_deref() {
        None => None,
        Some("running") => Some(SeedJobState::Running),
        Some("succeeded") => Some(SeedJobState::Succeeded),
        Some("failed") => Some(SeedJobState::Failed),
        Some("lost") => Some(SeedJobState::Lost),
        Some(_) => {
            return Err((
                AGENT_JOB_INVALID_REQUEST,
                "`state` must be \"running\", \"succeeded\", \"failed\", or \"lost\"".to_string(),
            ));
        }
    };
    let limit = match raw.limit {
        None => SEED_JOB_LIST_DEFAULT_LIMIT,
        Some(v) if (1..=SEED_JOB_LIST_MAX_LIMIT as i64).contains(&v) => v as usize,
        Some(_) => {
            return Err((
                AGENT_JOB_INVALID_REQUEST,
                format!("`limit` must be in 1..={SEED_JOB_LIST_MAX_LIMIT}"),
            ));
        }
    };
    Ok(ParsedSeedAgentListJobsRequest {
        session_id,
        state,
        limit,
    })
}

// #9664: Raw wire request for S4a `AgentCancelJob` (forbids unknown keys without echoing).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSeedAgentCancelJobRequest {
    job_id: String,
}

// #9664: Validated S4a `AgentCancelJob` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSeedAgentCancelJobRequest {
    pub job_id: Uuid,
}

// #9664: Parse and validate S4a `AgentCancelJob` parameters identically across CLI, MCP, and `seedd`.
pub fn parse_cancel_job_request(
    params: &Value,
) -> Result<ParsedSeedAgentCancelJobRequest, (&'static str, String)> {
    if !params.is_object() {
        return Err((
            AGENT_JOB_INVALID_REQUEST,
            "AgentCancelJob params must be a JSON object".to_string(),
        ));
    }
    let raw: RawSeedAgentCancelJobRequest =
        serde_json::from_value(params.clone()).map_err(|_| {
            (
                AGENT_JOB_INVALID_REQUEST,
                "invalid AgentCancelJob params: unexpected or malformed fields; check verb schema"
                    .to_string(),
            )
        })?;
    let job_id = parse_canonical_non_nil_job_uuid(&raw.job_id)?;
    Ok(ParsedSeedAgentCancelJobRequest { job_id })
}

// #9635: Build the compact `AgentGetAuthorityCatalog` response derived strictly from `SEED_VERBS`.
// #9655: Excludes `SeedVerbKind::Hook` verbs from both summary/full lists and `{"verb": ...}` lookups.
pub fn seed_authority_catalog_response(
    session_id: Uuid,
    params: &Value,
) -> Result<Value, (&'static str, String)> {
    let request = parse_catalog_request(params)?;
    if let Some(raw_verb) = request.verb.as_deref() {
        let stripped = strip_mcp_tool_prefix(raw_verb);
        let Some(entry) =
            by_method_or_tool(stripped).filter(|entry| entry.kind != SeedVerbKind::Hook)
        else {
            if stripped.starts_with("Agent") || stripped.starts_with("rsi_control_") {
                return Err((
                    AGENT_VERB_NOT_IN_SEED,
                    format!("verb `{raw_verb}` is not in the Seed verb catalog"),
                ));
            }
            return Err((
                AUTHORITY_CATALOG_UNKNOWN_VERB,
                format!("unknown catalog verb `{raw_verb}`"),
            ));
        };
        let mut control = json!({
            "method": entry.method,
            "description": entry.description,
            "permitted": true,
            "parameters": entry.parameters(),
            "example": entry.example(),
        });
        if let Some(tool) = entry.tool_name {
            control["native_tool"] = Value::String(tool.to_string());
        }
        return Ok(json!({
            "schema_version": SEED_AUTHORITY_CATALOG_SCHEMA_VERSION,
            "session_id": session_id,
            "roles": ["worker"],
            "pending": false,
            "control": control,
        }));
    }

    let fields = request.fields.unwrap_or_default();
    let controls: Vec<Value> = catalog_verbs()
        .map(|entry| {
            let description = match fields {
                SeedCatalogFields::Summary => entry.summary,
                SeedCatalogFields::Full => entry.description,
            };
            let mut item = json!({
                "method": entry.method,
                "description": description,
            });
            if let Some(tool) = entry.tool_name {
                item["native_tool"] = Value::String(tool.to_string());
            }
            item
        })
        .collect();
    let view = match fields {
        SeedCatalogFields::Summary => "summary",
        SeedCatalogFields::Full => "full",
    };
    Ok(json!({
        "schema_version": SEED_AUTHORITY_CATALOG_SCHEMA_VERSION,
        "session_id": session_id,
        "roles": ["worker"],
        "pending": false,
        "view": view,
        "controls": controls,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    // #9664: Verify `SEED_VERBS` holds all 28 S4a entries (24 MCP tools + 2 RpcRead + 2 Hook; 26 cataloged).
    #[test]
    fn seed_verbs_s4a_table_contains_twenty_eight_entries_and_twenty_four_mcp_tools() {
        let methods: Vec<&str> = SEED_VERBS.iter().map(|v| v.method).collect();
        assert_eq!(
            methods,
            vec![
                "AgentGetAuthorityCatalog",
                "AgentGetIssue",
                "AgentListIssues",
                "AgentCreateIssue",
                "AgentUpdateIssue",
                "AgentUpdateIssueStatus",
                "AgentGetStatus",
                "AgentReadSessionEvents",
                "AgentSpawnChild",
                "AgentContinueChild",
                "AgentHalt",
                "AgentSetIssueDependency",
                "AgentListIssueEvents",
                "AgentArchiveIssue",
                "AgentRestoreIssue",
                "AgentSendMessage",
                "AgentArchiveChild",
                "AgentScheduleWake",
                "AgentListWakes",
                "AgentCancelWake",
                "AgentSubmitJob",
                "AgentGetJob",
                "AgentListJobs",
                "AgentCancelJob",
                "GetHealthStatus",
                "GetDaemonCapabilities",
                "ClaimBoundaryMail",
                "ConfirmBoundaryMail",
            ]
        );
        let catalog_methods: Vec<&str> = catalog_verbs().map(|v| v.method).collect();
        assert_eq!(catalog_methods.len(), 26);
        assert!(!catalog_methods.contains(&"ClaimBoundaryMail"));
        assert!(!catalog_methods.contains(&"ConfirmBoundaryMail"));
        let tools: Vec<&str> = mcp_tools().filter_map(|v| v.tool_name).collect();
        assert_eq!(
            tools,
            vec![
                "rsi_control_authority_catalog",
                "rsi_control_get_issue",
                "rsi_control_list_issues",
                "rsi_control_create_issue",
                "rsi_control_update_issue",
                "rsi_control_update_issue_status",
                "rsi_control_get_status",
                "rsi_control_read_session_events",
                "rsi_control_spawn_child",
                "rsi_control_continue_child",
                "rsi_control_halt",
                "rsi_control_set_issue_dependency",
                "rsi_control_list_issue_events",
                "rsi_control_archive_issue",
                "rsi_control_restore_issue",
                "rsi_control_send_message",
                "rsi_control_archive_child",
                "rsi_control_schedule_wake",
                "rsi_control_list_wakes",
                "rsi_control_cancel_wake",
                "rsi_control_submit_job",
                "rsi_control_get_job",
                "rsi_control_list_jobs",
                "rsi_control_cancel_job",
            ]
        );
        for verb in SEED_VERBS {
            assert!(verb.parameters().is_object());
            assert!(verb.example().is_object());
            // #9639: Every catalog example must pass its own `validate_params`.
            assert_eq!(
                verb.validate_params(&verb.example()),
                Ok(()),
                "example failed validate_params for {}",
                verb.method
            );
            let env: Value = serde_json::from_str(&verb.envelope_json()).unwrap();
            assert_eq!(env["schema_version"], 1);
            assert_eq!(env["method"], verb.method);
        }
        assert_eq!(
            SEED_MCP_TOOL_PREFIX,
            format!("mcp__{}__", crate::identity::MCP_SERVER_NAME)
        );
    }

    #[test]
    fn catalog_response_serves_summary_full_and_single_verb_with_prefix_stripping() {
        let sid = Uuid::new_v4();
        let summary = seed_authority_catalog_response(sid, &json!({})).unwrap();
        assert_eq!(summary["schema_version"], 1);
        assert_eq!(summary["session_id"], sid.to_string());
        assert_eq!(summary["roles"], json!(["worker"]));
        assert_eq!(summary["pending"], false);
        assert_eq!(summary["view"], "summary");
        let controls = summary["controls"].as_array().unwrap();
        // #9664: Hook-only verbs (`ClaimBoundaryMail`, `ConfirmBoundaryMail`) stay out of catalog responses (26 cataloged).
        assert_eq!(controls.len(), catalog_verbs().count());
        assert_eq!(controls.len(), 26);
        assert!(controls.iter().all(|c| {
            !matches!(
                c["method"].as_str(),
                Some("ClaimBoundaryMail" | "ConfirmBoundaryMail")
            )
        }));
        assert_eq!(controls[0]["method"], "AgentGetAuthorityCatalog");
        assert_eq!(controls[0]["native_tool"], "rsi_control_authority_catalog");
        assert_eq!(controls[1]["method"], "AgentGetIssue");
        assert_eq!(controls[1]["native_tool"], "rsi_control_get_issue");
        // #9642: Verify S3/S5 entries occupy slots 6 and 7 before RPC-only reads.
        assert_eq!(controls[6]["method"], "AgentGetStatus");
        assert_eq!(controls[6]["native_tool"], "rsi_control_get_status");
        assert_eq!(controls[7]["method"], "AgentReadSessionEvents");
        assert_eq!(
            controls[7]["native_tool"],
            "rsi_control_read_session_events"
        );
        // #9649: Verify S6/S4c child lifecycle entries occupy slots 8..=10.
        assert_eq!(controls[8]["method"], "AgentSpawnChild");
        assert_eq!(controls[8]["native_tool"], "rsi_control_spawn_child");
        assert_eq!(controls[9]["method"], "AgentContinueChild");
        assert_eq!(controls[9]["native_tool"], "rsi_control_continue_child");
        assert_eq!(controls[10]["method"], "AgentHalt");
        assert_eq!(controls[10]["native_tool"], "rsi_control_halt");
        // #9649: Verify S2b Issue dependency/events/archive/restore entries occupy slots 11..=14 before RPC-only reads.
        assert_eq!(controls[11]["method"], "AgentSetIssueDependency");
        assert_eq!(
            controls[11]["native_tool"],
            "rsi_control_set_issue_dependency"
        );
        assert_eq!(controls[12]["method"], "AgentListIssueEvents");
        assert_eq!(controls[12]["native_tool"], "rsi_control_list_issue_events");
        assert_eq!(controls[13]["method"], "AgentArchiveIssue");
        assert_eq!(controls[13]["native_tool"], "rsi_control_archive_issue");
        assert_eq!(controls[14]["method"], "AgentRestoreIssue");
        assert_eq!(controls[14]["native_tool"], "rsi_control_restore_issue");
        // #9661: Verify S6b child messaging & archive entries occupy slots 15..=16.
        assert_eq!(controls[15]["method"], "AgentSendMessage");
        assert_eq!(controls[15]["native_tool"], "rsi_control_send_message");
        assert_eq!(controls[16]["method"], "AgentArchiveChild");
        assert_eq!(controls[16]["native_tool"], "rsi_control_archive_child");
        // #9661: Verify S4b wake scheduling/listing/cancelling entries occupy slots 17..=19 before RPC-only reads.
        assert_eq!(controls[17]["method"], "AgentScheduleWake");
        assert_eq!(controls[17]["native_tool"], "rsi_control_schedule_wake");
        assert_eq!(controls[18]["method"], "AgentListWakes");
        assert_eq!(controls[18]["native_tool"], "rsi_control_list_wakes");
        assert_eq!(controls[19]["method"], "AgentCancelWake");
        assert_eq!(controls[19]["native_tool"], "rsi_control_cancel_wake");
        // #9664: Verify S4a job verbs occupy slots 20..=23 before RPC-only reads.
        assert_eq!(controls[20]["method"], "AgentSubmitJob");
        assert_eq!(controls[20]["native_tool"], "rsi_control_submit_job");
        assert_eq!(controls[21]["method"], "AgentGetJob");
        assert_eq!(controls[21]["native_tool"], "rsi_control_get_job");
        assert_eq!(controls[22]["method"], "AgentListJobs");
        assert_eq!(controls[22]["native_tool"], "rsi_control_list_jobs");
        assert_eq!(controls[23]["method"], "AgentCancelJob");
        assert_eq!(controls[23]["native_tool"], "rsi_control_cancel_job");
        assert_eq!(controls[24]["method"], "GetHealthStatus");
        assert!(controls[24].get("native_tool").is_none());
        assert_eq!(controls[25]["method"], "GetDaemonCapabilities");
        assert!(controls[25].get("native_tool").is_none());

        let full = seed_authority_catalog_response(sid, &json!({"fields": "full"})).unwrap();
        assert_eq!(full["view"], "full");
        assert_eq!(
            full["controls"][0]["description"],
            SEED_VERBS[0].description
        );

        let null_params = seed_authority_catalog_response(sid, &Value::Null).unwrap();
        assert_eq!(null_params, summary);

        for spelling in [
            "AgentGetAuthorityCatalog",
            "rsi_control_authority_catalog",
            "mcp__seed-agent__rsi_control_authority_catalog",
            "mcp__rsi-agent__rsi_control_authority_catalog",
        ] {
            let detail = seed_authority_catalog_response(sid, &json!({"verb": spelling})).unwrap();
            assert_eq!(detail["schema_version"], 1);
            assert_eq!(detail["session_id"], sid.to_string());
            assert_eq!(detail["roles"], json!(["worker"]));
            assert_eq!(detail["pending"], false);
            assert!(detail.get("controls").is_none());
            assert_eq!(detail["control"]["method"], "AgentGetAuthorityCatalog");
            assert_eq!(
                detail["control"]["native_tool"],
                "rsi_control_authority_catalog"
            );
            assert_eq!(detail["control"]["permitted"], true);
            assert_eq!(detail["control"]["parameters"], SEED_VERBS[0].parameters());
        }

        let get_issue = seed_authority_catalog_response(
            sid,
            &json!({"verb": "mcp__seed-agent__rsi_control_get_issue"}),
        )
        .unwrap();
        assert_eq!(get_issue["control"]["method"], "AgentGetIssue");
        assert_eq!(get_issue["control"]["native_tool"], "rsi_control_get_issue");

        // #9642: Verify single-verb catalog lookups for `AgentGetStatus` and `AgentReadSessionEvents`.
        // #9646: Verify single-verb catalog lookups for `AgentSpawnChild`, `AgentContinueChild`, and `AgentHalt`.
        for (spelling, method, tool) in [
            ("AgentGetStatus", "AgentGetStatus", "rsi_control_get_status"),
            (
                "mcp__seed-agent__rsi_control_get_status",
                "AgentGetStatus",
                "rsi_control_get_status",
            ),
            (
                "AgentReadSessionEvents",
                "AgentReadSessionEvents",
                "rsi_control_read_session_events",
            ),
            (
                "mcp__seed-agent__rsi_control_read_session_events",
                "AgentReadSessionEvents",
                "rsi_control_read_session_events",
            ),
            (
                "AgentSpawnChild",
                "AgentSpawnChild",
                "rsi_control_spawn_child",
            ),
            (
                "mcp__seed-agent__rsi_control_spawn_child",
                "AgentSpawnChild",
                "rsi_control_spawn_child",
            ),
            (
                "AgentContinueChild",
                "AgentContinueChild",
                "rsi_control_continue_child",
            ),
            (
                "mcp__seed-agent__rsi_control_continue_child",
                "AgentContinueChild",
                "rsi_control_continue_child",
            ),
            ("AgentHalt", "AgentHalt", "rsi_control_halt"),
            (
                "mcp__seed-agent__rsi_control_halt",
                "AgentHalt",
                "rsi_control_halt",
            ),
            // #9649: Verify single-verb catalog lookups for all 4 S2b verbs.
            (
                "AgentSetIssueDependency",
                "AgentSetIssueDependency",
                "rsi_control_set_issue_dependency",
            ),
            (
                "mcp__seed-agent__rsi_control_set_issue_dependency",
                "AgentSetIssueDependency",
                "rsi_control_set_issue_dependency",
            ),
            (
                "AgentListIssueEvents",
                "AgentListIssueEvents",
                "rsi_control_list_issue_events",
            ),
            (
                "mcp__seed-agent__rsi_control_list_issue_events",
                "AgentListIssueEvents",
                "rsi_control_list_issue_events",
            ),
            (
                "AgentArchiveIssue",
                "AgentArchiveIssue",
                "rsi_control_archive_issue",
            ),
            (
                "mcp__seed-agent__rsi_control_archive_issue",
                "AgentArchiveIssue",
                "rsi_control_archive_issue",
            ),
            (
                "AgentRestoreIssue",
                "AgentRestoreIssue",
                "rsi_control_restore_issue",
            ),
            (
                "mcp__seed-agent__rsi_control_restore_issue",
                "AgentRestoreIssue",
                "rsi_control_restore_issue",
            ),
            // #9652: Verify single-verb catalog lookups for S6b child messaging & archive verbs.
            (
                "AgentSendMessage",
                "AgentSendMessage",
                "rsi_control_send_message",
            ),
            (
                "mcp__seed-agent__rsi_control_send_message",
                "AgentSendMessage",
                "rsi_control_send_message",
            ),
            (
                "AgentArchiveChild",
                "AgentArchiveChild",
                "rsi_control_archive_child",
            ),
            (
                "mcp__seed-agent__rsi_control_archive_child",
                "AgentArchiveChild",
                "rsi_control_archive_child",
            ),
            // #9661: Verify single-verb catalog lookups for S4b wake verbs.
            (
                "AgentScheduleWake",
                "AgentScheduleWake",
                "rsi_control_schedule_wake",
            ),
            (
                "mcp__seed-agent__rsi_control_schedule_wake",
                "AgentScheduleWake",
                "rsi_control_schedule_wake",
            ),
            ("AgentListWakes", "AgentListWakes", "rsi_control_list_wakes"),
            (
                "mcp__seed-agent__rsi_control_list_wakes",
                "AgentListWakes",
                "rsi_control_list_wakes",
            ),
            (
                "AgentCancelWake",
                "AgentCancelWake",
                "rsi_control_cancel_wake",
            ),
            (
                "mcp__seed-agent__rsi_control_cancel_wake",
                "AgentCancelWake",
                "rsi_control_cancel_wake",
            ),
            // #9664: Verify single-verb catalog lookups for S4a job verbs.
            ("AgentSubmitJob", "AgentSubmitJob", "rsi_control_submit_job"),
            (
                "mcp__seed-agent__rsi_control_submit_job",
                "AgentSubmitJob",
                "rsi_control_submit_job",
            ),
            ("AgentGetJob", "AgentGetJob", "rsi_control_get_job"),
            (
                "mcp__seed-agent__rsi_control_get_job",
                "AgentGetJob",
                "rsi_control_get_job",
            ),
            ("AgentListJobs", "AgentListJobs", "rsi_control_list_jobs"),
            (
                "mcp__seed-agent__rsi_control_list_jobs",
                "AgentListJobs",
                "rsi_control_list_jobs",
            ),
            ("AgentCancelJob", "AgentCancelJob", "rsi_control_cancel_job"),
            (
                "mcp__seed-agent__rsi_control_cancel_job",
                "AgentCancelJob",
                "rsi_control_cancel_job",
            ),
        ] {
            let detail = seed_authority_catalog_response(sid, &json!({"verb": spelling})).unwrap();
            assert_eq!(detail["control"]["method"], method);
            assert_eq!(detail["control"]["native_tool"], tool);
        }

        let health =
            seed_authority_catalog_response(sid, &json!({"verb": "GetHealthStatus"})).unwrap();
        assert_eq!(health["control"]["method"], "GetHealthStatus");
        assert!(health["control"].get("native_tool").is_none());
    }

    #[test]
    fn catalog_response_rejects_playbook_unknown_fields_and_non_seed_verbs() {
        let sid = Uuid::new_v4();
        for bad in [
            json!({"playbook": "index"}),
            json!({"unknown_field": true}),
            json!({"fields": "everything"}),
            json!(["not-an-object"]),
        ] {
            let (code, _) = seed_authority_catalog_response(sid, &bad).unwrap_err();
            assert_eq!(code, AUTHORITY_CATALOG_INVALID_REQUEST, "{bad}");
        }

        // #9664: Manager, landing, and topology verbs remain strictly outside `SEED_VERBS`.
        for excluded in [
            "AgentPublishSource",
            "AgentEnqueueLandingSource",
            "AgentManagerWorkView",
            "AgentTopologyUpsert",
            "rsi_control_publish_source",
            "mcp__seed-agent__rsi_control_status",
            "mcp__rsi-agent__rsi_control_publish_source",
        ] {
            let (code, _) =
                seed_authority_catalog_response(sid, &json!({"verb": excluded})).unwrap_err();
            assert_eq!(code, AGENT_VERB_NOT_IN_SEED, "{excluded}");
        }

        for unknown in [
            "GetSession",
            "ListSessions",
            "NotARealVerb",
            "",
            // #9655: Hook-only boundary mail verbs are strictly excluded from catalog lookups.
            "ClaimBoundaryMail",
            "ConfirmBoundaryMail",
        ] {
            let (code, _) =
                seed_authority_catalog_response(sid, &json!({"verb": unknown})).unwrap_err();
            assert_eq!(code, AUTHORITY_CATALOG_UNKNOWN_VERB, "{unknown}");
        }
    }

    // #9639: Verify strict validation and `deny_unknown_fields` across all 5 S2 Issue verbs.
    #[test]
    fn s2_issue_verb_validators_accept_valid_and_reject_disallowed_fields() {
        let issue_id = Uuid::new_v4();
        let get = by_method("AgentGetIssue").unwrap();
        assert!(get.validate_params(&json!({"id": 7})).is_ok());
        assert!(get.validate_params(&json!({"id": issue_id})).is_ok());
        assert!(get.validate_params(&json!({"issue_id": issue_id})).is_ok());
        assert!(
            get.validate_params(&json!({"display_number": 7, "handoffs_before_sequence": 2}))
                .is_ok()
        );
        for bad in [
            json!({}),
            json!({"id": 0}),
            json!({"id": 7, "display_number": 7}),
            json!({"issue_id": issue_id, "display_number": 7}),
            json!({"id": 7, "handoffs_before_sequence": 0}),
            json!({"id": 7, "project_id": Uuid::new_v4()}),
            json!({"id": 7, "review_assignment_id": Uuid::new_v4()}),
        ] {
            assert_eq!(
                get.validate_params(&bad).unwrap_err().0,
                AGENT_ISSUE_INVALID_REQUEST,
                "{bad}"
            );
        }

        let list = by_method("AgentListIssues").unwrap();
        let cursor = format_seed_issue_list_cursor(5, issue_id);
        assert!(list.validate_params(&json!({})).is_ok());
        assert!(list.validate_params(&Value::Null).is_ok());
        assert!(list.validate_params(&json!({"status": "Open", "labels": ["s2"], "title_contains": "foo", "limit": 100, "cursor": cursor})).is_ok());
        for bad in [
            json!({"limit": 0}),
            json!({"limit": 101}),
            json!({"cursor": "bad-cursor"}),
            json!({"project_id": Uuid::new_v4()}),
            json!({"archive": "All"}),
            json!({"ready": true}),
        ] {
            assert_eq!(
                list.validate_params(&bad).unwrap_err().0,
                AGENT_ISSUE_INVALID_REQUEST,
                "{bad}"
            );
        }

        let create = by_method("AgentCreateIssue").unwrap();
        assert!(create.validate_params(&json!({"title": "Subtask", "body": "Details", "priority": 2, "labels": ["s2"], "idempotency_key": "k1"})).is_ok());
        for bad in [
            json!({"title": "   ", "idempotency_key": "k1"}),
            json!({"title": "ok", "idempotency_key": ""}),
            json!({"title": "ok", "priority": 0, "idempotency_key": "k1"}),
            json!({"title": "ok", "priority": 5, "idempotency_key": "k1"}),
            json!({"title": "ok", "idempotency_key": "k1", "project_id": Uuid::new_v4()}),
            json!({"title": "ok", "idempotency_key": "k1", "assignee": "operator"}),
            json!({"title": "ok", "idempotency_key": "k1", "harness": true}),
            json!({"title": "ok", "idempotency_key": "k1", "source_issue": 1}),
            json!({"title": "ok", "idempotency_key": "k1", "distinct_from": [1]}),
        ] {
            assert_eq!(
                create.validate_params(&bad).unwrap_err().0,
                AGENT_ISSUE_INVALID_REQUEST,
                "{bad}"
            );
        }

        let update = by_method("AgentUpdateIssue").unwrap();
        assert!(update.validate_params(&json!({"id": 1, "expected_row_version": 1, "idempotency_key": "u1", "handoff": "done", "include_issue": true})).is_ok());
        for bad in [
            json!({"id": 1, "expected_row_version": 1, "idempotency_key": "u1"}),
            json!({"id": 1, "expected_row_version": 0, "idempotency_key": "u1", "title": "x"}),
            json!({"id": 1, "expected_row_version": 1, "idempotency_key": "u1", "handoff": ""}),
            json!({"id": 1, "expected_row_version": 1, "idempotency_key": "u1", "title": "x", "project_id": Uuid::new_v4()}),
            json!({"id": 1, "expected_row_version": 1, "idempotency_key": "u1", "title": "x", "assignee": "operator"}),
            json!({"id": 1, "expected_row_version": 1, "idempotency_key": "u1", "body": "x", "replace_body": true}),
            json!({"id": 1, "expected_row_version": 1, "idempotency_key": "u1", "title": "x", "priority": 1}),
            json!({"id": 1, "expected_row_version": 1, "idempotency_key": "u1", "title": "x", "auto_dispatch": true}),
        ] {
            assert_eq!(
                update.validate_params(&bad).unwrap_err().0,
                AGENT_ISSUE_INVALID_REQUEST,
                "{bad}"
            );
        }

        let status = by_method("AgentUpdateIssueStatus").unwrap();
        assert!(status.validate_params(&json!({"id": 1, "status": "Closed", "expected_row_version": 1, "idempotency_key": "s1", "note": "resolved"})).is_ok());
        for bad in [
            json!({"id": 1, "status": "Closed", "expected_row_version": 0, "idempotency_key": "s1"}),
            json!({"id": 1, "status": "Closed", "expected_row_version": 1, "idempotency_key": "s1", "note": "   "}),
            json!({"id": 1, "status": "Closed", "expected_row_version": 1, "idempotency_key": "s1", "project_id": Uuid::new_v4()}),
        ] {
            assert_eq!(
                status.validate_params(&bad).unwrap_err().0,
                AGENT_ISSUE_INVALID_REQUEST,
                "{bad}"
            );
        }
    }

    // #9642: Verify strict validation, >=8-hex prefix rules, and dropped fields on
    // #9642: `AgentGetStatus` and `AgentReadSessionEvents`.
    #[test]
    fn s3_status_and_read_events_validators_enforce_narrowed_schemas() {
        let sid = Uuid::new_v4();
        let status = by_method("AgentGetStatus").unwrap();
        for ok in [
            Value::Null,
            json!({}),
            json!({"session_id": null, "fields": null}),
            json!({"session_id": sid, "fields": "summary"}),
            json!({"session_id": sid.to_string().to_uppercase(), "fields": "full"}),
            json!({"session_id": "01234567"}),
            json!({"session_id": "01234567-89ab"}),
            json!({"session_id": "0123456789abcdef0123456789abcdef"}),
        ] {
            assert_eq!(status.validate_params(&ok), Ok(()), "{ok}");
        }
        for bad in [
            json!({"session_id": ""}),
            json!({"session_id": "1234567"}),
            json!({"session_id": "--------"}),
            json!({"session_id": "1234567-"}),
            json!({"session_id": "12345678----"}),
            json!({"session_id": "1234-5678"}),
            json!({"session_id": "1234567g"}),
            json!({"session_id": "0123456789abcdef0123456789abcdef0"}),
            json!({"fields": "compact"}),
            json!({"caller_session_id": sid}),
            json!({"unknown": true}),
        ] {
            assert_eq!(
                status.validate_params(&bad).unwrap_err().0,
                AGENT_STATUS_INVALID_REQUEST,
                "{bad}"
            );
        }

        let events = by_method("AgentReadSessionEvents").unwrap();
        for ok in [
            json!({"session_id": sid}),
            json!({"session_id": "01234567", "after_sequence": 0, "limit": 1, "event_types": ["Message"], "max_bytes": 1024}),
            json!({"session_id": "01234567-89AB", "after_sequence": null, "limit": null, "event_types": null, "max_bytes": null}),
            json!({"session_id": sid, "event_types": []}),
            json!({"session_id": sid, "limit": 100, "max_bytes": 262_144, "event_types": ["Message","ToolUse","ToolResult","System","Thinking","Compressed","CompletionGate"]}),
        ] {
            assert_eq!(events.validate_params(&ok), Ok(()), "{ok}");
        }
        for bad in [
            json!({}),
            json!({"session_id": null}),
            json!({"session_id": "--------"}),
            json!({"session_id": "1234567"}),
            json!({"session_id": sid, "after_sequence": -1}),
            json!({"session_id": sid, "limit": 0}),
            json!({"session_id": sid, "limit": 101}),
            json!({"session_id": sid, "max_bytes": 1023}),
            json!({"session_id": sid, "max_bytes": 262_145}),
            json!({"session_id": sid, "event_types": ["Plan"]}),
            json!({"session_id": sid, "event_types": ["CanvasPublished"]}),
            json!({"session_id": sid, "event_types": ["Message","ToolUse","ToolResult","System","Thinking","Compressed","CompletionGate","Message","Message"]}),
            json!({"session_id": sid, "final_message_full": true}),
            json!({"session_id": sid, "full_fields": true}),
            json!({"session_id": sid, "caller_session_id": sid}),
        ] {
            assert_eq!(
                events.validate_params(&bad).unwrap_err().0,
                AGENT_READ_EVENTS_INVALID_REQUEST,
                "{bad}"
            );
        }
    }

    // #9646: Verify strict narrowed schemas, non-leaf kind refusal, and dropped fields
    // #9646: across `AgentSpawnChild`, `AgentContinueChild`, and `AgentHalt`.
    #[test]
    fn s6_child_lifecycle_validators_enforce_narrowed_schemas() {
        let sid = Uuid::new_v4();
        let issue_id = Uuid::new_v4();

        let spawn = by_method("AgentSpawnChild").unwrap();
        for ok in [
            json!({"query": "do work", "idempotency_key": "k1"}),
            json!({
                "query": "do work",
                "idempotency_key": "k2",
                "kind": null,
                "provider": null,
                "model": null,
                "effort": null,
                "issue": null
            }),
            json!({
                "query": "research task",
                "idempotency_key": "k3",
                "kind": "Research",
                "provider": "Codex",
                "model": "gpt-5.4",
                "effort": "high",
                "issue": 42
            }),
            json!({
                "query": "bug fix",
                "idempotency_key": "k4",
                "kind": "Bug",
                "provider": "Antigravity",
                "issue": issue_id
            }),
        ] {
            assert_eq!(spawn.validate_params(&ok), Ok(()), "{ok}");
        }
        for leaf in [
            "Standard",
            "TaskRabbit",
            "Bug",
            "Story",
            "Task",
            "Feature",
            "Refactor",
            "Research",
        ] {
            assert_eq!(
                spawn.validate_params(&json!({"query": "q", "idempotency_key": "k", "kind": leaf})),
                Ok(()),
                "{leaf}"
            );
        }
        for container in ["Group", "Epic"] {
            assert_eq!(
                spawn
                    .validate_params(
                        &json!({"query": "q", "idempotency_key": "k", "kind": container})
                    )
                    .unwrap_err()
                    .0,
                AGENT_SPAWN_NON_LEAF_KIND,
                "{container}"
            );
        }
        for bad in [
            json!(["ok", "k1"]),
            json!(["ok", "k1", null, null, null, null, null]),
            json!({}),
            json!({"query": "   ", "idempotency_key": "k1"}),
            json!({"query": "ok", "idempotency_key": ""}),
            json!({"query": "ok", "idempotency_key": "a\0b"}),
            json!({"query": "ok", "idempotency_key": "k1", "kind": "Unknown"}),
            json!({"query": "ok", "idempotency_key": "k1", "provider": "Harness"}),
            json!({"query": "ok", "idempotency_key": "k1", "provider": "Local"}),
            json!({"query": "ok", "idempotency_key": "k1", "model": "   "}),
            json!({"query": "ok", "idempotency_key": "k1", "effort": ""}),
            json!({"query": "ok", "idempotency_key": "k1", "issue": 0}),
            json!({"query": "ok", "idempotency_key": "k1", "agent_role": "worker"}),
            json!({"query": "ok", "idempotency_key": "k1", "topology_node": "n1"}),
            json!({"query": "ok", "idempotency_key": "k1", "iteration": 1}),
            json!({"query": "ok", "idempotency_key": "k1", "tags": ["a"]}),
            json!({"query": "ok", "idempotency_key": "k1", "required_mcp_connectors": []}),
            json!({"query": "ok", "idempotency_key": "k1", "parent_id": sid}),
            json!({"query": "ok", "idempotency_key": "k1", "working_dir": "/tmp"}),
            json!({"query": "ok", "idempotency_key": "k1", "project_id": sid}),
            json!({"query": "ok", "idempotency_key": "k1", "system_prompt": "hi"}),
            json!({"query": "ok", "idempotency_key": "k1", "sandbox": {"kind": "GitWorktree"}}),
            json!({"query": "ok", "idempotency_key": "k1", "title": "custom"}),
        ] {
            assert_eq!(
                spawn.validate_params(&bad).unwrap_err().0,
                AGENT_SPAWN_INVALID_REQUEST,
                "{bad}"
            );
        }

        let cont = by_method("AgentContinueChild").unwrap();
        for ok in [
            json!({"session_id": sid, "query": "next step"}),
            json!({"session_id": "01234567", "query": "next step"}),
            json!({"session_id": "01234567-89AB", "query": "next step"}),
        ] {
            assert_eq!(cont.validate_params(&ok), Ok(()), "{ok}");
        }
        for bad in [
            json!(["01234567", "next"]),
            json!({}),
            json!({"session_id": sid}),
            json!({"session_id": sid, "query": "   "}),
            json!({"session_id": "--------", "query": "next"}),
            json!({"session_id": "1234567", "query": "next"}),
            json!({"session_id": "1234-5678", "query": "next"}),
            json!({"session_id": sid, "query": "next", "idempotency_key": "k1"}),
            json!({"target_session_id": sid, "query": "next"}),
            json!({"session_id": sid, "query": "next", "expected_generation": 1}),
            json!({"session_id": sid, "query": "next", "expected_status": "Completed"}),
        ] {
            assert_eq!(
                cont.validate_params(&bad).unwrap_err().0,
                AGENT_CONTINUE_INVALID_REQUEST,
                "{bad}"
            );
        }

        let halt = by_method("AgentHalt").unwrap();
        for ok in [
            json!({"self_halt": true}),
            json!({"session_id": null, "self_halt": true}),
            json!({"session_id": sid}),
            json!({"session_id": sid, "self_halt": false}),
            json!({"session_id": sid, "self_halt": true}),
            json!({"session_id": "01234567"}),
            json!({"session_id": "01234567-89ab", "self_halt": null}),
        ] {
            assert_eq!(halt.validate_params(&ok), Ok(()), "{ok}");
        }
        for missing_target in [
            Value::Null,
            json!({}),
            json!({"session_id": null}),
            json!({"self_halt": false}),
            json!({"session_id": null, "self_halt": false}),
            json!({"session_id": null, "self_halt": null}),
        ] {
            assert_eq!(
                halt.validate_params(&missing_target).unwrap_err().0,
                AGENT_HALT_TARGET_REQUIRED,
                "{missing_target}"
            );
        }
        for bad in [
            json!([null, true]),
            json!(["01234567", false]),
            json!({"session_id": "--------"}),
            json!({"session_id": "1234567"}),
            json!({"session_id": "1234-5678"}),
            json!({"self_halt": true, "force": true}),
            json!({"session_id": sid, "reason": "stop"}),
        ] {
            assert_eq!(
                halt.validate_params(&bad).unwrap_err().0,
                AGENT_HALT_INVALID_REQUEST,
                "{bad}"
            );
        }
    }

    // #9649: Verify strict narrowed schemas, canonical UUID checks, dropped `project_id`,
    // #9649: and JSON array rejection across all 4 S2b Issue verbs.
    #[test]
    fn s2b_issue_dependency_events_and_archive_validators_enforce_narrowed_schemas() {
        let issue_a = Uuid::new_v4();
        let issue_b = Uuid::new_v4();
        let upper_a = issue_a.to_string().to_uppercase();
        let nil_uuid = Uuid::nil().to_string();

        let dep = by_method("AgentSetIssueDependency").unwrap();
        for ok in [
            json!({
                "issue_id": issue_a,
                "blocked_by_issue_id": issue_b,
                "action": "add",
                "idempotency_key": "dep-1"
            }),
            json!({
                "display_number": 2,
                "issue_id": null,
                "blocked_by_display_number": 1,
                "blocked_by_issue_id": null,
                "action": "remove",
                "idempotency_key": "dep-2"
            }),
            json!({
                "issue_id": issue_a,
                "blocked_by_display_number": 5,
                "action": "add",
                "idempotency_key": "dep-3"
            }),
        ] {
            assert_eq!(dep.validate_params(&ok), Ok(()), "{ok}");
        }
        for bad in [
            Value::Null,
            json!([]),
            json!([issue_a, null, issue_b, null, "add", "dep-1"]),
            json!("not-an-object"),
            json!({}),
            json!({"issue_id": issue_a, "display_number": 1, "blocked_by_display_number": 2, "action": "add", "idempotency_key": "k"}),
            json!({"display_number": 1, "blocked_by_issue_id": issue_b, "blocked_by_display_number": 2, "action": "add", "idempotency_key": "k"}),
            json!({"display_number": 0, "blocked_by_display_number": 2, "action": "add", "idempotency_key": "k"}),
            json!({"display_number": 1, "blocked_by_display_number": 0, "action": "add", "idempotency_key": "k"}),
            json!({"issue_id": upper_a, "blocked_by_display_number": 2, "action": "add", "idempotency_key": "k"}),
            json!({"issue_id": nil_uuid, "blocked_by_display_number": 2, "action": "add", "idempotency_key": "k"}),
            json!({"display_number": 1, "blocked_by_issue_id": nil_uuid, "action": "add", "idempotency_key": "k"}),
            json!({"display_number": 1, "blocked_by_display_number": 2, "action": "replace", "idempotency_key": "k"}),
            // #9649: Reject serde enum object encodings for `action` (string-only invariant).
            json!({"display_number": 1, "blocked_by_display_number": 2, "action": {"add": null}, "idempotency_key": "k"}),
            json!({"display_number": 1, "blocked_by_display_number": 2, "action": {"remove": null}, "idempotency_key": "k"}),
            json!({"display_number": 1, "blocked_by_display_number": 2, "action": "add", "idempotency_key": ""}),
            json!({"display_number": 1, "blocked_by_display_number": 2, "action": "add", "idempotency_key": "a\0b"}),
            json!({"display_number": 1, "blocked_by_display_number": 2, "action": "add", "idempotency_key": "k", "project_id": issue_a}),
            json!({"id": 1, "blocked_by_display_number": 2, "action": "add", "idempotency_key": "k"}),
        ] {
            assert_eq!(
                dep.validate_params(&bad).unwrap_err().0,
                AGENT_ISSUE_INVALID_REQUEST,
                "{bad}"
            );
        }
        // #9649: Invalid `action` returns a fixed constant diagnostic without reflecting caller input.
        let (bad_action_code, bad_action_msg) = dep
            .validate_params(&json!({
                "display_number": 1,
                "blocked_by_display_number": 2,
                "action": "sentinel-secret-action-value",
                "idempotency_key": "k"
            }))
            .unwrap_err();
        assert_eq!(bad_action_code, AGENT_ISSUE_INVALID_REQUEST);
        assert_eq!(bad_action_msg, "action must be \"add\" or \"remove\"");
        assert!(!bad_action_msg.contains("sentinel-secret-action-value"));

        let events = by_method("AgentListIssueEvents").unwrap();
        for ok in [
            json!({"issue_id": issue_a}),
            json!({"display_number": 1}),
            json!({"issue_id": issue_a, "display_number": null, "after_sequence": null, "limit": null}),
            json!({"display_number": 3, "after_sequence": 0, "limit": 1}),
            json!({"display_number": 3, "after_sequence": 10, "limit": 256}),
        ] {
            assert_eq!(events.validate_params(&ok), Ok(()), "{ok}");
        }
        for bad in [
            Value::Null,
            json!([]),
            json!([issue_a, null, 0, 64]),
            json!({}),
            json!({"issue_id": issue_a, "display_number": 1}),
            json!({"display_number": 0}),
            json!({"issue_id": upper_a}),
            json!({"issue_id": nil_uuid}),
            json!({"display_number": 1, "after_sequence": -1}),
            json!({"display_number": 1, "limit": 0}),
            json!({"display_number": 1, "limit": 257}),
            json!({"display_number": 1, "project_id": issue_a}),
            json!({"id": 1}),
        ] {
            assert_eq!(
                events.validate_params(&bad).unwrap_err().0,
                AGENT_ISSUE_INVALID_REQUEST,
                "{bad}"
            );
        }

        for method in ["AgentArchiveIssue", "AgentRestoreIssue"] {
            let verb = by_method(method).unwrap();
            for ok in [
                json!({"issue_id": issue_a, "expected_row_version": 1, "idempotency_key": "k1"}),
                json!({"display_number": 4, "issue_id": null, "expected_row_version": 3, "idempotency_key": "k2"}),
            ] {
                assert_eq!(verb.validate_params(&ok), Ok(()), "{method}: {ok}");
            }
            for bad in [
                Value::Null,
                json!([]),
                json!([issue_a, null, 1, "k1"]),
                json!({}),
                json!({"issue_id": issue_a, "display_number": 1, "expected_row_version": 1, "idempotency_key": "k1"}),
                json!({"display_number": 0, "expected_row_version": 1, "idempotency_key": "k1"}),
                json!({"issue_id": upper_a, "expected_row_version": 1, "idempotency_key": "k1"}),
                json!({"issue_id": nil_uuid, "expected_row_version": 1, "idempotency_key": "k1"}),
                json!({"display_number": 1, "expected_row_version": 0, "idempotency_key": "k1"}),
                json!({"display_number": 1, "expected_row_version": 1, "idempotency_key": "   "}),
                json!({"display_number": 1, "expected_row_version": 1, "idempotency_key": "a\0b"}),
                json!({"display_number": 1, "expected_row_version": 1, "idempotency_key": "k1", "project_id": issue_a}),
                json!({"id": 1, "expected_row_version": 1, "idempotency_key": "k1"}),
            ] {
                assert_eq!(
                    verb.validate_params(&bad).unwrap_err().0,
                    AGENT_ISSUE_INVALID_REQUEST,
                    "{method}: {bad}"
                );
            }
        }
    }

    // #9652: Verify strict narrowed schemas, non-object array rejection, prefix validation,
    // #9652: and dropped legacy fields on S6b `AgentSendMessage` and `AgentArchiveChild`.
    #[test]
    fn s6b_send_message_and_archive_child_validators_enforce_narrowed_schemas() {
        let sid = Uuid::new_v4();
        let max_msg = "m".repeat(SEED_AGENT_MESSAGE_MAX_BYTES);
        let over_msg = "m".repeat(SEED_AGENT_MESSAGE_MAX_BYTES + 1);
        let max_key = "k".repeat(MAX_IDEMPOTENCY_KEY_BYTES);
        let over_key = "k".repeat(MAX_IDEMPOTENCY_KEY_BYTES + 1);

        let send = by_method("AgentSendMessage").unwrap();
        for ok in [
            json!({"session_id": sid, "message": "hello child", "idempotency_key": "m1"}),
            json!({"session_id": "01234567", "message": "hello prefix", "idempotency_key": "m2"}),
            json!({"session_id": "01234567-89AB", "message": max_msg, "idempotency_key": max_key}),
        ] {
            assert_eq!(send.validate_params(&ok), Ok(()), "{ok}");
        }
        for bad in [
            Value::Null,
            json!([]),
            json!(["01234567", "hello", "m1"]),
            json!("not-an-object"),
            json!({}),
            json!({"session_id": sid, "message": "hello"}),
            json!({"session_id": sid, "idempotency_key": "m1"}),
            json!({"message": "hello", "idempotency_key": "m1"}),
            json!({"session_id": "--------", "message": "hello", "idempotency_key": "m1"}),
            json!({"session_id": "1234567", "message": "hello", "idempotency_key": "m1"}),
            json!({"session_id": "1234-5678", "message": "hello", "idempotency_key": "m1"}),
            json!({"session_id": sid, "message": "   ", "idempotency_key": "m1"}),
            json!({"session_id": sid, "message": "", "idempotency_key": "m1"}),
            json!({"session_id": sid, "message": "hi\0there", "idempotency_key": "m1"}),
            json!({"session_id": sid, "message": over_msg, "idempotency_key": "m1"}),
            json!({"session_id": sid, "message": "hello", "idempotency_key": "   "}),
            json!({"session_id": sid, "message": "hello", "idempotency_key": ""}),
            json!({"session_id": sid, "message": "hello", "idempotency_key": "a\0b"}),
            json!({"session_id": sid, "message": "hello", "idempotency_key": over_key}),
            json!({"target_session_id": sid, "message": "hello", "idempotency_key": "m1"}),
            json!({"session_id": sid, "message": "hello", "idempotency_key": "m1", "expires_at": "2027-01-01T00:00:00Z"}),
            json!({"session_id": sid, "message": "hello", "idempotency_key": "m1", "caller_session_id": sid}),
        ] {
            assert_eq!(
                send.validate_params(&bad).unwrap_err().0,
                AGENT_SEND_INVALID_REQUEST,
                "{bad}"
            );
        }

        let archive = by_method("AgentArchiveChild").unwrap();
        for ok in [
            json!({"session_id": sid, "idempotency_key": "a1"}),
            json!({"session_id": "01234567", "idempotency_key": "a2"}),
            json!({"session_id": "01234567-89ab", "idempotency_key": "k".repeat(MAX_IDEMPOTENCY_KEY_BYTES)}),
        ] {
            assert_eq!(archive.validate_params(&ok), Ok(()), "{ok}");
        }
        for bad in [
            Value::Null,
            json!([]),
            json!(["01234567", "a1"]),
            json!("not-an-object"),
            json!({}),
            json!({"session_id": sid}),
            json!({"idempotency_key": "a1"}),
            json!({"session_id": "--------", "idempotency_key": "a1"}),
            json!({"session_id": "1234567", "idempotency_key": "a1"}),
            json!({"session_id": "1234-5678", "idempotency_key": "a1"}),
            json!({"session_id": sid, "idempotency_key": "   "}),
            json!({"session_id": sid, "idempotency_key": ""}),
            json!({"session_id": sid, "idempotency_key": "a\0b"}),
            json!({"session_id": sid, "idempotency_key": "k".repeat(MAX_IDEMPOTENCY_KEY_BYTES + 1)}),
            json!({"target_session_id": sid, "idempotency_key": "a1"}),
            json!({"session_id": sid, "idempotency_key": "a1", "expected_status": "Completed"}),
            json!({"session_id": sid, "idempotency_key": "a1", "force": true}),
        ] {
            assert_eq!(
                archive.validate_params(&bad).unwrap_err().0,
                AGENT_ARCHIVE_INVALID_REQUEST,
                "{bad}"
            );
        }

        // #9652: Verify Round-2 32 KiB `maxLength` and bearer-safe non-echoing parse diagnostics.
        assert_eq!(
            send.parameters()["properties"]["message"]["maxLength"],
            SEED_AGENT_MESSAGE_MAX_BYTES
        );
        assert_eq!(SEED_AGENT_MESSAGE_MAX_BYTES, 32_768);
        let sentinel = "deadbeef0123456789abcdef0123456789abcdef0123456789abcdef01234567";
        let (send_code, send_err) = send
            .validate_params(&json!({
                "session_id": sid,
                "message": "hello",
                "idempotency_key": "m1",
                sentinel: true,
            }))
            .unwrap_err();
        assert_eq!(send_code, AGENT_SEND_INVALID_REQUEST);
        assert!(
            !send_err.contains(sentinel),
            "AgentSendMessage parse error must not echo unknown field name: {send_err}"
        );
        let (arch_code, arch_err) = archive
            .validate_params(&json!({
                "session_id": sid,
                "idempotency_key": "a1",
                sentinel: true,
            }))
            .unwrap_err();
        assert_eq!(arch_code, AGENT_ARCHIVE_INVALID_REQUEST);
        assert!(
            !arch_err.contains(sentinel),
            "AgentArchiveChild parse error must not echo unknown field name: {arch_err}"
        );
    }

    // #9655: Verify strict narrowed schemas, array rejection, <=16 UUID bound, NUL/length bounds,
    // #9655: and bearer-safe non-echoing parse diagnostics for S6c `ClaimBoundaryMail` and `ConfirmBoundaryMail`.
    #[test]
    fn s6c_boundary_mail_hook_validators_enforce_narrowed_schemas() {
        let msg_id = Uuid::new_v4();
        let sentinel = "deadbeef0123456789abcdef0123456789abcdef0123456789abcdef01234567";

        let claim = by_method("ClaimBoundaryMail").unwrap();
        assert_eq!(claim.kind, SeedVerbKind::Hook);
        assert_eq!(claim.tool_name, None);
        for ok in [Value::Null, json!({})] {
            assert_eq!(claim.validate_params(&ok), Ok(()), "{ok}");
        }
        for bad in [
            json!([]),
            json!("string"),
            json!(123),
            json!({"session_id": msg_id}),
            json!({sentinel: true}),
        ] {
            let (code, msg) = claim.validate_params(&bad).unwrap_err();
            assert_eq!(code, BOUNDARY_MAIL_INVALID_REQUEST, "{bad}");
            assert!(!msg.contains(sentinel), "must not echo sentinel: {msg}");
        }

        let confirm = by_method("ConfirmBoundaryMail").unwrap();
        assert_eq!(confirm.kind, SeedVerbKind::Hook);
        assert_eq!(confirm.tool_name, None);
        let max_ids: Vec<Uuid> = (0..BOUNDARY_MAIL_MAX_CONFIRM_IDS)
            .map(|_| Uuid::new_v4())
            .collect();
        let over_ids: Vec<Uuid> = (0..=BOUNDARY_MAIL_MAX_CONFIRM_IDS)
            .map(|_| Uuid::new_v4())
            .collect();
        let max_psid = "p".repeat(BOUNDARY_MAIL_MAX_PROVIDER_SESSION_ID_BYTES);
        let over_psid = "p".repeat(BOUNDARY_MAIL_MAX_PROVIDER_SESSION_ID_BYTES + 1);
        let max_tpath = "t".repeat(BOUNDARY_MAIL_MAX_TRANSCRIPT_PATH_BYTES);
        let over_tpath = "t".repeat(BOUNDARY_MAIL_MAX_TRANSCRIPT_PATH_BYTES + 1);

        for ok in [
            json!({"message_ids": []}),
            json!({"message_ids": [msg_id]}),
            json!({"message_ids": max_ids}),
            json!({"message_ids": [msg_id], "provider_session_id": null, "transcript_path": null}),
            json!({"message_ids": [msg_id], "provider_session_id": max_psid, "transcript_path": max_tpath}),
        ] {
            assert_eq!(confirm.validate_params(&ok), Ok(()), "{ok}");
        }
        for bad in [
            Value::Null,
            json!([]),
            json!([[msg_id], null, null]),
            json!("not-an-object"),
            json!({}),
            json!({"message_ids": ["not-a-uuid"]}),
            json!({"message_ids": over_ids}),
            json!({"message_ids": [msg_id], "provider_session_id": "bad\0id"}),
            json!({"message_ids": [msg_id], "provider_session_id": over_psid}),
            json!({"message_ids": [msg_id], "transcript_path": "/tmp/a\0b.jsonl"}),
            json!({"message_ids": [msg_id], "transcript_path": over_tpath}),
            json!({"message_ids": [msg_id], "session_id": msg_id}),
            json!({"message_ids": [msg_id], sentinel: true}),
        ] {
            let (code, msg) = confirm.validate_params(&bad).unwrap_err();
            assert_eq!(code, BOUNDARY_MAIL_INVALID_REQUEST, "{bad}");
            assert!(!msg.contains(sentinel), "must not echo sentinel: {msg}");
        }
    }

    // #9661: Verify strict narrowed schemas, non-object/array rejection, time window bounds,
    // #9661: reserved name prefix blocking, canonical UUID checks, and non-echoing unknown-field
    // #9661: rejection across S4b `AgentScheduleWake`, `AgentListWakes`, and `AgentCancelWake`.
    #[test]
    fn s4b_wake_validators_enforce_narrowed_schemas_and_non_echoing_errors() {
        let now = Utc::now();
        let sid = Uuid::new_v4();
        let job_id = Uuid::new_v4();
        let sentinel = "deadbeef0123456789abcdef0123456789abcdef0123456789abcdef01234567";
        let max_msg = "w".repeat(SEED_WAKE_MESSAGE_MAX_BYTES);
        let over_msg = "w".repeat(SEED_WAKE_MESSAGE_MAX_BYTES + 1);
        let max_name = "n".repeat(SEED_WAKE_NAME_MAX_BYTES);
        let over_name = "n".repeat(SEED_WAKE_NAME_MAX_BYTES + 1);
        let at_past_ok = (now - Duration::seconds(3)).to_rfc3339();
        let at_past_bad = (now - Duration::seconds(6)).to_rfc3339();
        let at_future_ok = (now + Duration::seconds(60)).to_rfc3339();
        let at_future_bad =
            (now + Duration::seconds(SEED_WAKE_MAX_IN_SECONDS as i64 + 10)).to_rfc3339();

        let sched = by_method("AgentScheduleWake").unwrap();
        assert_eq!(sched.tool_name, Some("rsi_control_schedule_wake"));
        for ok in [
            json!({"in_seconds": 1, "message": "wake me"}),
            json!({"mode": null, "in_seconds": 86_400, "name": max_name, "message": max_msg}),
            json!({"mode": "resume", "at": at_future_ok, "message": "wake at"}),
            json!({"mode": "resume", "at": at_past_ok, "message": "clamp to now"}),
            json!({"mode": "on_terminal", "watch_session_id": sid, "message": "child done"}),
            json!({"mode": "on_terminal", "watch_session_id": "01234567", "name": "watch-c1", "message": "child done"}),
        ] {
            assert_eq!(
                parse_schedule_wake_request_at(&ok, now).map(|_| ()),
                Ok(()),
                "{ok}"
            );
        }
        // #9661: Verify `at <= now` within 5s tolerance clamps cleanly to `now`.
        let clamped = parse_schedule_wake_request_at(
            &json!({"mode": "resume", "at": at_past_ok, "message": "clamp"}),
            now,
        )
        .unwrap();
        assert_eq!(clamped.schedule, SeedWakeSchedule::ResumeAt(now));

        for bad in [
            Value::Null,
            json!([]),
            json!(["resume", 10, null, null, null, "hi"]),
            json!("string"),
            json!({}),
            json!({"message": "missing timing"}),
            json!({"in_seconds": 0, "message": "zero"}),
            json!({"in_seconds": 86_401, "message": "too far"}),
            json!({"in_seconds": -1, "message": "negative"}),
            json!({"in_seconds": 10, "at": at_future_ok, "message": "both timing"}),
            json!({"at": at_past_bad, "message": "too old"}),
            json!({"at": at_future_bad, "message": "too far"}),
            json!({"at": "not-rfc3339", "message": "bad ts"}),
            json!({"mode": "resume", "in_seconds": 10, "watch_session_id": sid, "message": "forbidden watch"}),
            json!({"mode": "on_terminal", "message": "missing watch"}),
            json!({"mode": "on_terminal", "watch_session_id": sid, "in_seconds": 10, "message": "forbidden in_seconds"}),
            json!({"mode": "on_terminal", "watch_session_id": sid, "at": at_future_ok, "message": "forbidden at"}),
            json!({"mode": "on_terminal", "watch_session_id": "--------", "message": "bad prefix"}),
            json!({"mode": "when", "in_seconds": 10, "message": "when with in_seconds rejected"}),
            json!({"mode": "when", "message": "when missing predicate"}),
            json!({"mode": "when", "when": {}, "message": "empty when"}),
            json!({"mode": "when", "when": {"jobs_terminal": []}, "message": "empty jobs"}),
            json!({"mode": "when", "when": {"jobs_terminal": [job_id, job_id]}, "message": "dup jobs"}),
            json!({"mode": "when", "when": {"jobs_terminal": [Uuid::nil()]}, "message": "nil job"}),
            json!({"mode": "when", "when": {"shas_on_rolling": ["a".repeat(40)]}, "message": "non-jobs predicate"}),
            json!({"mode": "when", "when": {"jobs_terminal": [job_id], sentinel: true}, "message": "unknown when key"}),
            json!({"mode": "when", "when": {"jobs_terminal": [job_id]}, "timeout_seconds": 0, "message": "zero timeout"}),
            json!({"mode": "when", "when": {"jobs_terminal": [job_id]}, "timeout_seconds": 86_401, "message": "over timeout"}),
            json!({"mode": "fresh", "in_seconds": 10, "message": "fresh rejected"}),
            json!({"in_seconds": 10, "message": ""}),
            json!({"in_seconds": 10, "message": "   "}),
            json!({"in_seconds": 10, "message": "bad\0msg"}),
            json!({"in_seconds": 10, "message": over_msg}),
            json!({"in_seconds": 10, "name": "", "message": "ok"}),
            json!({"in_seconds": 10, "name": "   ", "message": "ok"}),
            json!({"in_seconds": 10, "name": "bad\nname", "message": "ok"}),
            json!({"in_seconds": 10, "name": "bad\0name", "message": "ok"}),
            json!({"in_seconds": 10, "name": over_name, "message": "ok"}),
            json!({"in_seconds": 10, "name": "background-process-1", "message": "ok"}),
            json!({"in_seconds": 10, "name": "BACKGROUND-PROCESS-1", "message": "ok"}),
            json!({"in_seconds": 10, "name": " background-process-1", "message": "ok"}),
            json!({"in_seconds": 10, "message": "ok", "idempotency_key": "k1"}),
            json!({"in_seconds": 10, "message": "ok", "every_seconds": 60}),
            json!({"in_seconds": 10, "message": "ok", "fresh": true}),
            json!({"in_seconds": 10, "message": "ok", "program_guard": true}),
            json!({"in_seconds": 10, "message": "ok", "when": {"jobs_terminal": []}}),
            json!({"in_seconds": 10, "message": "ok", "timeout_seconds": 60}),
            json!({"in_seconds": 10, "message": "ok", sentinel: true}),
        ] {
            let (code, msg) = parse_schedule_wake_request_at(&bad, now).unwrap_err();
            assert_eq!(code, AGENT_WAKE_INVALID_REQUEST, "{bad}");
            assert!(!msg.contains(sentinel), "must not echo sentinel: {msg}");
        }

        let list = by_method("AgentListWakes").unwrap();
        assert_eq!(list.tool_name, Some("rsi_control_list_wakes"));
        for ok in [
            Value::Null,
            json!({}),
            json!({"session_id": null, "include_disabled": null, "limit": null}),
            json!({"session_id": sid, "include_disabled": true, "limit": 1}),
            json!({"session_id": "01234567", "include_disabled": false, "limit": 100}),
        ] {
            assert_eq!(list.validate_params(&ok), Ok(()), "{ok}");
        }
        for bad in [
            json!([]),
            json!([sid, false, 50]),
            json!("str"),
            json!({"session_id": "--------"}),
            json!({"session_id": "1234567"}),
            json!({"limit": 0}),
            json!({"limit": 101}),
            json!({"include_disabled": "yes"}),
            json!({sentinel: true}),
        ] {
            let (code, msg) = list.validate_params(&bad).unwrap_err();
            assert_eq!(code, AGENT_WAKE_INVALID_REQUEST, "{bad}");
            assert!(!msg.contains(sentinel), "must not echo sentinel: {msg}");
        }

        let cancel = by_method("AgentCancelWake").unwrap();
        assert_eq!(cancel.tool_name, Some("rsi_control_cancel_wake"));
        for ok in [
            json!({"job_id": job_id}),
            json!({"job_id": job_id, "name": null}),
            json!({"name": "my-wake"}),
            json!({"job_id": null, "name": "my-wake"}),
        ] {
            assert_eq!(cancel.validate_params(&ok), Ok(()), "{ok}");
        }
        for bad in [
            Value::Null,
            json!([]),
            json!([job_id, null]),
            json!({}),
            json!({"job_id": null, "name": null}),
            json!({"job_id": job_id, "name": "both"}),
            json!({"job_id": job_id.to_string().to_uppercase()}),
            json!({"job_id": Uuid::nil()}),
            json!({"job_id": "not-a-uuid"}),
            json!({"name": ""}),
            json!({"name": "   "}),
            json!({"name": "bad\x07ctrl"}),
            json!({"name": "background-process-abc"}),
            json!({"name": "Background-Process-abc"}),
            json!({"name": "my-wake", "idempotency_key": "k1"}),
            json!({"name": "my-wake", sentinel: true}),
        ] {
            let (code, msg) = cancel.validate_params(&bad).unwrap_err();
            assert_eq!(code, AGENT_WAKE_INVALID_REQUEST, "{bad}");
            assert!(!msg.contains(sentinel), "must not echo sentinel: {msg}");
        }
    }

    // #9664: Verify strict narrowed schemas, flag-smuggling refusals, non-echoing unknown-key
    // #9664: diagnostics, and `AgentScheduleWake` `mode: "when"` `jobs_terminal` bounds for S4a.
    #[test]
    fn s4a_job_validators_and_when_jobs_terminal_enforce_narrowed_schemas() {
        let now = Utc::now();
        let j1 = Uuid::new_v4();
        let j2 = Uuid::new_v4();
        let sentinel = "deadbeef0123456789abcdef0123456789abcdef0123456789abcdef01234567";

        // #9664: Valid `AgentScheduleWake` `mode: "when"` with 1..=16 unique canonical UUIDs.
        let max_jobs: Vec<Uuid> = (0..SEED_WAKE_MAX_JOBS_TERMINAL)
            .map(|_| Uuid::new_v4())
            .collect();
        let over_jobs: Vec<Uuid> = (0..=SEED_WAKE_MAX_JOBS_TERMINAL)
            .map(|_| Uuid::new_v4())
            .collect();
        for ok in [
            json!({"mode": "when", "when": {"jobs_terminal": [j1]}, "message": "done"}),
            json!({"mode": "when", "when": {"jobs_terminal": max_jobs}, "timeout_seconds": 60, "name": "batch-1", "message": "batch done"}),
            json!({"mode": "when", "when": {"jobs_terminal": [j1, j2]}, "timeout_seconds": 86_400, "message": "max timeout"}),
        ] {
            assert!(
                parse_schedule_wake_request_at(&ok, now).is_ok(),
                "expected valid when wake: {ok}"
            );
        }
        let (code, msg) = parse_schedule_wake_request_at(
            &json!({"mode": "when", "when": {"jobs_terminal": over_jobs}, "message": "over"}),
            now,
        )
        .unwrap_err();
        assert_eq!(code, AGENT_WAKE_INVALID_REQUEST);
        assert!(!msg.contains(sentinel));

        let submit = by_method("AgentSubmitJob").unwrap();
        assert_eq!(submit.tool_name, Some("rsi_control_submit_job"));
        for ok in [
            json!({"kind": "build", "idempotency_key": "k1"}),
            json!({"kind": "build", "idempotency_key": "k2", "params": {"command": "check", "workspace": true, "all_targets": true}}),
            json!({"kind": "build", "idempotency_key": "k3", "name": "clippy", "wake": "none", "timeout_seconds": 1_800, "source_session_id": "01234567", "params": {"command": "clippy", "package": "seedd", "bins": ["seedd"], "lib": true, "release": true}}),
            json!({"kind": "test", "idempotency_key": "k4", "wake": "on_finish", "timeout_seconds": 1, "params": {"package": "rsi-common", "test": "rpc_cli", "filters": ["seed_mode"], "test_threads": 4}}),
            json!({"kind": "test", "idempotency_key": "k5", "params": {"workspace": true, "no_run": true, "bins": ["seed-rpc", "seed-agent-mcp"]}}),
        ] {
            assert_eq!(submit.validate_params(&ok), Ok(()), "{ok}");
        }
        for bad in [
            Value::Null,
            json!([]),
            json!(["build", "k1"]),
            json!({}),
            json!({"kind": "landing", "idempotency_key": "k1"}),
            json!({"kind": "cloud_gate", "idempotency_key": "k1"}),
            json!({"kind": "build", "idempotency_key": ""}),
            json!({"kind": "build", "idempotency_key": "   "}),
            json!({"kind": "build", "idempotency_key": "bad\x07key"}),
            json!({"kind": "build", "idempotency_key": "k1", "name": "bad\nname"}),
            json!({"kind": "build", "idempotency_key": "k1", "name": "n".repeat(81)}),
            json!({"kind": "build", "idempotency_key": "k1", "wake": "owner"}),
            json!({"kind": "build", "idempotency_key": "k1", "timeout_seconds": 0}),
            json!({"kind": "build", "idempotency_key": "k1", "timeout_seconds": 1_801}),
            json!({"kind": "build", "idempotency_key": "k1", "params": "sh -c id"}),
            json!({"kind": "build", "idempotency_key": "k1", "params": ["check"]}),
            json!({"kind": "build", "idempotency_key": "k1", "params": {"command": "run"}}),
            json!({"kind": "build", "idempotency_key": "k1", "params": {"features": ["e2e-seed"]}}),
            json!({"kind": "build", "idempotency_key": "k1", "params": {"-p": "seedd"}}),
            json!({"kind": "build", "idempotency_key": "k1", "params": {"package": "-p"}}),
            json!({"kind": "build", "idempotency_key": "k1", "params": {"package": "../escape"}}),
            json!({"kind": "build", "idempotency_key": "k1", "params": {"package": "seedd", "workspace": true}}),
            json!({"kind": "build", "idempotency_key": "k1", "params": {"bins": ["seedd", "seedd"]}}),
            json!({"kind": "build", "idempotency_key": "k1", "params": {"bins": ["-evil"]}}),
            json!({"kind": "test", "idempotency_key": "k1", "params": {"filters": ["--nocapture"]}}),
            json!({"kind": "test", "idempotency_key": "k1", "params": {"filters": ["  --ignored"]}}),
            json!({"kind": "test", "idempotency_key": "k1", "params": {"test_threads": 0}}),
            json!({"kind": "test", "idempotency_key": "k1", "params": {"test_threads": 17}}),
            json!({"kind": "test", "idempotency_key": "k1", "params": {"features": ["default"]}}),
            json!({"kind": "build", "idempotency_key": "k1", sentinel: true}),
            json!({"kind": "build", "idempotency_key": "k1", "params": {sentinel: true}}),
        ] {
            let (code, msg) = submit.validate_params(&bad).unwrap_err();
            assert_eq!(code, AGENT_JOB_INVALID_REQUEST, "{bad}");
            assert!(!msg.contains(sentinel), "must not echo sentinel: {msg}");
        }

        let get = by_method("AgentGetJob").unwrap();
        assert_eq!(get.tool_name, Some("rsi_control_get_job"));
        for ok in [
            json!({"job_id": j1}),
            json!({"job_id": j1, "log_tail_bytes": 0}),
            json!({"job_id": j1, "log_tail_bytes": 65_536}),
        ] {
            assert_eq!(get.validate_params(&ok), Ok(()), "{ok}");
        }
        for bad in [
            Value::Null,
            json!([]),
            json!({}),
            json!({"job_id": Uuid::nil()}),
            json!({"job_id": j1.to_string().to_uppercase()}),
            json!({"job_id": j1, "log_tail_bytes": 65_537}),
            json!({"job_id": j1, sentinel: true}),
        ] {
            let (code, msg) = get.validate_params(&bad).unwrap_err();
            assert_eq!(code, AGENT_JOB_INVALID_REQUEST, "{bad}");
            assert!(!msg.contains(sentinel), "must not echo sentinel: {msg}");
        }

        let list = by_method("AgentListJobs").unwrap();
        assert_eq!(list.tool_name, Some("rsi_control_list_jobs"));
        for ok in [
            Value::Null,
            json!({}),
            json!({"session_id": "01234567", "state": "running", "limit": 1}),
            json!({"state": "lost", "limit": 100}),
        ] {
            assert_eq!(list.validate_params(&ok), Ok(()), "{ok}");
        }
        for bad in [
            json!([]),
            json!({"session_id": "--------"}),
            json!({"state": "queued"}),
            json!({"limit": 0}),
            json!({"limit": 101}),
            json!({sentinel: true}),
        ] {
            let (code, msg) = list.validate_params(&bad).unwrap_err();
            assert_eq!(code, AGENT_JOB_INVALID_REQUEST, "{bad}");
            assert!(!msg.contains(sentinel), "must not echo sentinel: {msg}");
        }

        let cancel_job = by_method("AgentCancelJob").unwrap();
        assert_eq!(cancel_job.tool_name, Some("rsi_control_cancel_job"));
        assert_eq!(cancel_job.validate_params(&json!({"job_id": j1})), Ok(()));
        for bad in [
            Value::Null,
            json!([]),
            json!({}),
            json!({"job_id": Uuid::nil()}),
            json!({"job_id": j1.to_string().to_uppercase()}),
            json!({"job_id": j1, sentinel: true}),
        ] {
            let (code, msg) = cancel_job.validate_params(&bad).unwrap_err();
            assert_eq!(code, AGENT_JOB_INVALID_REQUEST, "{bad}");
            assert!(!msg.contains(sentinel), "must not echo sentinel: {msg}");
        }
    }
}
