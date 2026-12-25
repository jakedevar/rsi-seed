//! The seed's memory as the operator reads it (#1380 lane 24, D2): the words
//! `seed memory` and the Memory pop-up share for an item's state, scope,
//! first line and provenance, how an id the operator typed names one item,
//! and how a refusal of the daemon is worded.
//!
//! Nothing of an item's text is acted on here or anywhere in the terminal: it
//! is shown, and sent back to the daemon as the text of a correction.

use chrono::{DateTime, Utc};
use rsi_common::seed_memory::{
    SeedMemoryAuthorKind, SeedMemoryItem, SeedMemoryKind, SeedMemoryListParams, SeedMemoryScope,
    SeedMemoryScopeKind, SeedMemoryState,
};
use uuid::Uuid;

/// The question before a deletion, on the command line and in the pop-up.
pub const DELETE_QUESTION: &str =
    "Delete this memory? Its text is erased and cannot be brought back.";

/// The first eight characters of an id, as a row shows it.
#[must_use]
pub fn short_id(id: Uuid) -> String {
    id.to_string().chars().take(8).collect()
}

/// When `item` stops being offered, read from the time the daemon gave.
fn expiry(item: &SeedMemoryItem) -> Option<DateTime<Utc>> {
    let text = item.expires_at.as_deref()?;
    let parsed = DateTime::parse_from_rfc3339(text).ok()?;
    Some(parsed.with_timezone(&Utc))
}

/// Whether an unverified `item` has passed its time at `now`. Only an
/// unverified item expires.
#[must_use]
pub fn is_expired(item: &SeedMemoryItem, now: DateTime<Utc>) -> bool {
    if item.state != SeedMemoryState::Unverified {
        return false;
    }
    expiry(item).is_some_and(|at| at <= now)
}

/// What is left of `seconds`, in whole days, then whole hours.
fn time_left(seconds: i64) -> String {
    let days = seconds / 86_400;
    if days >= 1 {
        return format!("{days}d left");
    }
    let hours = seconds / 3_600;
    if hours >= 1 {
        return format!("{hours}h left");
    }
    "under 1h left".to_string()
}

/// The state of an unverified item: `expired`, or `unverified` with what is
/// left of its time when the daemon gave one.
fn unverified_label(item: &SeedMemoryItem, now: DateTime<Utc>) -> String {
    let Some(at) = expiry(item) else {
        return "unverified".to_string();
    };
    if at <= now {
        return "expired".to_string();
    }
    format!("unverified, {}", time_left((at - now).num_seconds()))
}

/// The state of `item` as a row shows it: `verified`, `unverified, 9d left`,
/// `expired`, `superseded` or `deleted`.
#[must_use]
pub fn state_label(item: &SeedMemoryItem, now: DateTime<Utc>) -> String {
    match item.state {
        SeedMemoryState::Verified => "verified".to_string(),
        SeedMemoryState::Unverified => unverified_label(item, now),
        SeedMemoryState::Superseded => "superseded".to_string(),
        SeedMemoryState::DeletedStub => "deleted".to_string(),
    }
}

/// A project the terminal knows by name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnownProject {
    pub id: Uuid,
    pub name: String,
}

/// The projects of a project list, each by its id and name.
#[must_use]
pub fn known_projects(projects: &[rsi_common::types::Project]) -> Vec<KnownProject> {
    projects
        .iter()
        .map(|project| KnownProject {
            id: project.id,
            name: project.name.clone(),
        })
        .collect()
}

/// The name of the project `id` among `projects`.
fn project_name(projects: &[KnownProject], id: Uuid) -> Option<&str> {
    projects
        .iter()
        .find(|project| project.id == id)
        .map(|project| project.name.as_str())
}

/// The scope of `item` as a row shows it: `personal`, the project's name, or
/// the first eight characters of a project id the terminal does not know.
#[must_use]
pub fn scope_label(item: &SeedMemoryItem, projects: &[KnownProject]) -> String {
    if item.scope_kind == SeedMemoryScopeKind::Personal {
        return "personal".to_string();
    }
    let Some(id) = item.scope_project_id else {
        return "project".to_string();
    };
    match project_name(projects, id) {
        Some(name) => name.to_string(),
        None => short_id(id),
    }
}

