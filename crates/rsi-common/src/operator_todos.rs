//! The operator to-do list (#1747): one durable, glanceable list of the things
//! only the operator can do (a login, a key to press, a decision), written by
//! managers and visible in the TUI wherever the operator is.
//!
//! Agents write it with `AgentOperatorTodoUpsert` and `AgentOperatorTodoClose`.
//! Both are open to any manager node seat (a portfolio seat of any tier, a
//! project's live PM, an area seat). The daemon derives the item's scope from
//! the caller's seat; no scope, project or author ever comes from request
//! JSON. An agent closes an item only with recorded evidence, and it marks an
//! item done only when it observed that the thing was done: it never does so
//! on the operator's behalf. The operator reads, adds, closes and (within a
//! short undo window, #2950) reopens items through `OperatorTodoList`,
//! `OperatorTodoAdd`, `OperatorTodoClose` and `OperatorTodoReopen`, which are
//! operator-only (outside `AGENT_VERBS`, `READ_VERBS`, native tools and the
//! agent CLI catalog).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::operator_todo_card::{OPERATOR_TODO_MAX_ASK_CHARS, OperatorTodoCard};

/// The operator-only to-do RPCs (never in an agent catalog).
pub const OPERATOR_TODO_OPERATOR_METHODS: [&str; 5] = [
    "OperatorTodoList",
    "OperatorTodoAdd",
    "OperatorTodoClose",
    "OperatorTodoReopen",
    "OperatorTodoNote",
];

pub const OPERATOR_TODO_MAX_TITLE_BYTES: usize = 512;
pub const OPERATOR_TODO_MAX_HOW_BYTES: usize = 2048;
pub const OPERATOR_TODO_MAX_LINK_BYTES: usize = 512;
pub const OPERATOR_TODO_MAX_EVIDENCE_BYTES: usize = 2048;
pub const OPERATOR_TODO_MAX_KEY_BYTES: usize = 128;
/// Most shell command lines one item may carry (#6018).
pub const OPERATOR_TODO_MAX_COMMANDS: usize = 16;
/// Longest single command line, in bytes (#6018).
pub const OPERATOR_TODO_MAX_COMMAND_BYTES: usize = 1024;
/// Most open items one scope may hold.
pub const OPERATOR_TODO_MAX_OPEN_PER_SCOPE: i64 = 64;
/// Most rows one `OperatorTodoList` returns.
pub const OPERATOR_TODO_LIST_LIMIT: usize = 256;

/// `scope` and `added_by` of an item the operator wrote.
pub const OPERATOR_TODO_OPERATOR: &str = "operator";
/// Prefix of `added_by` and `closed_by` for an agent session.
pub const OPERATOR_TODO_SESSION_PREFIX: &str = "session:";

/// The request is malformed (blank or oversized text, bad priority, a close
/// that names neither or both of `todo_id` and `todo_key`).
pub const OPERATOR_TODO_INVALID_REQUEST: &str = "operator_todo_invalid_request";
/// The caller holds no manager node seat.
pub const OPERATOR_TODO_NOT_AUTHORIZED: &str = "operator_todo_not_authorized";
/// No item matches (also returned for an item outside the caller's scope).
pub const OPERATOR_TODO_NOT_FOUND: &str = "operator_todo_not_found";
/// A project or area seat named an item that belongs to another scope.
pub const OPERATOR_TODO_NOT_IN_SCOPE: &str = "operator_todo_not_in_scope";
/// A reused idempotency key carries a different request.
pub const OPERATOR_TODO_IDEMPOTENCY_CONFLICT: &str = "operator_todo_idempotency_conflict";
/// An agent closed an item without evidence, or called it done without having
/// observed that it was done.
pub const OPERATOR_TODO_EVIDENCE_REQUIRED: &str = "operator_todo_evidence_required";
/// The item is already closed (done or dismissed). A closed row is immutable
/// (a store trigger); only the operator's undo (`OperatorTodoReopen`) brings an
/// item back, as a fresh open copy of the closed one.
pub const OPERATOR_TODO_CLOSED: &str = "operator_todo_closed";
/// `OperatorTodoReopen` named an item that is still open.
pub const OPERATOR_TODO_NOT_CLOSED: &str = "operator_todo_not_closed";
/// `OperatorTodoReopen` named an item an agent closed: only what the operator
/// closed can be undone, so a manager's close stays final.
pub const OPERATOR_TODO_REOPEN_NOT_OPERATOR_CLOSED: &str =
    "operator_todo_reopen_not_operator_closed";
