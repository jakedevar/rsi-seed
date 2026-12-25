//! #8739: a permission prompt a headless Claude session cannot show a person.
//! #8739: the CLI hands it to the MCP tool named by `--permission-prompt-tool`;
//! #8739: RSI raises it to the operator and never answers in the operator's place.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

pub const PERMISSION_TOOL: &str = "rsi_hook_ask";
pub const PERMISSION_PROMPT_FLAG: &str = "--permission-prompt-tool";
pub const RESOLVE_METHOD: &str = "ResolveHookAsk";
pub const LIST_METHOD: &str = "ListHookAsks";
pub const ANSWER_METHOD: &str = "AnswerHookAsk";
pub const OPERATOR_METHODS: [&str; 2] = [LIST_METHOD, ANSWER_METHOD];
pub const UNANSWERABLE_CODE: &str = "hook_ask_unanswerable_headless";
pub const DENIED_CODE: &str = "hook_ask_denied_by_operator";
pub const ALLOWED_CODE: &str = "hook_ask_allowed_once";
pub const OPERATOR_ONLY: &str = "hook_ask_operator_only";
pub const NOT_FOUND: &str = "hook_ask_not_found";
pub const NOT_PENDING: &str = "hook_ask_not_pending";
pub const INVALID_REQUEST: &str = "hook_ask_invalid_request";
pub const BOOK_KEY: &str = "hook_asks.book";
pub const BOOK_VERSION: u32 = 1;
pub const MAX_OPEN_PER_SESSION: usize = 8;
pub const MAX_OPEN_TOTAL: usize = 64;
pub const MAX_TODO_SESSIONS: usize = 8;
pub const TODO_SCOPE: &str = "hook_asks";
const MAX_HOW_PART_BYTES: usize = 256;
pub const GATEWAY_PRINT_ARG: &str = "--print-listed-tools";
pub const MAX_RECORDS: usize = 256;
pub const MAX_PREVIEW_BYTES: usize = 2048;
pub const MAX_TEXT_BYTES: usize = 512;

/// Example: `mcp__rsi-agent__rsi_hook_ask`
#[must_use]
pub fn claude_permission_tool(server: &str) -> String {
    format!("mcp__{server}__{PERMISSION_TOOL}")
}

#[must_use]
pub fn permission_tool_entry() -> Value {
    json!({
        "name": PERMISSION_TOOL,
        "description": "Claude Code calls this tool itself when a permission prompt cannot be shown in a headless session. Do not call it: a call answers nothing and approves nothing.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "tool_name": {"type": "string"},
                "input": {"type": "object"},
                "tool_use_id": {"type": "string"},
            },
            "required": ["tool_name", "input"],
        },
    })
}

fn canonical(value: &Value, out: &mut String) {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (i, key) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&Value::String(key.clone()).to_string());
                out.push(':');
                canonical(&map[key], out);
            }
            out.push('}');
        }
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                canonical(item, out);
            }
            out.push(']');
        }
        other => out.push_str(&other.to_string()),
    }
}

#[must_use]
pub fn canonical_input(input: &Value) -> String {
    let mut out = String::new();
    canonical(input, &mut out);
    out
}

/// #8739: one digest names one exact call, so an allow covers that call only.
#[must_use]
pub fn call_sha256(tool_name: &str, input: &Value) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(tool_name.as_bytes());
    hasher.update([0]);
    hasher.update(canonical_input(input).as_bytes());
    hex::encode(hasher.finalize())
}

#[must_use]
pub fn call_path(input: &Value) -> Option<String> {
    ["file_path", "notebook_path", "path"]
        .into_iter()
        .find_map(|key| input.get(key).and_then(Value::as_str))
        .map(|path| clip(path, MAX_TEXT_BYTES))
}

fn clip(text: &str, max: usize) -> String {
    let text: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let text = text.as_str();
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max.saturating_sub('…'.len_utf8());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

pub const HOOK_EVENTS_FLAG: &str = "--include-hook-events";
pub const GATEWAY_ARG: &str = "--hook-ask-tool";
const HOOK_LIFECYCLE_SUBTYPES: [&str; 3] = ["hook_started", "hook_progress", "hook_response"];
const HOOK_EVENTS_PRINTED_WITHOUT_THE_FLAG: [&str; 2] = ["SessionStart", "Setup"];

/// #8739: what `--include-hook-events` adds to the stream: no transcript row, and maybe an asking hook's reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookStreamEvent {
    Lifecycle,
    Ask {
        tool_name: String,
        message: Option<String>,
    },
}