/// The scope of `item` in full: `personal`, or the project's name with its id.
fn scope_in_full(item: &SeedMemoryItem, projects: &[KnownProject]) -> String {
    if item.scope_kind == SeedMemoryScopeKind::Personal {
        return "personal".to_string();
    }
    let Some(id) = item.scope_project_id else {
        return "project".to_string();
    };
    match project_name(projects, id) {
        Some(name) => format!("project {name} ({id})"),
        None => format!("project {id}"),
    }
}

/// The first line of `text` in at most `max_chars` characters. A text that is
/// longer, or that has more lines, ends with `…`.
#[must_use]
pub fn first_line(text: &str, max_chars: usize) -> String {
    let mut lines = text.lines();
    let first = lines.next().unwrap_or_default();
    let more_lines = lines.next().is_some();
    let length = first.chars().count();
    if length <= max_chars && !more_lines {
        return first.to_string();
    }
    let kept = max_chars.saturating_sub(1).min(length);
    let mut cut: String = first.chars().take(kept).collect();
    cut.push('…');
    cut
}

/// Who wrote `item`: the operator, or an agent with its model and session.
fn written_by(item: &SeedMemoryItem) -> String {
    if item.author_kind == SeedMemoryAuthorKind::Operator {
        return "operator".to_string();
    }
    let mut parts = vec!["agent".to_string()];
    if let Some(model) = &item.author_model {
        parts.push(format!("model {model}"));
    }
    if let Some(session) = item.author_session_id {
        parts.push(format!("session {session}"));
    }
    parts.join(", ")
}

/// Where `item` was taken from: the session, the event and the bytes, each
/// when the daemon gave it.
fn source_of(item: &SeedMemoryItem) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(session) = item.source_session_id {
        parts.push(format!("session {session}"));
    }
    if let Some(event) = item.source_event_sequence {
        parts.push(format!("event {event}"));
    }
    if let (Some(start), Some(end)) = (item.source_byte_start, item.source_byte_end) {
        parts.push(format!("bytes {start} to {end}"));
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.join(", "))
}

/// Every field of `item` that is set, the text apart, as a name and a value.
/// `state` is the state as the caller words it. Times are as the daemon gave
/// them.
#[must_use]
pub fn field_lines(
    item: &SeedMemoryItem,
    state: &str,
    projects: &[KnownProject],
) -> Vec<(&'static str, String)> {
    let mut fields = vec![
        ("id", item.id.to_string()),
        ("kind", item.kind.as_str().to_string()),
        ("state", state.to_string()),
        ("scope", scope_in_full(item, projects)),
        ("written by", written_by(item)),
    ];
    let optional = [
        ("source", source_of(item)),
        ("verified by", item.verified_by.clone()),
        ("verified how", item.verified_how.clone()),
        ("verified at", item.verified_at.clone()),
        ("created", Some(item.created_at.clone())),
        ("expires", item.expires_at.clone()),
        (
            "superseded by",
            item.superseded_by_id.map(|id| id.to_string()),
        ),
        ("deleted at", item.deleted_at.clone()),
    ];
    for (name, value) in optional {
        if let Some(value) = value {
            fields.push((name, value));
        }
    }
    fields
}

/// Whether `item` can be corrected: the daemon replaces only an item that is
/// verified or unverified.
#[must_use]
pub fn is_active(item: &SeedMemoryItem) -> bool {
    matches!(
        item.state,
        SeedMemoryState::Verified | SeedMemoryState::Unverified
    )
}

/// The list request for a scope, a kind and whether the history is wanted.
/// Without the history the daemon's defaults apply: no expired, superseded or
/// deleted item. The daemon's limit is left to the daemon unless `limit` is
/// given.
#[must_use]
pub fn list_params(
    scope: Option<SeedMemoryScope>,
    kind: Option<SeedMemoryKind>,
    history: bool,
    limit: Option<usize>,
) -> SeedMemoryListParams {
    SeedMemoryListParams {
        scope,
        kinds: kind.map(|kind| vec![kind]),
        include_expired: history,
        include_superseded: history,
        include_deleted_stubs: history,
        limit,
    }
}