/// `OperatorTodoReopen` came after the undo window.
pub const OPERATOR_TODO_REOPEN_WINDOW_ELAPSED: &str = "operator_todo_reopen_window_elapsed";
/// Seconds after the operator's close that the TUI offers an undo (#2950).
pub const OPERATOR_TODO_UNDO_WINDOW_SECS: i64 = 60;
/// Extra seconds the daemon allows past the window for a request that was
/// sent inside it (transport and scheduling delay).
pub const OPERATOR_TODO_REOPEN_GRACE_SECS: i64 = 15;
/// A command line looks like it carries a credential (#6018, AGENTS.md hard
/// rule 4): an item's commands are shown to the operator and stored, never a
/// place for a secret.
pub const OPERATOR_TODO_COMMAND_SECRET: &str = "operator_todo_command_secret";
/// The scope already holds the most open items.
pub const OPERATOR_TODO_LIMIT: &str = "operator_todo_limit";
// #8677: an agent ask is a card, so its title is the one-line Ask.
pub const OPERATOR_TODO_TITLE_TOO_LONG: &str = "operator_todo_title_too_long";
// #8677: an agent ask offers options and says which one the writer would pick.
pub const OPERATOR_TODO_OPTIONS_REQUIRED: &str = "operator_todo_options_required";
// #8753: a to-do that names a session links to it, so the operator can open it.
pub const OPERATOR_TODO_SESSION_LINK_REQUIRED: &str = "operator_todo_session_link_required";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperatorTodoStatusV1 {
    Open,
    Done,
    Dismissed,
}

impl OperatorTodoStatusV1 {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Done => "done",
            Self::Dismissed => "dismissed",
        }
    }

    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "open" => Some(Self::Open),
            "done" => Some(Self::Done),
            "dismissed" => Some(Self::Dismissed),
            _ => None,
        }
    }
}

/// One operator to-do item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperatorTodoV1 {
    pub id: Uuid,
    /// The node it concerns: `operator`, `portfolio:<id>`, `project:<id>` or
    /// `area:<id>`; derived by the daemon from the writer's seat.
    pub scope: String,
    /// The project it concerns when the scope is a project or the operator
    /// named one.
    pub project_id: Option<Uuid>,
    /// Stable per-scope slug a writer re-sends to update the same item.
    pub todo_key: String,
    pub title: String,
    /// One line: the exact command or keys.
    pub how: String,
    /// Ordered shell command lines the operator may run with one approval
    /// (`rsi todo run`, #6018). Empty: the item is prose only and is not
    /// runnable. The daemon never executes them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commands: Vec<String>,
    /// An Issue (`issue:#N`), a session (`session:<uuid>`) or a URL.
    pub link: Option<String>,
    /// 1 (most urgent) to 4; 3 when not given.
    pub priority: u8,
    /// `operator` or `session:<uuid>`.
    pub added_by: String,
    pub status: OperatorTodoStatusV1,
    /// What the closer observed (agents must give it; the operator may).
    pub evidence: Option<String>,
    /// The closer asserted that it observed the thing being done.
    pub evidence_observed: bool,
    pub closed_by: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub closed_at: Option<DateTime<Utc>>,
}

/// Who writes the list (#1747).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OperatorTodoActor {
    /// The operator (the operator-only RPCs).
    Operator,
    /// A manager node seat, resolved from the caller's token by
    /// `Store::operator_todo_agent_actor`.
    Seat {
        session: Uuid,
        /// `portfolio:<id>`, `project:<id>` or `area:<id>`.
        scope: String,
        /// The project of a project seat.
        project: Option<Uuid>,
        /// The seat is a portfolio node; it may close by id an item inside its
        /// coverage (`Store::seat_covers_todo`), not any item.
        portfolio: bool,
    },
}

impl OperatorTodoActor {
    /// The scope the actor writes to: `operator` or the seat's node.
    #[must_use]
    pub fn scope(&self) -> String {
        match self {
            Self::Operator => OPERATOR_TODO_OPERATOR.to_string(),
            Self::Seat { scope, .. } => scope.clone(),
        }
    }

    /// `added_by` and `closed_by` of the actor's writes.
    #[must_use]
    pub fn author(&self) -> String {
        match self {
            Self::Operator => OPERATOR_TODO_OPERATOR.to_string(),
            Self::Seat { session, .. } => format!("{OPERATOR_TODO_SESSION_PREFIX}{session}"),
        }
    }
}

fn valid_text(text: &str, max: usize) -> bool {
    !text.trim().is_empty() && text.len() <= max && !text.contains('\0')
}

fn valid_key(key: &str) -> bool {
    valid_text(key, OPERATOR_TODO_MAX_KEY_BYTES)
}

/// Marker between an item's key and the id fragment of a reopened copy.
const REOPEN_KEY_MARK: &str = "~r";
const REOPEN_KEY_FRAGMENT: usize = 8;