/// Format: `{"type":"system","subtype":"hook_response","hook_event":"PreToolUse","hook_name":"PreToolUse:Write","output":"{..}"}`
#[must_use]
pub fn hook_stream_event(event_type: &str, data: &Value) -> Option<HookStreamEvent> {
    let subtype = data.get("subtype").and_then(Value::as_str)?;
    let hook_event = data.get("hook_event").and_then(Value::as_str)?;
    if event_type != "system"
        || !HOOK_LIFECYCLE_SUBTYPES.contains(&subtype)
        || HOOK_EVENTS_PRINTED_WITHOUT_THE_FLAG.contains(&hook_event)
    {
        return None;
    }
    let ask = || {
        if subtype != "hook_response" || hook_event != "PreToolUse" {
            return None;
        }
        let tool_name = data
            .get("hook_name")
            .and_then(Value::as_str)?
            .strip_prefix("PreToolUse:")
            .filter(|tool| !tool.is_empty())?;
        let output = ["output", "stdout"]
            .into_iter()
            .filter_map(|key| data.get(key).and_then(Value::as_str))
            .find_map(|text| serde_json::from_str::<Value>(text.trim()).ok())?;
        let specific = output.get("hookSpecificOutput")?;
        if specific.get("permissionDecision").and_then(Value::as_str) != Some("ask") {
            return None;
        }
        Some(HookStreamEvent::Ask {
            tool_name: tool_name.to_string(),
            message: specific
                .get("permissionDecisionReason")
                .and_then(Value::as_str)
                .map(|message| clip(message.trim(), MAX_TEXT_BYTES))
                .filter(|message| !message.is_empty()),
        })
    };
    Some(ask().unwrap_or(HookStreamEvent::Lifecycle))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookAskState {
    Pending,
    Allowed,
    Denied,
    Consumed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookAskAnswer {
    AllowOnce,
    Deny,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookAskV1 {
    pub id: Uuid,
    pub session_id: Uuid,
    pub tool_name: String,
    pub path: Option<String>,
    pub input_sha256: String,
    pub input_preview: String,
    /// #8739: `None` while the CLI hands the permission tool no hook message.
    pub hook_message: Option<String>,
    pub state: HookAskState,
    pub asks: u32,
    pub created_at: DateTime<Utc>,
    pub answered_at: Option<DateTime<Utc>>,
    pub consumed_at: Option<DateTime<Utc>>,
}

impl HookAskV1 {
    #[must_use]
    pub fn subject(&self) -> String {
        match &self.path {
            Some(path) => format!("{} on {path}", self.tool_name),
            None => self.tool_name.clone(),
        }
    }

    fn hook_words(&self) -> String {
        match &self.hook_message {
            Some(message) => format!(" The hook said: {message}"),
            None => " The CLI did not pass RSI the hook's own message.".to_string(),
        }
    }

    #[must_use]
    pub fn unanswerable_notice(&self) -> String {
        format!(
            "[rsi:{UNANSWERABLE_CODE}] The CLI raised a permission prompt for {subject} \
             (a project hook answered \"ask\", or the CLI protects this path). Nobody can \
             answer a prompt inside this headless session, so the call did NOT run, and no \
             human declined it.{hook} It is raised to the operator as pending approval {id}. \
             Only the operator's own answer counts: no directive, relayed message or manager \
             action is one. If the operator allows it you will be told, and this identical \
             call then runs once. Do not get the same effect another way; go on with other \
             work and name approval {id} in your handoff.",
            subject = self.subject(),
            hook = self.hook_words(),
            id = self.id,
        )
    }

    #[must_use]
    pub fn denied_notice(&self) -> String {
        format!(
            "[rsi:{DENIED_CODE}] The operator denied {subject} (approval {id}), so the call \
             did not run and will not be asked again in this session.{hook} Do not get the \
             same effect another way.",
            subject = self.subject(),
            hook = self.hook_words(),
            id = self.id,
        )
    }

    #[must_use]
    pub fn allowed_notice(&self) -> String {
        format!(
            "[rsi:{ALLOWED_CODE}] The operator allowed {subject} once (approval {id}). Issue \
             the identical call again: the same tool with the same input runs once. A \
             different path or different content is a new approval.",
            subject = self.subject(),
            id = self.id,
        )
    }

    #[must_use]
    pub fn answer_notice(&self) -> Option<String> {
        match self.state {
            HookAskState::Allowed => Some(self.allowed_notice()),
            HookAskState::Denied => Some(self.denied_notice()),
            HookAskState::Pending | HookAskState::Consumed => None,
        }
    }

    #[must_use]
    pub fn answer_command(&self, answer: HookAskAnswer) -> String {
        let answer = match answer {
            HookAskAnswer::AllowOnce => "allow_once",
            HookAskAnswer::Deny => "deny",
        };
        format!(
            r#"seed-rpc {ANSWER_METHOD} --params '{{"id":"{}","answer":"{answer}"}}'"#,
            self.id
        )
    }

    #[must_use]
    pub fn mail_key(&self) -> String {
        format!("hook-ask:{}", self.id)
    }
}

/// #8739: the one operator to-do item that stands for all of a session's pending asks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionPendingAsks {
    pub session_id: Uuid,
    pub count: usize,
    pub oldest: HookAskV1,
}

impl SessionPendingAsks {
    #[must_use]
    pub fn todo_key(&self) -> String {
        format!("hook-asks:{}:{}", self.session_id, self.oldest.id)
    }

    #[must_use]
    pub fn list_command(&self) -> String {
        format!(
            r#"seed-rpc {LIST_METHOD} --params '{{"session_id":"{}"}}'"#,
            self.session_id
        )
    }

    fn counted(&self) -> String {
        match self.count {
            1 => "1 permission prompt".to_string(),
            count => format!("{count} permission prompts"),
        }
    }

    #[must_use]
    pub fn todo_title(&self, session_name: &str) -> String {
        clip(
            &format!(
                "Session {session_name} waits for your answer to {} (oldest: {})",
                self.counted(),
                self.oldest.subject()
            ),
            MAX_TEXT_BYTES,
        )
    }

    #[must_use]
    pub fn todo_how(&self) -> String {
        let message = self
            .oldest
            .hook_message
            .as_deref()
            .map(|message| clip(message, MAX_HOW_PART_BYTES))
            .unwrap_or_else(|| "not passed to RSI by the CLI".to_string());
        format!(
            "{counted} of headless session {session} could not be shown to anyone. See each \
             one: {list}. Oldest: {tool} on {path}. Hook message: {message}. Input sha256: \
             {digest}. Allow that exact call once: {allow}. Deny it: {deny}",
            counted = self.counted(),
            session = self.session_id,
            list = self.list_command(),
            tool = clip(&self.oldest.tool_name, MAX_HOW_PART_BYTES),
            path = self
                .oldest
                .path
                .as_deref()
                .map_or_else(|| "none".to_string(), |path| clip(path, MAX_HOW_PART_BYTES)),
            digest = self.oldest.input_sha256,
            allow = self.oldest.answer_command(HookAskAnswer::AllowOnce),
            deny = self.oldest.answer_command(HookAskAnswer::Deny),
        )
    }
}

/// #8739: which bound refused a new ask, so the session is told the true one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnraisedReason {
    SessionLimit,
    TotalLimit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookAskVerdict {
    Allow(HookAskV1),
    Unanswerable { ask: HookAskV1, raised: bool },
    Denied(HookAskV1),
    Unraised(UnraisedReason),
}

impl HookAskVerdict {
    #[must_use]
    pub fn response(&self, tool_name: &str, input: &Value) -> ResolveHookAskResponse {
        match self {
            Self::Allow(_) => ResolveHookAskResponse {
                behavior: HookAskBehavior::Allow,
                message: None,
            },
            Self::Unanswerable { ask, .. } => {
                ResolveHookAskResponse::deny(ask.unanswerable_notice())
            }
            Self::Denied(ask) => ResolveHookAskResponse::deny(ask.denied_notice()),
            Self::Unraised(reason) => ResolveHookAskResponse::deny(unraised_notice(
                tool_name,
                call_path(input).as_deref(),
                &match reason {
                    UnraisedReason::SessionLimit => format!(
                        "this session already holds {MAX_OPEN_PER_SESSION} unanswered approvals"
                    ),
                    UnraisedReason::TotalLimit => format!(
                        "{MAX_OPEN_TOTAL} approvals of all sessions already wait for the operator"
                    ),
                },
            )),
        }
    }
}

#[must_use]
pub fn unraised_notice(tool_name: &str, path: Option<&str>, why: &str) -> String {
    let subject = match path {
        Some(path) => format!("{tool_name} on {path}"),
        None => tool_name.to_string(),
    };
    format!(
        "[rsi:{UNANSWERABLE_CODE}] The CLI raised a permission prompt for {subject}. Nobody can \
         answer a prompt inside this headless session, so the call did NOT run, and no human \
         declined it. It could not be raised to the operator ({why}). Do not get the same \
         effect another way; go on with other work and say in your handoff that {subject} \
         needs the operator's approval."
    )
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolveHookAskParams {
    pub tool_name: String,
    pub input: Value,
    #[serde(default)]
    pub tool_use_id: Option<String>,
}

impl ResolveHookAskParams {
    /// #8739: a direct caller of the verb is held to the shape the gateway checks.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        !self.tool_name.is_empty()
            && self.tool_name.len() <= MAX_TEXT_BYTES
            && self.input.is_object()
    }

    #[must_use]
    pub fn from_tool_arguments(arguments: &Value) -> Option<Self> {
        let tool_name = arguments.get("tool_name")?.as_str()?;
        let input = arguments.get("input")?;
        if tool_name.is_empty() || tool_name.len() > MAX_TEXT_BYTES || !input.is_object() {
            return None;
        }
        Some(Self {
            tool_name: tool_name.to_string(),
            input: input.clone(),
            tool_use_id: arguments
                .get("tool_use_id")
                .and_then(Value::as_str)
                .map(str::to_string),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookAskBehavior {
    Allow,
    Deny,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolveHookAskResponse {
    pub behavior: HookAskBehavior,
    #[serde(default)]
    pub message: Option<String>,
}

impl ResolveHookAskResponse {
    #[must_use]
    pub fn deny(message: String) -> Self {
        Self {
            behavior: HookAskBehavior::Deny,
            message: Some(message),
        }
    }

    /// Format: `{"behavior":"allow","updatedInput":{..}}` or `{"behavior":"deny","message":".."}`
    #[must_use]
    pub fn permission_tool_text(&self, input: &Value) -> String {
        match self.behavior {
            HookAskBehavior::Allow => json!({"behavior": "allow", "updatedInput": input}),
            HookAskBehavior::Deny => json!({
                "behavior": "deny",
                "message": self.message.clone().unwrap_or_default(),
            }),
        }
        .to_string()
    }
}

/// #8739: any failure between the CLI and the daemon denies; nothing here allows.
#[must_use]
pub fn permission_tool_reply(
    arguments: &Value,
    resolve: impl FnOnce(&ResolveHookAskParams) -> Option<Value>,
) -> String {
    let Some(params) = ResolveHookAskParams::from_tool_arguments(arguments) else {
        return ResolveHookAskResponse::deny(unraised_notice(
            arguments
                .get("tool_name")
                .and_then(Value::as_str)
                .unwrap_or("this tool"),
            None,
            "the CLI's permission request was malformed",
        ))
        .permission_tool_text(&Value::Null);
    };
    let response = resolve(&params)
        .and_then(|value| serde_json::from_value::<ResolveHookAskResponse>(value).ok())
        .filter(|response| {
            response.behavior == HookAskBehavior::Allow
                || response.message.as_deref().is_some_and(|m| !m.is_empty())
        })
        .unwrap_or_else(|| {
            ResolveHookAskResponse::deny(unraised_notice(
                &params.tool_name,
                call_path(&params.input).as_deref(),
                "the daemon did not answer",
            ))
        });
    response.permission_tool_text(&params.input)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AnswerHookAskRequestV1 {
    pub id: Uuid,
    pub answer: HookAskAnswer,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct ListHookAsksRequestV1 {
    #[serde(default)]
    pub session_id: Option<Uuid>,
    #[serde(default)]
    pub include_answered: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListHookAsksResultV1 {
    pub asks: Vec<HookAskV1>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookAskBook {
    pub version: u32,
    #[serde(default)]
    pub asks: Vec<HookAskV1>,
}

impl Default for HookAskBook {
    fn default() -> Self {
        Self {
            version: BOOK_VERSION,
            asks: Vec::new(),
        }
    }
}

impl HookAskBook {
    /// # Errors
    /// The stored document is not a version 1 book.
    pub fn parse(raw: Option<&str>) -> Result<Self, String> {
        let Some(raw) = raw else {
            return Ok(Self::default());
        };
        let book: Self = serde_json::from_str(raw).map_err(|error| error.to_string())?;
        if book.version != BOOK_VERSION {
            return Err(format!("unknown hook ask book version {}", book.version));
        }
        Ok(book)
    }

    fn make_room(&mut self) -> bool {
        while self.asks.len() >= MAX_RECORDS {
            let Some(oldest_settled) = self
                .asks
                .iter()
                .position(|ask| matches!(ask.state, HookAskState::Consumed | HookAskState::Denied))
            else {
                return false;
            };
            self.asks.remove(oldest_settled);
        }
        true
    }

    fn open(ask: &HookAskV1) -> bool {
        matches!(ask.state, HookAskState::Pending | HookAskState::Allowed)
    }

    /// #8739: an ended session can neither retry nor be told, so every record of it goes.
    pub fn retire_sessions(&mut self, ended: impl Fn(Uuid) -> bool) -> usize {
        let before = self.asks.len();
        let mut verdicts: std::collections::HashMap<Uuid, bool> = std::collections::HashMap::new();
        self.asks.retain(|ask| {
            !*verdicts
                .entry(ask.session_id)
                .or_insert_with(|| ended(ask.session_id))
        });
        before - self.asks.len()
    }

    /// #8739: sessions with pending asks, the one that has waited longest first.
    #[must_use]
    pub fn pending_by_session(&self) -> Vec<SessionPendingAsks> {
        let mut sessions: Vec<SessionPendingAsks> = Vec::new();
        for ask in self
            .asks
            .iter()
            .filter(|ask| ask.state == HookAskState::Pending)
        {
            match sessions
                .iter_mut()
                .find(|entry| entry.session_id == ask.session_id)
            {
                Some(entry) => {
                    entry.count += 1;
                    if ask.created_at < entry.oldest.created_at {
                        entry.oldest = ask.clone();
                    }
                }
                None => sessions.push(SessionPendingAsks {
                    session_id: ask.session_id,
                    count: 1,
                    oldest: ask.clone(),
                }),
            }
        }
        sessions.sort_by_key(|entry| (entry.oldest.created_at, entry.oldest.id));
        sessions
    }

    pub fn resolve(
        &mut self,
        session_id: Uuid,
        tool_name: &str,
        input: &Value,
        new_id: Uuid,
        now: DateTime<Utc>,
    ) -> HookAskVerdict {
        self.resolve_with_reason(session_id, tool_name, input, new_id, now, None)
    }

    /// #8739: whether this call would be a new pending approval, so its hook's reason is worth a short wait.
    #[must_use]
    pub fn would_raise(&self, session_id: Uuid, tool_name: &str, input: &Value) -> bool {
        let digest = call_sha256(tool_name, input);
        !self
            .asks
            .iter()
            .any(|ask| ask.session_id == session_id && ask.input_sha256 == digest)
            || self
                .asks
                .iter()
                .filter(|ask| ask.session_id == session_id && ask.input_sha256 == digest)
                .all(|ask| ask.state == HookAskState::Consumed)
    }

    /// #8739: an allow is spent by the one identical call; a pending ask is never doubled.
    pub fn resolve_with_reason(
        &mut self,
        session_id: Uuid,
        tool_name: &str,
        input: &Value,
        new_id: Uuid,
        now: DateTime<Utc>,
        hook_message: Option<&str>,
    ) -> HookAskVerdict {
        let hook_message = hook_message
            .map(|message| clip(message.trim(), MAX_TEXT_BYTES))
            .filter(|message| !message.is_empty());
        let digest = call_sha256(tool_name, input);
        let same_call =
            |ask: &HookAskV1| ask.session_id == session_id && ask.input_sha256 == digest;
        if let Some(ask) = self
            .asks
            .iter_mut()
            .find(|ask| same_call(ask) && ask.state == HookAskState::Allowed)
        {
            ask.state = HookAskState::Consumed;
            ask.consumed_at = Some(now);
            return HookAskVerdict::Allow(ask.clone());
        }
        if let Some(ask) = self
            .asks
            .iter_mut()
            .find(|ask| same_call(ask) && ask.state == HookAskState::Pending)
        {
            ask.asks = ask.asks.saturating_add(1);
            if ask.hook_message.is_none() {
                ask.hook_message = hook_message;
            }
            return HookAskVerdict::Unanswerable {
                ask: ask.clone(),
                raised: false,
            };
        }
        if let Some(ask) = self
            .asks
            .iter()
            .rev()
            .find(|ask| same_call(ask) && ask.state == HookAskState::Denied)
        {
            return HookAskVerdict::Denied(ask.clone());
        }
        let open_of_session = self
            .asks
            .iter()
            .filter(|ask| ask.session_id == session_id && Self::open(ask))
            .count();
        if open_of_session >= MAX_OPEN_PER_SESSION {
            return HookAskVerdict::Unraised(UnraisedReason::SessionLimit);
        }
        let open_total = self.asks.iter().filter(|ask| Self::open(ask)).count();
        if open_total >= MAX_OPEN_TOTAL || !self.make_room() {
            return HookAskVerdict::Unraised(UnraisedReason::TotalLimit);
        }
        let ask = HookAskV1 {
            id: new_id,
            session_id,
            tool_name: clip(tool_name, MAX_TEXT_BYTES),
            path: call_path(input),
            input_sha256: digest,
            input_preview: clip(&canonical_input(input), MAX_PREVIEW_BYTES),
            hook_message,
            state: HookAskState::Pending,
            asks: 1,
            created_at: now,
            answered_at: None,
            consumed_at: None,
        };
        self.asks.push(ask.clone());
        HookAskVerdict::Unanswerable { ask, raised: true }
    }

    /// # Errors
    /// [`NOT_FOUND`], or [`NOT_PENDING`] for an ask answered differently before.
    pub fn answer(
        &mut self,
        id: Uuid,
        answer: HookAskAnswer,
        now: DateTime<Utc>,
    ) -> Result<(HookAskV1, bool), &'static str> {
        let ask = self
            .asks
            .iter_mut()
            .find(|ask| ask.id == id)
            .ok_or(NOT_FOUND)?;
        let wanted = match answer {
            HookAskAnswer::AllowOnce => HookAskState::Allowed,
            HookAskAnswer::Deny => HookAskState::Denied,
        };
        if ask.state == wanted {
            return Ok((ask.clone(), false));
        }
        if ask.state != HookAskState::Pending {
            return Err(NOT_PENDING);
        }
        ask.state = wanted;
        ask.answered_at = Some(now);
        Ok((ask.clone(), true))
    }

    #[must_use]
    pub fn list(&self, request: &ListHookAsksRequestV1) -> Vec<HookAskV1> {
        self.asks
            .iter()
            .filter(|ask| {
                request
                    .session_id
                    .is_none_or(|session| ask.session_id == session)
            })
            .filter(|ask| request.include_answered || ask.state == HookAskState::Pending)
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(second: u32) -> DateTime<Utc> {
        format!("2026-01-02T03:04:{second:02}Z").parse().unwrap()
    }

    fn id(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    fn rsi_common_plain(command: &str) -> bool {
        crate::operator_todos::validate_commands(&[command.to_string()]).is_ok()
    }

    fn write(path: &str, content: &str) -> Value {
        json!({"file_path": path, "content": content})
    }

    #[test]
    fn the_first_ask_raises_one_pending_approval_and_a_repeat_adds_none() {
        let mut book = HookAskBook::default();
        let session = id(1);
        let input = write("/repo/guarded.txt", "hi");
        let HookAskVerdict::Unanswerable { ask, raised } =
            book.resolve(session, "Write", &input, id(10), at(1))
        else {
            panic!("a first ask is unanswerable");
        };
        assert!(raised);
        assert_eq!(ask.id, id(10));
        assert_eq!(ask.session_id, session);
        assert_eq!(ask.tool_name, "Write");
        assert_eq!(ask.path.as_deref(), Some("/repo/guarded.txt"));
        assert_eq!(ask.state, HookAskState::Pending);
        let notice = ask.unanswerable_notice();
        assert!(notice.starts_with("[rsi:hook_ask_unanswerable_headless] "));
        assert!(notice.contains("Write on /repo/guarded.txt"), "{notice}");
        assert!(notice.contains(&id(10).to_string()), "{notice}");
        let response = HookAskVerdict::Unanswerable { ask, raised }.response("Write", &input);
        assert_eq!(response.behavior, HookAskBehavior::Deny);
        let HookAskVerdict::Unanswerable { ask, raised } =
            book.resolve(session, "Write", &input, id(11), at(2))
        else {
            panic!("a repeated ask stays unanswerable");
        };
        assert!(!raised);
        assert_eq!((ask.id, ask.asks), (id(10), 2));
        assert_eq!(book.list(&ListHookAsksRequestV1::default()).len(), 1);
    }

    #[test]
    fn allow_once_lets_the_identical_call_through_once_and_nothing_else() {
        let mut book = HookAskBook::default();
        let session = id(1);
        let input = write("/repo/guarded.txt", "hi");
        book.resolve(session, "Write", &input, id(10), at(1));
        let (allowed, changed) = book
            .answer(id(10), HookAskAnswer::AllowOnce, at(2))
            .unwrap();
        assert!(changed);
        assert_eq!(allowed.state, HookAskState::Allowed);
        assert!(
            allowed
                .allowed_notice()
                .starts_with("[rsi:hook_ask_allowed_once] ")
        );

        for (tool, other, new_id) in [
            ("Write", write("/repo/other.txt", "hi"), id(11)),
            ("Write", write("/repo/guarded.txt", "hi!"), id(12)),
            ("Edit", input.clone(), id(13)),
        ] {
            let verdict = book.resolve(session, tool, &other, new_id, at(3));
            assert!(
                matches!(verdict, HookAskVerdict::Unanswerable { raised: true, .. }),
                "{tool} {other} must ask again"
            );
        }
        assert!(matches!(
            book.resolve(id(2), "Write", &input, id(14), at(3)),
            HookAskVerdict::Unanswerable { raised: true, .. }
        ));

        let reordered = json!({"content": "hi", "file_path": "/repo/guarded.txt"});
        let verdict = book.resolve(session, "Write", &reordered, id(15), at(4));
        let HookAskVerdict::Allow(spent) = &verdict else {
            panic!("the identical call is allowed: {verdict:?}");
        };
        assert_eq!((spent.id, spent.state), (id(10), HookAskState::Consumed));
        assert_eq!(
            verdict
                .response("Write", &reordered)
                .permission_tool_text(&reordered),
            json!({"behavior": "allow", "updatedInput": reordered}).to_string()
        );
        let again = book.resolve(session, "Write", &input, id(16), at(5));
        let HookAskVerdict::Unanswerable { ask, raised: true } = again else {
            panic!("the allow is spent, so the same call asks again");
        };
        assert_eq!(ask.id, id(16));
    }

    #[test]
    fn deny_returns_the_typed_denial_with_the_hook_message_and_never_asks_again() {
        let mut book = HookAskBook::default();
        let session = id(1);
        let input = write("/repo/guarded.txt", "hi");
        book.resolve(session, "Write", &input, id(10), at(1));
        book.asks[0].hook_message = Some("guarded.txt needs a reviewer".into());
        let (denied, changed) = book.answer(id(10), HookAskAnswer::Deny, at(2)).unwrap();
        assert!(changed);
        let verdict = book.resolve(session, "Write", &input, id(11), at(3));
        assert_eq!(verdict, HookAskVerdict::Denied(denied));
        let response = verdict.response("Write", &input);
        assert_eq!(response.behavior, HookAskBehavior::Deny);
        let message = response.message.unwrap();
        assert!(message.starts_with("[rsi:hook_ask_denied_by_operator] "));
        assert!(message.contains("The hook said: guarded.txt needs a reviewer"));
        assert_eq!(book.asks.len(), 1);
        assert_eq!(
            book.answer(id(10), HookAskAnswer::AllowOnce, at(4)),
            Err(NOT_PENDING)
        );
        assert_eq!(
            book.answer(id(99), HookAskAnswer::Deny, at(4)),
            Err(NOT_FOUND)
        );
        let (_, changed) = book.answer(id(10), HookAskAnswer::Deny, at(5)).unwrap();
        assert!(!changed);
    }

    #[test]
    fn a_notice_without_a_hook_message_says_the_cli_passed_none() {
        let mut book = HookAskBook::default();
        let HookAskVerdict::Unanswerable { ask, .. } = book.resolve(
            id(1),
            "Bash",
            &json!({"command": "make deploy"}),
            id(10),
            at(1),
        ) else {
            panic!("unanswerable");
        };
        assert_eq!(ask.path, None);
        assert_eq!(ask.subject(), "Bash");
        assert!(
            ask.unanswerable_notice()
                .contains("The CLI did not pass RSI the hook's own message.")
        );
        assert!(
            book.pending_by_session()[0]
                .todo_how()
                .contains("Hook message: not passed to RSI by the CLI.")
        );
        assert_eq!(
            ask.answer_command(HookAskAnswer::AllowOnce),
            format!(
                "seed-rpc AnswerHookAsk --params '{{\"id\":\"{}\",\"answer\":\"allow_once\"}}'",
                id(10)
            )
        );
        let request: AnswerHookAskRequestV1 = serde_json::from_str(
            ask.answer_command(HookAskAnswer::Deny)
                .split('\'')
                .nth(1)
                .unwrap(),
        )
        .unwrap();
        assert_eq!((request.id, request.answer), (id(10), HookAskAnswer::Deny));
        assert!(
            rsi_common_plain(&ask.answer_command(HookAskAnswer::AllowOnce)),
            "the operator to-do runner refuses a command that is not plain"
        );
    }

    fn hook_response(hook_event: &str, tool: &str, output: Value) -> Value {
        json!({
            "subtype": "hook_response",
            "hook_event": hook_event,
            "hook_name": format!("{hook_event}:{tool}"),
            "output": output.to_string(),
            "stdout": output.to_string(),
            "exit_code": 0,
            "outcome": "success",
        })
    }

    fn decision(decision: &str, reason: Option<&str>) -> Value {
        let mut specific = json!({"hookEventName": "PreToolUse", "permissionDecision": decision});
        if let Some(reason) = reason {
            specific["permissionDecisionReason"] = json!(reason);
        }
        json!({"hookSpecificOutput": specific})
    }

    #[test]
    fn only_an_asking_pre_tool_use_hook_yields_a_reason_and_hook_events_are_not_rows() {
        let ask = hook_response(
            "PreToolUse",
            "Write",
            decision("ask", Some(" guarded.txt needs a reviewer ")),
        );
        assert_eq!(
            hook_stream_event("system", &ask),
            Some(HookStreamEvent::Ask {
                tool_name: "Write".into(),
                message: Some("guarded.txt needs a reviewer".into()),
            })
        );
        assert_eq!(
            hook_stream_event(
                "system",
                &hook_response("PreToolUse", "Write", decision("ask", None))
            ),
            Some(HookStreamEvent::Ask {
                tool_name: "Write".into(),
                message: None,
            })
        );
        for lifecycle in [
            hook_response("PreToolUse", "Write", decision("deny", Some("no"))),
            hook_response("PreToolUse", "Write", decision("allow", None)),
            hook_response("PostToolUse", "Write", decision("ask", Some("late"))),
            json!({"subtype": "hook_started", "hook_event": "PreToolUse", "hook_name": "PreToolUse:Write"}),
            json!({"subtype": "hook_response", "hook_event": "PreToolUse", "hook_name": "PreToolUse:Write", "output": "not json"}),
        ] {
            assert_eq!(
                hook_stream_event("system", &lifecycle),
                Some(HookStreamEvent::Lifecycle),
                "{lifecycle}"
            );
        }
        for kept in [
            hook_response("SessionStart", "startup", json!({})),
            json!({"subtype": "init", "session_id": "abc"}),
            json!({"subtype": "api_retry"}),
        ] {
            assert_eq!(hook_stream_event("system", &kept), None, "{kept}");
        }
        assert_eq!(hook_stream_event("assistant", &ask), None);
    }

    #[test]
    fn a_reason_reaches_a_new_ask_and_a_pending_one_that_lacks_it() {
        let mut book = HookAskBook::default();
        let session = id(1);
        let input = write("/repo/guarded.txt", "hi");
        assert!(book.would_raise(session, "Write", &input));
        let HookAskVerdict::Unanswerable { ask, .. } =
            book.resolve_with_reason(session, "Write", &input, id(10), at(1), Some("first"))
        else {
            panic!("unanswerable");
        };
        assert_eq!(ask.hook_message.as_deref(), Some("first"));
        assert!(ask.unanswerable_notice().contains("The hook said: first"));
        assert!(
            book.pending_by_session()[0]
                .todo_how()
                .contains("Hook message: first.")
        );
        assert!(!book.would_raise(session, "Write", &input));
        book.resolve_with_reason(session, "Write", &input, id(11), at(2), Some("second"));
        assert_eq!(book.asks[0].hook_message.as_deref(), Some("first"));

        let late = write("/repo/late.txt", "hi");
        book.resolve(session, "Write", &late, id(12), at(3));
        assert_eq!(book.asks[1].hook_message, None);
        book.resolve_with_reason(
            session,
            "Write",
            &late,
            id(13),
            at(4),
            Some(" late reason "),
        );
        assert_eq!(book.asks[1].hook_message.as_deref(), Some("late reason"));

        book.answer(id(10), HookAskAnswer::AllowOnce, at(5))
            .unwrap();
        assert!(!book.would_raise(session, "Write", &input));
        book.resolve(session, "Write", &input, id(14), at(6));
        assert!(
            book.would_raise(session, "Write", &input),
            "a spent allow asks again"
        );
    }

    #[test]
    fn a_session_at_its_limit_and_a_full_book_are_each_told_the_true_bound() {
        let mut book = HookAskBook::default();
        let mut next = 100_u128;
        let mut fill = |book: &mut HookAskBook, session: Uuid| {
            for n in 0..MAX_OPEN_PER_SESSION {
                next += 1;
                let input = write(&format!("/repo/{n}.txt"), "x");
                book.resolve(session, "Write", &input, id(next), at(1));
            }
        };
        fill(&mut book, id(1));
        let input = write("/repo/one-more.txt", "x");
        let verdict = book.resolve(id(1), "Write", &input, id(999), at(2));
        assert_eq!(
            verdict,
            HookAskVerdict::Unraised(UnraisedReason::SessionLimit)
        );
        let message = verdict.response("Write", &input).message.unwrap();
        assert!(message.starts_with("[rsi:hook_ask_unanswerable_headless] "));
        assert!(message.contains("this session already holds 8 unanswered approvals"));
        assert_eq!(book.asks.len(), MAX_OPEN_PER_SESSION);

        for session in 2..=(MAX_OPEN_TOTAL / MAX_OPEN_PER_SESSION) as u128 {
            fill(&mut book, id(session));
        }
        assert_eq!(book.asks.len(), MAX_OPEN_TOTAL);
        let fresh = id(7000);
        let verdict = book.resolve(fresh, "Write", &input, id(9000), at(3));
        assert_eq!(
            verdict,
            HookAskVerdict::Unraised(UnraisedReason::TotalLimit)
        );
        let message = verdict.response("Write", &input).message.unwrap();
        assert!(message.contains("64 approvals of all sessions already wait for the operator"));
        assert!(!message.contains("this session already holds"), "{message}");

        let waiting = book.asks[0].id;
        book.answer(waiting, HookAskAnswer::AllowOnce, at(4))
            .unwrap();
        assert_eq!(
            book.resolve(fresh, "Write", &input, id(9000), at(5)),
            HookAskVerdict::Unraised(UnraisedReason::TotalLimit),
            "an allow that has not been used still holds its place"
        );
        let other = book.asks[1].id;
        book.answer(other, HookAskAnswer::Deny, at(6)).unwrap();
        assert!(matches!(
            book.resolve(fresh, "Write", &input, id(9000), at(7)),
            HookAskVerdict::Unanswerable { raised: true, .. }
        ));
    }

    #[test]
    fn a_full_book_drops_settled_asks_and_never_an_open_one() {
        let mut book = HookAskBook::default();
        book.resolve(id(1), "Write", &write("/repo/kept.txt", "x"), id(1), at(1));
        for n in 2..=MAX_RECORDS as u128 {
            let input = write(&format!("/repo/{n}.txt"), "x");
            book.resolve(id(1000 + n), "Write", &input, id(n), at(1));
            book.answer(id(n), HookAskAnswer::Deny, at(2)).unwrap();
        }
        assert_eq!(book.asks.len(), MAX_RECORDS);
        let input = write("/repo/extra.txt", "x");
        assert!(matches!(
            book.resolve(id(5000), "Write", &input, id(9000), at(3)),
            HookAskVerdict::Unanswerable { raised: true, .. }
        ));
        assert_eq!(book.asks.len(), MAX_RECORDS);
        assert!(book.asks.iter().any(|ask| ask.id == id(1)));
        assert!(book.asks.iter().all(|ask| ask.id != id(2)));
    }

    #[test]
    fn an_ended_sessions_asks_are_retired_and_the_rest_are_grouped_by_session() {
        let mut book = HookAskBook::default();
        let (first, second, ended) = (id(1), id(2), id(3));
        book.resolve(second, "Write", &write("/repo/b.txt", "x"), id(20), at(2));
        book.resolve_with_reason(
            first,
            "Write",
            &write("/repo/a.txt", "x"),
            id(10),
            at(1),
            Some("a.txt needs a reviewer"),
        );
        book.resolve(first, "Write", &write("/repo/a2.txt", "x"), id(11), at(3));
        book.resolve(ended, "Write", &write("/repo/c.txt", "x"), id(30), at(1));
        book.resolve(ended, "Write", &write("/repo/c2.txt", "x"), id(31), at(1));
        book.answer(id(31), HookAskAnswer::AllowOnce, at(4))
            .unwrap();

        assert_eq!(book.retire_sessions(|session| session == ended), 2);
        assert!(book.asks.iter().all(|ask| ask.session_id != ended));
        assert_eq!(book.retire_sessions(|session| session == ended), 0);

        let sessions = book.pending_by_session();
        assert_eq!(
            sessions
                .iter()
                .map(|entry| (entry.session_id, entry.count, entry.oldest.id))
                .collect::<Vec<_>>(),
            vec![(first, 2, id(10)), (second, 1, id(20))]
        );
        let item = &sessions[0];
        assert_eq!(item.todo_key(), format!("hook-asks:{first}:{}", id(10)));
        assert_eq!(
            item.todo_title("Fix the guarded file"),
            "Session Fix the guarded file waits for your answer to 2 permission prompts \
             (oldest: Write on /repo/a.txt)"
        );
        let how = item.todo_how();
        assert!(how.starts_with("2 permission prompts of headless session "));
        assert!(how.contains(&item.list_command()), "{how}");
        assert!(
            how.contains("Hook message: a.txt needs a reviewer."),
            "{how}"
        );
        assert!(how.contains(&item.oldest.answer_command(HookAskAnswer::AllowOnce)));
        assert!(how.contains(&item.oldest.answer_command(HookAskAnswer::Deny)));
        assert!(
            sessions[1]
                .todo_title("Other")
                .contains("1 permission prompt (oldest")
        );

        let long = "é".repeat(4000);
        book.resolve_with_reason(id(4), &long, &write(&long, "x"), id(40), at(5), Some(&long));
        let wide = book
            .pending_by_session()
            .into_iter()
            .find(|entry| entry.session_id == id(4))
            .unwrap();
        assert!(wide.todo_title(&long).len() <= MAX_TEXT_BYTES);
        assert!(wide.todo_how().len() <= 2048, "{}", wide.todo_how().len());
        assert!(
            crate::operator_todos::validate_notice(
                &wide.todo_key(),
                &wide.todo_title(&long),
                &wide.todo_how(),
                2
            )
            .is_ok()
        );
    }

    #[test]
    fn the_permission_tool_denies_when_the_request_or_the_daemon_fails() {
        let input = write("/repo/guarded.txt", "hi");
        let arguments = json!({"tool_name": "Write", "input": input, "tool_use_id": "toolu_1"});
        for reply in [
            None,
            Some(json!({"behavior": "maybe"})),
            Some(json!({"behavior": "deny"})),
            Some(json!({"behavior": "deny", "message": ""})),
        ] {
            let text = permission_tool_reply(&arguments, |_| reply.clone());
            let value: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(value["behavior"], "deny", "{reply:?}");
            assert!(
                value["message"]
                    .as_str()
                    .unwrap()
                    .starts_with("[rsi:hook_ask_unanswerable_headless] "),
                "{reply:?}"
            );
            assert!(value.get("updatedInput").is_none());
        }
        let malformed = permission_tool_reply(&json!({"tool_name": "Write"}), |_| {
            panic!("a malformed request never reaches the daemon")
        });
        assert_eq!(
            serde_json::from_str::<Value>(&malformed).unwrap()["behavior"],
            "deny"
        );
        let allowed = permission_tool_reply(&arguments, |params| {
            assert_eq!(params.tool_name, "Write");
            assert_eq!(params.tool_use_id.as_deref(), Some("toolu_1"));
            Some(json!({"behavior": "allow"}))
        });
        assert_eq!(
            serde_json::from_str::<Value>(&allowed).unwrap(),
            json!({"behavior": "allow", "updatedInput": input})
        );
    }

    #[test]
    fn a_stored_book_round_trips_and_an_unknown_version_is_refused() {
        let mut book = HookAskBook::default();
        book.resolve(id(1), "Write", &write("/a", "b"), id(10), at(1));
        let raw = serde_json::to_string(&book).unwrap();
        assert_eq!(HookAskBook::parse(Some(&raw)).unwrap(), book);
        assert_eq!(HookAskBook::parse(None).unwrap(), HookAskBook::default());
        assert!(HookAskBook::parse(Some(r#"{"version":2,"asks":[]}"#)).is_err());
        assert!(HookAskBook::parse(Some("not json")).is_err());
    }

    #[test]
    fn the_claude_flag_value_names_the_tool_on_the_agent_server() {
        assert_eq!(
            claude_permission_tool("rsi-agent"),
            "mcp__rsi-agent__rsi_hook_ask"
        );
        assert_eq!(permission_tool_entry()["name"], PERMISSION_TOOL);
    }
}