/// The item among `items` that `name` names: its full id, or a prefix of the
/// id that fits exactly one item.
///
/// # Errors
///
/// A sentence for the operator when `name` fits no item or several.
pub fn pick_item<'a>(
    items: &'a [SeedMemoryItem],
    name: &str,
) -> Result<&'a SeedMemoryItem, String> {
    let name = name.trim().to_ascii_lowercase();
    let matches: Vec<&SeedMemoryItem> = items
        .iter()
        .filter(|item| !name.is_empty() && item.id.to_string().starts_with(&name))
        .collect();
    match matches.as_slice() {
        [one] => Ok(one),
        [] => Err(format!(
            "no memory item matches `{name}` (`seed memory list --all` lists them)"
        )),
        _ => Err(format!(
            "`{name}` matches more than one memory item; use more of the id"
        )),
    }
}

/// A failure of a memory request as the operator reads it. A refusal of the
/// daemon is its code and its words; the daemon's message already starts with
/// the code, so it is shown as it is. Anything else is the client's own line.
#[must_use]
pub fn refusal_line(error: &crate::client::ClientError) -> String {
    let crate::client::ClientError::Rpc { message, .. } = error else {
        return error.to_string();
    };
    let Some(code) = error.data_code() else {
        return error.to_string();
    };
    if message.starts_with(code) {
        return message.clone();
    }
    format!("{code}: {message}")
}

#[cfg(test)]
pub(crate) mod fixtures {
    use super::*;

    /// A verified operator item of the personal layer, created at a fixed
    /// time, with `id` and `text`.
    pub(crate) fn item(id: u128, kind: SeedMemoryKind, text: &str) -> SeedMemoryItem {
        SeedMemoryItem {
            id: Uuid::from_u128(id),
            scope_kind: SeedMemoryScopeKind::Personal,
            scope_project_id: None,
            kind,
            text: text.to_string(),
            author_kind: SeedMemoryAuthorKind::Operator,
            author_session_id: None,
            author_model: None,
            source_session_id: None,
            source_event_sequence: None,
            source_byte_start: None,
            source_byte_end: None,
            state: SeedMemoryState::Verified,
            verified_by: Some("operator".to_string()),
            verified_how: Some("operator_direct".to_string()),
            verified_at: Some("2026-12-20T10:00:00.000000000Z".to_string()),
            created_at: "2026-12-20T10:00:00.000000000Z".to_string(),
            expires_at: None,
            superseded_by_id: None,
            deleted_at: None,
        }
    }

    /// An unverified item an agent wrote, with a source, that expires at
    /// `expires_at`.
    pub(crate) fn agent_item(
        id: u128,
        kind: SeedMemoryKind,
        text: &str,
        expires_at: &str,
    ) -> SeedMemoryItem {
        SeedMemoryItem {
            author_kind: SeedMemoryAuthorKind::Agent,
            author_session_id: Some(Uuid::from_u128(0xA11CE)),
            author_model: Some("fable-test".to_string()),
            source_session_id: Some(Uuid::from_u128(0xA11CE)),
            source_event_sequence: Some(12),
            source_byte_start: Some(40),
            source_byte_end: Some(88),
            state: SeedMemoryState::Unverified,
            verified_by: None,
            verified_how: None,
            verified_at: None,
            expires_at: Some(expires_at.to_string()),
            ..item(id, kind, text)
        }
    }

    /// The project one fixture item belongs to.
    pub(crate) const PROJECT: Uuid = Uuid::from_u128(0xBEEF);