/// The key of the open copy a reopen of `old_key` writes: the original key
/// (any earlier reopen suffix dropped) plus `~r` and the first characters of
/// the copy's id, so it stays unique inside the scope and inside the key cap.
#[must_use]
pub fn reopened_key(old_key: &str, copy: Uuid) -> String {
    let fragment: String = copy
        .simple()
        .to_string()
        .chars()
        .take(REOPEN_KEY_FRAGMENT)
        .collect();
    let base = match old_key.rfind(REOPEN_KEY_MARK) {
        Some(at)
            if old_key.len() - at - REOPEN_KEY_MARK.len() == REOPEN_KEY_FRAGMENT
                && old_key[at + REOPEN_KEY_MARK.len()..]
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit()) =>
        {
            &old_key[..at]
        }
        _ => old_key,
    };
    let room = OPERATOR_TODO_MAX_KEY_BYTES - REOPEN_KEY_MARK.len() - REOPEN_KEY_FRAGMENT;
    let mut end = base.len().min(room);
    while !base.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{REOPEN_KEY_MARK}{fragment}", &base[..end])
}

/// The stored form of an item's commands (#6018): `None` for none, else a JSON array.
#[must_use]
pub fn commands_to_json(commands: &[String]) -> Option<String> {
    (!commands.is_empty()).then(|| serde_json::to_string(commands).unwrap_or_default())
}

/// The commands a stored `commands_json` holds; none when absent or unreadable.
#[must_use]
pub fn commands_from_json(stored: Option<&str>) -> Vec<String> {
    stored
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or_default()
}

/// Whether `command` shows on a terminal exactly as it runs (#6018): no control
/// character but a tab (a newline would be a second command, an escape sequence
/// can repaint the approval screen) and no invisible or direction-changing
/// format character (bidi overrides and isolates, zero-width characters, the
/// byte-order mark, the Arabic letter mark, the soft hyphen) that could make the approved text read differently from the
/// text that runs.
#[must_use]
pub fn command_is_plain(command: &str) -> bool {
    !command.chars().any(|c| {
        (c.is_control() && c != '\t')
            || matches!(
                c,
                '\u{00AD}'
                    | '\u{061C}'
                    | '\u{200B}'..='\u{200F}'
                    | '\u{202A}'..='\u{202E}'
                    | '\u{2060}'..='\u{2069}'
                    | '\u{FEFF}'
            )
    })
}

/// Lowercase hex SHA-256 of `command`'s bytes (#6018): the digest `rsi todo run`
/// pins when it shows a command and checks again at the moment the command's
/// bytes are handed to the shell.
#[must_use]
pub fn command_sha256(command: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(command.as_bytes()))
}

/// The digest of a whole item's commands, as shown on its approval card:
/// SHA-256 over each command followed by a newline, in order.
#[must_use]
pub fn commands_sha256(commands: &[String]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    for command in commands {
        hasher.update(command.as_bytes());
        hasher.update(b"\n");
    }
    hex::encode(hasher.finalize())
}

/// Whether an item's `commands` are acceptable (#6018): a bounded list of
/// single-line, printable shell command lines. A line with a control character
/// (a newline, an escape sequence that could repaint the approval screen) is
/// refused so the text the operator approves is the text that runs; a line
/// that looks like a credential is refused with [`OPERATOR_TODO_COMMAND_SECRET`].
///
/// # Errors
/// [`OPERATOR_TODO_INVALID_REQUEST`] or [`OPERATOR_TODO_COMMAND_SECRET`].
pub fn validate_commands(commands: &[String]) -> Result<(), &'static str> {
    if commands.len() > OPERATOR_TODO_MAX_COMMANDS {
        return Err(OPERATOR_TODO_INVALID_REQUEST);
    }
    for command in commands {
        if !valid_text(command, OPERATOR_TODO_MAX_COMMAND_BYTES) || !command_is_plain(command) {
            return Err(OPERATOR_TODO_INVALID_REQUEST);
        }
        if crate::daemon_handoff::redact_secrets(command) != *command {
            return Err(OPERATOR_TODO_COMMAND_SECRET);
        }
    }
    Ok(())
}

fn valid_priority(priority: Option<u8>) -> bool {
    priority.is_none_or(|p| (1..=4).contains(&p))
}

fn valid_link(link: Option<&String>) -> bool {
    link.is_none_or(|l| valid_text(l, OPERATOR_TODO_MAX_LINK_BYTES))
}

/// Whether a daemon-written notice item (`Store::operator_todo_system_notice`)
/// is within the item limits.
///
/// # Errors
/// [`OPERATOR_TODO_INVALID_REQUEST`].
pub fn validate_notice(
    todo_key: &str,
    title: &str,
    how: &str,
    priority: u8,
) -> Result<(), &'static str> {
    if valid_key(todo_key)
        && valid_text(title, OPERATOR_TODO_MAX_TITLE_BYTES)
        && valid_text(how, OPERATOR_TODO_MAX_HOW_BYTES)
        && valid_priority(Some(priority))
    {
        Ok(())
    } else {
        Err(OPERATOR_TODO_INVALID_REQUEST)
    }
}

/// `AgentOperatorTodoUpsert {todo_key, title, how, link?, priority?,
/// idempotency_key}`: create the item `todo_key` in the caller's scope, or
/// update its title, how, link and priority while it is open.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentOperatorTodoUpsertRequestV1 {
    pub todo_key: String,
    pub title: String,
    pub how: String,
    /// Optional ordered shell command lines the operator may run with one
    /// approval (#6018). Re-sent on an update; an update without it clears them.
    #[serde(default)]
    pub commands: Vec<String>,
    #[serde(default)]
    pub link: Option<String>,
    #[serde(default)]
    pub priority: Option<u8>,
    pub idempotency_key: String,
}