    /// One item of each kind and each state, newest first: a verified fact
    /// of two lines, an unverified decision of the project with nine days
    /// left, an expired obligation, a superseded fact and a deleted decision.
    pub(crate) fn one_of_each() -> Vec<SeedMemoryItem> {
        let fact = item(
            0x1111_aaaa << 96,
            SeedMemoryKind::Fact,
            "The build runs on the hub.\nNever on the laptop.",
        );
        let mut decision = agent_item(
            0x2222_bbbb << 96,
            SeedMemoryKind::Decision,
            "Ship the terminal first",
            "2027-01-03T12:00:00Z",
        );
        decision.scope_kind = SeedMemoryScopeKind::Project;
        decision.scope_project_id = Some(PROJECT);
        let obligation = agent_item(
            0x3333_cccc << 96,
            SeedMemoryKind::Obligation,
            "Answer the hub by Friday",
            "2026-12-24T00:00:00Z",
        );
        let mut superseded = item(
            0x4444_dddd << 96,
            SeedMemoryKind::Fact,
            "The build runs on the laptop.",
        );
        superseded.state = SeedMemoryState::Superseded;
        superseded.superseded_by_id = Some(fact.id);
        let mut deleted = item(0x5555_eeee << 96, SeedMemoryKind::Decision, "");
        deleted.state = SeedMemoryState::DeletedStub;
        deleted.verified_how = None;
        deleted.deleted_at = Some("2026-12-22T09:00:00.000000000Z".to_string());
        vec![fact, decision, obligation, superseded, deleted]
    }

    /// The time the fixtures are read at.
    pub(crate) fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-25T10:00:00Z")
            .expect("a time")
            .with_timezone(&Utc)
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::{agent_item, item, now};
    use super::*;

    #[test]
    fn a_state_reads_verified_unverified_with_its_time_expired_superseded_or_deleted() {
        let verified = item(1, SeedMemoryKind::Fact, "a");
        assert_eq!(state_label(&verified, now()), "verified");

        let nine_days = agent_item(2, SeedMemoryKind::Fact, "a", "2027-01-03T12:00:00Z");
        assert_eq!(state_label(&nine_days, now()), "unverified, 9d left");
        let five_hours = agent_item(3, SeedMemoryKind::Fact, "a", "2026-12-25T15:30:00Z");
        assert_eq!(state_label(&five_hours, now()), "unverified, 5h left");
        let minutes = agent_item(4, SeedMemoryKind::Fact, "a", "2026-12-25T10:20:00Z");
        assert_eq!(state_label(&minutes, now()), "unverified, under 1h left");

        let past = agent_item(5, SeedMemoryKind::Fact, "a", "2026-12-25T10:00:00Z");
        assert_eq!(state_label(&past, now()), "expired");
        assert!(is_expired(&past, now()));
        assert!(!is_expired(&nine_days, now()));

        let mut no_time = agent_item(6, SeedMemoryKind::Fact, "a", "x");
        no_time.expires_at = None;
        assert_eq!(state_label(&no_time, now()), "unverified");

        let mut superseded = item(7, SeedMemoryKind::Fact, "a");
        superseded.state = SeedMemoryState::Superseded;
        assert_eq!(state_label(&superseded, now()), "superseded");
        let mut deleted = item(8, SeedMemoryKind::Fact, "");
        deleted.state = SeedMemoryState::DeletedStub;
        assert_eq!(state_label(&deleted, now()), "deleted");
        assert!(is_active(&verified) && is_active(&past));
        assert!(!is_active(&superseded) && !is_active(&deleted));
    }

    #[test]
    fn a_scope_is_personal_the_projects_name_or_the_start_of_an_unknown_id() {
        let project = Uuid::from_u128(0xBEEF);
        let projects = [KnownProject {
            id: project,
            name: "seedling".to_string(),
        }];
        let personal = item(1, SeedMemoryKind::Fact, "a");
        assert_eq!(scope_label(&personal, &projects), "personal");
        let mut known = item(2, SeedMemoryKind::Fact, "a");
        known.scope_kind = SeedMemoryScopeKind::Project;
        known.scope_project_id = Some(project);
        assert_eq!(scope_label(&known, &projects), "seedling");
        assert_eq!(scope_label(&known, &[]), "00000000");
        let mut other = known.clone();
        other.scope_project_id = Some(Uuid::from_u128(0xABCD_EF01 << 96));
        assert_eq!(scope_label(&other, &projects), "abcdef01");
    }

    #[test]
    fn a_first_line_is_cut_with_a_mark_when_it_is_long_or_more_lines_follow() {
        assert_eq!(first_line("short", 10), "short");
        assert_eq!(first_line("exactly ten", 11), "exactly ten");
        assert_eq!(first_line("a longer first line", 10), "a longer …");
        assert_eq!(first_line("one\ntwo", 10), "one…");
        assert_eq!(first_line("", 10), "");
        assert_eq!(first_line("ten chars!\nmore", 10), "ten chars…");
    }

    #[test]
    fn the_fields_of_an_item_are_those_that_are_set() {
        let operator = item(1, SeedMemoryKind::Decision, "a");
        let names: Vec<&str> = field_lines(&operator, "verified", &[])
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(
            names,
            [
                "id",
                "kind",
                "state",
                "scope",
                "written by",
                "verified by",
                "verified how",
                "verified at",
                "created"
            ]
        );

        let agent = agent_item(2, SeedMemoryKind::Fact, "a", "2027-01-03T12:00:00Z");
        let fields = field_lines(&agent, "unverified, 9d left", &[]);
        let value = |name: &str| {
            fields
                .iter()
                .find(|(field, _)| *field == name)
                .map(|(_, value)| value.clone())
        };
        assert_eq!(
            value("written by").as_deref(),
            Some("agent, model fable-test, session 00000000-0000-0000-0000-0000000a11ce")
        );
        assert_eq!(
            value("source").as_deref(),
            Some("session 00000000-0000-0000-0000-0000000a11ce, event 12, bytes 40 to 88")
        );
        assert_eq!(value("expires").as_deref(), Some("2027-01-03T12:00:00Z"));
        assert_eq!(value("state").as_deref(), Some("unverified, 9d left"));
        assert_eq!(value("verified by"), None);
        assert_eq!(value("deleted at"), None);
    }

    #[test]
    fn an_id_names_one_item_in_full_or_by_a_prefix_that_fits_only_it() {
        let items = [
            item(0x1111_0000 << 96, SeedMemoryKind::Fact, "a"),
            item(0x1111_2222 << 96, SeedMemoryKind::Fact, "b"),
            item(0x3333_0000 << 96, SeedMemoryKind::Fact, "c"),
        ];
        assert_eq!(
            pick_item(&items, "3333").map(|item| item.id),
            Ok(items[2].id)
        );
        assert_eq!(
            pick_item(&items, &items[0].id.to_string()).map(|item| item.id),
            Ok(items[0].id)
        );
        assert_eq!(
            pick_item(&items, " 11112 ").map(|item| item.id),
            Ok(items[1].id)
        );
        assert_eq!(
            pick_item(&items, "1111").map(|item| item.id),
            Err("`1111` matches more than one memory item; use more of the id".to_string())
        );
        assert_eq!(
            pick_item(&items, "9").map(|item| item.id),
            Err("no memory item matches `9` (`seed memory list --all` lists them)".to_string())
        );
        assert!(pick_item(&items, "").is_err());
    }

    #[test]
    fn a_refusal_is_the_daemons_code_and_words_once() {
        let refusal = crate::client::ClientError::Rpc {
            code: -32602,
            message: "memory_text_invalid: memory text must not be blank".to_string(),
            data: Some(serde_json::json!({
                "code": "memory_text_invalid",
                "detail": "memory text must not be blank",
            })),
        };
        assert_eq!(
            refusal_line(&refusal),
            "memory_text_invalid: memory text must not be blank"
        );
        let bare = crate::client::ClientError::Rpc {
            code: -32602,
            message: "the store is busy".to_string(),
            data: Some(serde_json::json!({"code": "store_busy"})),
        };
        assert_eq!(refusal_line(&bare), "store_busy: the store is busy");
        assert_eq!(
            refusal_line(&crate::client::ClientError::ConnectionClosed),
            "Connection closed by daemon"
        );
    }
}