impl AgentOperatorTodoUpsertRequestV1 {
    /// # Errors
    /// [`OPERATOR_TODO_INVALID_REQUEST`] or [`OPERATOR_TODO_COMMAND_SECRET`]; for
    /// a line `rsi todo run` would refuse (#6863), the code followed by the line
    /// and the fix.
    /// #9461: an `seed-rpc` line the verb's request schema refuses is refused the same way.
    pub fn validate(&self) -> Result<(), String> {
        if self.title.len() > OPERATOR_TODO_MAX_TITLE_BYTES {
            check_ask(&self.title)?;
        }
        if valid_key(&self.todo_key)
            && valid_text(&self.title, OPERATOR_TODO_MAX_TITLE_BYTES)
            && valid_text(&self.how, OPERATOR_TODO_MAX_HOW_BYTES)
            && valid_link(self.link.as_ref())
            && valid_priority(self.priority)
            && valid_key(&self.idempotency_key)
        {
            validate_commands(&self.commands).map_err(String::from)?;
            crate::todo_command_plan::check_runnable(&self.commands)?;
            crate::todo_rpc_command::check_rpc_commands(&self.commands)
        } else {
            Err(OPERATOR_TODO_INVALID_REQUEST.into())
        }
    }
}

// #8677: only a new write is held to the card, so an exact replay of an older ask still finds its receipt.
/// # Errors
/// [`OPERATOR_TODO_TITLE_TOO_LONG`] or [`OPERATOR_TODO_OPTIONS_REQUIRED`], each followed by the fix.
pub fn check_card(title: &str, how: &str) -> Result<(), String> {
    check_ask(title)?;
    check_options(how)
}

fn check_ask(title: &str) -> Result<(), String> {
    let chars = title.chars().count();
    if chars <= OPERATOR_TODO_MAX_ASK_CHARS && !title.contains(['\n', '\r']) {
        return Ok(());
    }
    Err(format!(
        "{OPERATOR_TODO_TITLE_TOO_LONG}: title is the Ask, one line of at most {OPERATOR_TODO_MAX_ASK_CHARS} characters (got {chars}); fix: shorten it and put the detail under Why: in how"
    ))
}

fn check_options(how: &str) -> Result<(), String> {
    let problem = match OperatorTodoCard::parse(how) {
        None => "how lists no options",
        Some(card) => {
            let mut picks = card.options.iter().filter(|option| option.pick);
            match (picks.next(), picks.next()) {
                (None, _) => "no option is marked as your pick",
                (Some(_), Some(_)) => "more than one option is marked as the pick",
                (Some(pick), None) if !pick.text.chars().any(char::is_alphanumeric) => {
                    "the option marked (pick) has no text"
                }
                _ => return Ok(()),
            }
        }
    };
    Err(format!(
        "{OPERATOR_TODO_OPTIONS_REQUIRED}: {problem}; fix: in how write a line `Options:`, then one `- ` line per option, exactly one of them marked (pick)"
    ))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentOperatorTodoUpsertResultV1 {
    pub todo: OperatorTodoV1,
    /// The call created the item (false: it updated an open one).
    pub created: bool,
    /// A replay under the same idempotency key.
    pub deduplicated: bool,
}

/// `AgentOperatorTodoClose {todo_id | todo_key, status, evidence, observed,
/// idempotency_key}`. `todo_key` names an item in the caller's own scope.
/// `evidence` is mandatory; `observed: true` is mandatory for `done`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentOperatorTodoCloseRequestV1 {
    #[serde(default)]
    pub todo_id: Option<Uuid>,
    #[serde(default)]
    pub todo_key: Option<String>,
    /// `done` or `dismissed`.
    pub status: OperatorTodoStatusV1,
    pub evidence: String,
    #[serde(default)]
    pub observed: bool,
    pub idempotency_key: String,
}

impl AgentOperatorTodoCloseRequestV1 {
    /// # Errors
    /// [`OPERATOR_TODO_INVALID_REQUEST`], or [`OPERATOR_TODO_EVIDENCE_REQUIRED`]
    /// for a `done` that does not assert it was observed.
    pub fn validate(&self) -> Result<(), &'static str> {
        let one_target = match (&self.todo_id, &self.todo_key) {
            (Some(id), None) => !id.is_nil(),
            (None, Some(key)) => valid_key(key),
            _ => false,
        };
        if !one_target
            || self.status == OperatorTodoStatusV1::Open
            || !valid_key(&self.idempotency_key)
        {
            return Err(OPERATOR_TODO_INVALID_REQUEST);
        }
        if !valid_text(&self.evidence, OPERATOR_TODO_MAX_EVIDENCE_BYTES) {
            return Err(OPERATOR_TODO_EVIDENCE_REQUIRED);
        }
        if self.status == OperatorTodoStatusV1::Done && !self.observed {
            return Err(OPERATOR_TODO_EVIDENCE_REQUIRED);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentOperatorTodoCloseResultV1 {
    pub todo: OperatorTodoV1,
    pub deduplicated: bool,
}

// #8746: the request has no field, so no caller can name a scope.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentOperatorTodoListRequestV1 {}

// #8746: no `how` or `commands`, so a full scope stays a small reply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentOperatorTodoListItemV1 {
    pub id: Uuid,
    pub todo_key: String,
    pub title: String,
    pub priority: u8,
    pub link: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentOperatorTodoListResultV1 {
    pub scope: String,
    pub open: Vec<AgentOperatorTodoListItemV1>,
}

impl From<OperatorTodoV1> for AgentOperatorTodoListItemV1 {
    fn from(todo: OperatorTodoV1) -> Self {
        Self {
            id: todo.id,
            todo_key: todo.todo_key,
            title: todo.title,
            priority: todo.priority,
            link: todo.link,
            created_at: todo.created_at,
            updated_at: todo.updated_at,
        }
    }
}

/// `OperatorTodoAdd` (operator-only): the operator writes an item too.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperatorTodoAddRequestV1 {
    pub title: String,
    pub how: String,
    /// Optional ordered shell command lines (#6018).
    #[serde(default)]
    pub commands: Vec<String>,
    #[serde(default)]
    pub link: Option<String>,
    #[serde(default)]
    pub priority: Option<u8>,
    /// The project the item concerns, when any.
    #[serde(default)]
    pub project_id: Option<Uuid>,
    pub idempotency_key: String,
}

impl OperatorTodoAddRequestV1 {
    /// # Errors
    /// [`OPERATOR_TODO_INVALID_REQUEST`] or [`OPERATOR_TODO_COMMAND_SECRET`].
    pub fn validate(&self) -> Result<(), &'static str> {
        if valid_text(&self.title, OPERATOR_TODO_MAX_TITLE_BYTES)
            && valid_text(&self.how, OPERATOR_TODO_MAX_HOW_BYTES)
            && valid_link(self.link.as_ref())
            && valid_priority(self.priority)
            && self.project_id.is_none_or(|p| !p.is_nil())
            && valid_key(&self.idempotency_key)
        {
            validate_commands(&self.commands)
        } else {
            Err(OPERATOR_TODO_INVALID_REQUEST)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperatorTodoAddResultV1 {
    pub todo: OperatorTodoV1,
    pub deduplicated: bool,
}

/// `OperatorTodoClose` (operator-only): mark any item done or dismissed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperatorTodoCloseRequestV1 {
    pub todo_id: Uuid,
    pub status: OperatorTodoStatusV1,
    #[serde(default)]
    pub note: Option<String>,
    /// The operator's own process observed the thing being done (#6018: set by
    /// `rsi todo run` when every command exited 0). Only a `done` close.
    #[serde(default)]
    pub observed: bool,
}

impl OperatorTodoCloseRequestV1 {
    /// # Errors
    /// [`OPERATOR_TODO_INVALID_REQUEST`].
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.todo_id.is_nil()
            || self.status == OperatorTodoStatusV1::Open
            || (self.observed && self.status != OperatorTodoStatusV1::Done)
            || self
                .note
                .as_ref()
                .is_some_and(|n| !valid_text(n, OPERATOR_TODO_MAX_EVIDENCE_BYTES))
        {
            Err(OPERATOR_TODO_INVALID_REQUEST)
        } else {
            Ok(())
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperatorTodoCloseResultV1 {
    pub todo: OperatorTodoV1,
}

/// `OperatorTodoNote` (operator-only, #6018): record what happened on an item
/// that stays open (`rsi todo run` writes a failed command's exit code). The
/// note replaces the item's `evidence` text while it is open and never marks it
/// observed; closing the item later writes the final evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperatorTodoNoteRequestV1 {
    pub todo_id: Uuid,
    pub note: String,
}

impl OperatorTodoNoteRequestV1 {
    /// # Errors
    /// [`OPERATOR_TODO_INVALID_REQUEST`].
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.todo_id.is_nil() || !valid_text(&self.note, OPERATOR_TODO_MAX_EVIDENCE_BYTES) {
            Err(OPERATOR_TODO_INVALID_REQUEST)
        } else {
            Ok(())
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperatorTodoNoteResultV1 {
    pub todo: OperatorTodoV1,
}

/// `OperatorTodoReopen` (operator-only, #2950): undo the operator's own close
/// of `todo_id` within [`OPERATOR_TODO_UNDO_WINDOW_SECS`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperatorTodoReopenRequestV1 {
    pub todo_id: Uuid,
}

impl OperatorTodoReopenRequestV1 {
    /// # Errors
    /// [`OPERATOR_TODO_INVALID_REQUEST`].
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.todo_id.is_nil() {
            Err(OPERATOR_TODO_INVALID_REQUEST)
        } else {
            Ok(())
        }
    }
}

/// The reopened item is a new open row (new `id` and `todo_key`) carrying the
/// closed one's title, how, link, priority, project, author and creation time;
/// the closed row stays as it was. `deduplicated` is true when an earlier
/// reopen of the same item answered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperatorTodoReopenResultV1 {
    pub todo: OperatorTodoV1,
    pub deduplicated: bool,
}

/// `OperatorTodoList` (operator-only): every open item, plus the items closed
/// at or after `closed_since` (the catch-up view).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperatorTodoListRequestV1 {
    #[serde(default)]
    pub closed_since: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperatorTodoListResultV1 {
    /// Open items, most urgent then newest first.
    pub open: Vec<OperatorTodoV1>,
    /// Items closed at or after `closed_since`, newest close first.
    pub recently_closed: Vec<OperatorTodoV1>,
    /// More rows exist than one list returns.
    pub truncated: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn upsert() -> AgentOperatorTodoUpsertRequestV1 {
        AgentOperatorTodoUpsertRequestV1 {
            todo_key: "codex-login".into(),
            title: "Log in to Codex".into(),
            how: "Options:\n- A (pick): run codex login".into(),
            commands: Vec::new(),
            link: None,
            priority: Some(2),
            idempotency_key: "k1".into(),
        }
    }

    #[test]
    fn an_ask_over_sixty_characters_or_two_lines_is_refused_by_name() {
        let how = upsert().how;
        assert_eq!(check_card(&"é".repeat(60), &how), Ok(()));
        let oversized = AgentOperatorTodoUpsertRequestV1 {
            title: "x".repeat(OPERATOR_TODO_MAX_TITLE_BYTES + 1),
            ..upsert()
        };
        for err in [
            check_card(&"é".repeat(61), &how),
            check_card("Log in\nnow", &how),
            oversized.validate(),
        ] {
            let err = err.unwrap_err();
            assert!(
                err.starts_with(OPERATOR_TODO_TITLE_TOO_LONG) && err.contains("fix: "),
                "{err}"
            );
        }
    }

    #[test]
    fn an_ask_without_options_or_exactly_one_pick_is_refused_by_name() {
        for (how, problem) in [
            ("codex login", "lists no options"),
            ("Why: expired\nOptions:", "lists no options"),
            ("Options:\n- log in\n- wait", "no option is marked"),
            ("Options:\n- a (pick)\n- b (pick)", "more than one"),
            ("Options:\n- (pick)", "has no text"),
            ("Options:\n- (pick):\n- wait", "has no text"),
        ] {
            let err = check_card("Log in", how).unwrap_err();
            assert!(
                err.starts_with(OPERATOR_TODO_OPTIONS_REQUIRED)
                    && err.contains(problem)
                    && err.contains("fix: "),
                "{how:?} -> {err}"
            );
        }
        for how in [
            "Options:\n- log in (pick)\n- wait",
            "Options:\n- (pick)\n  log in",
        ] {
            assert_eq!(check_card("Log in", how), Ok(()), "{how:?}");
        }
    }

    #[test]
    fn the_client_check_passes_an_older_ask_and_the_published_example_is_a_card() {
        let older = AgentOperatorTodoUpsertRequestV1 {
            title: "x".repeat(OPERATOR_TODO_MAX_ASK_CHARS + 1),
            how: "codex login".into(),
            ..upsert()
        };
        assert_eq!(older.validate(), Ok(()));
        let example: AgentOperatorTodoUpsertRequestV1 = serde_json::from_value(
            crate::agent_control_schema::AgentControlVerbV1::OperatorTodoUpsert.example(),
        )
        .unwrap();
        assert_eq!(check_card(&example.title, &example.how), Ok(()));
    }

    #[test]
    fn upsert_validation_rejects_blank_oversized_and_bad_priority() {
        assert_eq!(upsert().validate(), Ok(()));
        for broken in [
            AgentOperatorTodoUpsertRequestV1 {
                title: "  ".into(),
                ..upsert()
            },
            AgentOperatorTodoUpsertRequestV1 {
                how: "x".repeat(OPERATOR_TODO_MAX_HOW_BYTES + 1),
                ..upsert()
            },
            AgentOperatorTodoUpsertRequestV1 {
                priority: Some(0),
                ..upsert()
            },
            AgentOperatorTodoUpsertRequestV1 {
                priority: Some(5),
                ..upsert()
            },
            AgentOperatorTodoUpsertRequestV1 {
                todo_key: "a\0b".into(),
                ..upsert()
            },
        ] {
            assert_eq!(
                broken.validate(),
                Err(OPERATOR_TODO_INVALID_REQUEST.to_string())
            );
        }
    }

    #[test]
    fn agent_close_needs_one_target_evidence_and_an_observed_done() {
        let close = AgentOperatorTodoCloseRequestV1 {
            todo_id: None,
            todo_key: Some("codex-login".into()),
            status: OperatorTodoStatusV1::Done,
            evidence: "[observed] `codex login status` prints a session".into(),
            observed: true,
            idempotency_key: "k2".into(),
        };
        assert_eq!(close.validate(), Ok(()));
        let both = AgentOperatorTodoCloseRequestV1 {
            todo_id: Some(Uuid::new_v4()),
            ..close.clone()
        };
        assert_eq!(both.validate(), Err(OPERATOR_TODO_INVALID_REQUEST));
        let neither = AgentOperatorTodoCloseRequestV1 {
            todo_key: None,
            ..close.clone()
        };
        assert_eq!(neither.validate(), Err(OPERATOR_TODO_INVALID_REQUEST));
        let reopen = AgentOperatorTodoCloseRequestV1 {
            status: OperatorTodoStatusV1::Open,
            ..close.clone()
        };
        assert_eq!(reopen.validate(), Err(OPERATOR_TODO_INVALID_REQUEST));
        let no_evidence = AgentOperatorTodoCloseRequestV1 {
            evidence: " ".into(),
            ..close.clone()
        };
        assert_eq!(no_evidence.validate(), Err(OPERATOR_TODO_EVIDENCE_REQUIRED));
        let unobserved = AgentOperatorTodoCloseRequestV1 {
            observed: false,
            ..close.clone()
        };
        assert_eq!(unobserved.validate(), Err(OPERATOR_TODO_EVIDENCE_REQUIRED));
        // A dismissal records a reason but asserts nothing was done.
        let dismissed = AgentOperatorTodoCloseRequestV1 {
            status: OperatorTodoStatusV1::Dismissed,
            observed: false,
            evidence: "superseded by a newer item".into(),
            ..close
        };
        assert_eq!(dismissed.validate(), Ok(()));
    }

    #[test]
    fn requests_reject_unknown_fields_so_scope_cannot_be_forged() {
        for forged in ["scope", "project_id", "added_by"] {
            let mut value = serde_json::json!({
                "todo_key": "k", "title": "t", "how": "h", "idempotency_key": "i"
            });
            value[forged] = serde_json::json!("project:forged");
            assert!(
                serde_json::from_value::<AgentOperatorTodoUpsertRequestV1>(value).is_err(),
                "{forged} must not be accepted"
            );
        }
    }

    #[test]
    fn commands_are_bounded_plain_and_secret_free() {
        let with = |commands: &[&str]| AgentOperatorTodoUpsertRequestV1 {
            commands: commands.iter().map(|c| (*c).to_string()).collect(),
            ..upsert()
        };
        assert_eq!(with(&[]).validate(), Ok(()));
        assert_eq!(
            with(&[
                "sudo install -d -o backup -m 0700 /mnt/backup/rsi-backup",
                "ls\t-l"
            ])
            .validate(),
            Ok(())
        );
        for invalid in [
            "",
            "   ",
            "echo a\nrm -rf /",
            "echo a\rb",
            "echo \u{1b}[2J",
            "echo ok\u{202E}evil",
            "echo \u{200B}hidden",
            "echo a\u{061C}b",
            "echo a\u{00AD}b",
            "a\0b",
        ] {
            assert_eq!(
                with(&[invalid]).validate(),
                Err(OPERATOR_TODO_INVALID_REQUEST.to_string()),
                "{invalid:?}"
            );
        }
        assert_eq!(
            with(&[&"x".repeat(OPERATOR_TODO_MAX_COMMAND_BYTES + 1)]).validate(),
            Err(OPERATOR_TODO_INVALID_REQUEST.to_string())
        );
        let many = vec!["true"; OPERATOR_TODO_MAX_COMMANDS + 1];
        assert_eq!(
            with(&many).validate(),
            Err(OPERATOR_TODO_INVALID_REQUEST.to_string())
        );
        assert_eq!(
            with(&["export TOKEN=ghp_abcdefghijklmnopqrstuvwxyz0123456789"]).validate(),
            Err(OPERATOR_TODO_COMMAND_SECRET.to_string())
        );
    }

    #[test]
    fn an_upsert_with_a_line_the_runner_refuses_is_refused_naming_the_line() {
        let with = |commands: &[&str]| AgentOperatorTodoUpsertRequestV1 {
            commands: commands.iter().map(|c| (*c).to_string()).collect(),
            ..upsert()
        };
        for (lines, named) in [
            (
                &["true", "cd ~/rsi && bash scripts/x.sh"][..],
                "line 2 (cd ~/rsi && bash scripts/x.sh)",
            ),
            (&["cd /tmp && ls"], "line 1 (cd /tmp && ls)"),
            (&["cd ~/rsi", "ls"], "line 1 (cd ~/rsi)"),
            (&["cd ~"], "line 1 (cd ~)"),
            (&["cd $HOME"], "line 1 (cd $HOME)"),
            (&["cd -"], "line 1 (cd -)"),
            (&["export A=1", "make"], "line 1 (export A=1)"),
            (&["ls", "(cd /tmp; make)"], "line 2 ((cd /tmp; make))"),
            (&["f() { :; }"], "line 1 (f() { :; })"),
        ] {
            let err = with(lines).validate().unwrap_err();
            assert!(
                err.starts_with(OPERATOR_TODO_INVALID_REQUEST)
                    && err.contains(named)
                    && err.contains("fix: "),
                "{lines:?} -> {err}"
            );
        }
    }

    #[test]
    fn a_lone_absolute_cd_line_followed_by_commands_still_upserts() {
        let with = |commands: &[&str]| AgentOperatorTodoUpsertRequestV1 {
            commands: commands.iter().map(|c| (*c).to_string()).collect(),
            ..upsert()
        };
        assert_eq!(
            with(&[
                "cd /home/operator/rsi",
                "bash scripts/x.sh",
                "git push origin HEAD",
                "# a comment"
            ])
            .validate(),
            Ok(())
        );
        assert_eq!(with(&["FOO=1 make", "echo 'cd x && y'"]).validate(), Ok(()));
    }

    #[test]
    fn an_upsert_with_an_rpc_command_the_verb_refuses_is_refused_naming_the_field_9461() {
        let with = |commands: &[String]| AgentOperatorTodoUpsertRequestV1 {
            commands: commands.to_vec(),
            ..upsert()
        };
        let grant = |key: &str, hours: i64| {
            vec![format!(
                "seed-rpc AuthorizeMainPush --params '{}'",
                serde_json::json!({
                    "idempotency_key": key,
                    "remote_url": "git@example.invalid:team/project.git",
                    "ref": "refs/heads/main",
                    "target_sha": "a".repeat(40),
                    "expires_at": (Utc::now() + chrono::Duration::hours(hours)).to_rfc3339(),
                    "operator_note": "Approve this exact main push once",
                })
            )]
        };
        assert_eq!(
            with(&grant(&Uuid::new_v4().to_string(), 1)).validate(),
            Ok(())
        );
        for (commands, field) in [
            (grant("main-67eb85fc-r1", 1), "idempotency_key"),
            (grant(&Uuid::new_v4().to_string(), 25), "expires_at"),
        ] {
            let err = with(&commands).validate().unwrap_err();
            assert!(
                err.starts_with(OPERATOR_TODO_INVALID_REQUEST)
                    && err.contains(field)
                    && err.contains("fix: "),
                "{commands:?} -> {err}"
            );
        }
    }

    #[test]
    fn commands_default_to_none_and_round_trip_on_the_wire() {
        let request: AgentOperatorTodoUpsertRequestV1 = serde_json::from_value(serde_json::json!({
            "todo_key": "k", "title": "t", "how": "h", "idempotency_key": "i"
        }))
        .unwrap();
        assert!(request.commands.is_empty());
        let request: AgentOperatorTodoUpsertRequestV1 = serde_json::from_value(serde_json::json!({
            "todo_key": "k", "title": "t", "how": "h", "idempotency_key": "i",
            "commands": ["echo one", "echo two"]
        }))
        .unwrap();
        assert_eq!(request.commands, ["echo one", "echo two"]);
        let add: OperatorTodoAddRequestV1 = serde_json::from_value(serde_json::json!({
            "title": "t", "how": "h", "idempotency_key": "i", "commands": ["id"]
        }))
        .unwrap();
        assert_eq!(add.validate(), Ok(()));
        assert_eq!(add.commands, ["id"]);
    }

    #[test]
    fn digests_are_stable_and_distinguish_the_command_split() {
        assert_eq!(
            command_sha256("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(command_sha256("echo hi").len(), 64);
        let one = commands_sha256(&["a b".to_string()]);
        let two = commands_sha256(&["a".to_string(), "b".to_string()]);
        assert_ne!(one, two);
        assert_eq!(one, commands_sha256(&["a b".to_string()]));
    }

    #[test]
    fn an_observed_close_must_be_done_and_the_note_needs_text() {
        let close = OperatorTodoCloseRequestV1 {
            todo_id: Uuid::new_v4(),
            status: OperatorTodoStatusV1::Done,
            note: Some("operator ran via rsi todo run: 1 command(s), exit 0".into()),
            observed: true,
        };
        assert_eq!(close.validate(), Ok(()));
        let dismissed = OperatorTodoCloseRequestV1 {
            status: OperatorTodoStatusV1::Dismissed,
            ..close
        };
        assert_eq!(dismissed.validate(), Err(OPERATOR_TODO_INVALID_REQUEST));
        let note = OperatorTodoNoteRequestV1 {
            todo_id: Uuid::new_v4(),
            note: "exit 3".into(),
        };
        assert_eq!(note.validate(), Ok(()));
        assert_eq!(
            OperatorTodoNoteRequestV1 {
                note: " ".into(),
                ..note
            }
            .validate(),
            Err(OPERATOR_TODO_INVALID_REQUEST)
        );
    }
}
