//! A stable reveal (#7509): tools deferred behind search, and the order in which
//! hidden tools (deferred, or scoped out by role, #7508) were revealed.
//!
//! A reveal never reorders the tools already advertised: the advertised list is
//! every never-hidden tool in registration order, then each revealed tool in the
//! order it was revealed. The list before a reveal is therefore a prefix of the
//! list after it, so the provider's prompt cache over the tools stays whole.
//!
//! A relaunch (one per turn) builds a new registry; [`transcript_reveals`] reads
//! the reveals back from the conversation history in their original order, so a
//! tool the transcript already used stays callable and the order is unchanged.
//! [`stored_reveals`] reads them from the stored event log instead, which a
//! compaction never shortens (#7523): a search result the compacted transcript
//! dropped still restores its reveal, called or not.
//!
//! The deferred catalog holds any tool (#7523): MCP tools, which are refused
//! until revealed, and hidden control tools, which stay callable while hidden
//! because the daemon, not the tool list, decides every control call.

use crate::types::{ChatMessage, MessageRole};
use rsi_common::types::{ConversationEvent, EventType};
use std::collections::{BTreeMap, HashMap, HashSet};

/// The search tool whose successful results reveal the tools they name.
pub const TOOL_SEARCH: &str = "tool_search";

/// The deferred tools of one launch, their search entries and the reveal order.
#[derive(Debug, Default)]
pub struct ToolReveal {
    deferred: HashSet<String>,
    /// Deferred tools a call may reach before a reveal (control tools).
    callable: HashSet<String>,
    /// `(server_id, name, description)` of every searchable deferred tool.
    entries: Vec<(String, String, String)>,
    order: Vec<String>,
    revealed: HashSet<String>,
    /// #7517: the start of each server's instructions, for the search directory.
    server_notes: BTreeMap<String, String>,
    /// #7517: counts every change to the search entries, so a search over a
    /// catalog that changed after launch rebuilds its index.
    revision: u64,
    bridge: bool,
    // #7517: whether the session's tools hold `tool_search`; `defer` keeps it.
    search_offered: bool,
}

impl ToolReveal {
    /// Defer `names` behind search; forgets every earlier deferral, search
    /// entry and reveal.
    pub fn defer(&mut self, names: impl IntoIterator<Item = String>) {
        self.deferred = names.into_iter().collect();
        self.callable.clear();
        self.entries.clear();
        self.order.clear();
        self.revealed.clear();
        self.server_notes.clear();
        self.revision += 1;
    }

    /// Add searchable deferred tools `(server_id, name, description)`, keeping
    /// every earlier deferral and reveal. With `callable`, a call to one of them
    /// before a reveal still runs instead of being refused.
    pub fn defer_searchable(
        &mut self,
        entries: impl IntoIterator<Item = (String, String, String)>,
        callable: bool,
    ) {
        for (server_id, name, description) in entries {
            self.deferred.insert(name.clone());
            if callable {
                self.callable.insert(name.clone());
            } else {
                self.callable.remove(&name);
            }
            self.entries.retain(|entry| entry.1 != name);
            self.entries.push((server_id, name, description));
        }
        self.revision += 1;
    }

    pub fn enable_bridge(&mut self) {
        self.bridge = true;
        self.revision += 1;
    }

    #[must_use]
    pub fn bridges(&self) -> bool {
        self.bridge
    }

    #[must_use]
    pub fn is_bridged(&self, name: &str) -> bool {
        self.bridge && self.deferred.contains(name) && !self.callable.contains(name)
    }

    #[must_use]
    pub fn has_refused_deferral(&self) -> bool {
        self.deferred
            .iter()
            .any(|name| !self.callable.contains(name))
    }

    /// The search entries of the deferred tools, in the order they were added.
    #[must_use]
    pub fn search_entries(&self) -> &[(String, String, String)] {
        &self.entries
    }

    /// #7517: stop search from returning `name` (its server no longer lists
    /// it). Its deferral and any reveal stay, so the advertised tools keep
    /// their order; the caller refuses the call.
    pub fn forget_searchable(&mut self, name: &str) {
        let before = self.entries.len();
        self.entries.retain(|entry| entry.1 != name);
        if self.entries.len() != before {
            self.revision += 1;
        }
    }

    // #8023: only a deferred tool comes back, with its deferral and reveal untouched.
    pub fn restore_searchable(&mut self, server_id: &str, name: &str, description: &str) -> bool {
        if !self.deferred.contains(name) || self.entries.iter().any(|entry| entry.1 == name) {
            return false;
        }
        self.entries.push((
            server_id.to_string(),
            name.to_string(),
            description.to_string(),
        ));
        self.revision += 1;
        true
    }

    /// #7517: how many times the search entries changed.
    #[must_use]
    pub fn revision(&self) -> u64 {
        self.revision
    }

    // #7517: recorded when `tool_search` joins the session's tools.
    pub fn note_search_tool(&mut self) {
        self.search_offered = true;
    }

    // #7517: a late tool on a session without `tool_search` needs one added behind it.
    #[must_use]
    pub fn search_offered(&self) -> bool {
        self.search_offered
    }

    /// #7517: record the start of `server_id`'s instructions (see
    /// [`crate::tool_search::server_note`]) for the search directory.
    pub fn note_server(&mut self, server_id: &str, note: String) {
        self.server_notes.insert(server_id.to_string(), note);
    }

    /// #7517: the recorded server notes by server id.
    #[must_use]
    pub fn server_notes(&self) -> &BTreeMap<String, String> {
        &self.server_notes
    }

    /// Whether `name` is deferred and not yet revealed.
    #[must_use]
    pub fn is_hidden(&self, name: &str) -> bool {
        self.deferred.contains(name) && !self.revealed.contains(name)
    }

    /// Whether a call to `name` is refused until a search reveals it: a hidden
    /// tool that is not callable while hidden.
    #[must_use]
    pub fn refuses_call(&self, name: &str) -> bool {
        self.is_hidden(name) && !self.callable.contains(name)
    }

    /// Reveal a deferred tool (an MCP tool, or a control tool deferred or
    /// scoped out by role): it is placed after the tools already advertised.
    /// Returns whether the advertised list changed; a tool that is not
    /// deferred, or already revealed, changes nothing.
    pub fn reveal(&mut self, name: &str) -> bool {
        if !self.deferred.contains(name)
            || self.is_bridged(name)
            || !self.revealed.insert(name.to_string())
        {
            return false;
        }
        self.order.push(name.to_string());
        true
    }

    /// The names of `registration` a call reaches now (#7518): those `permitted`
    /// admits, minus hidden tools refused until a reveal. Hidden control tools
    /// stay, so an unknown-tool hint can still name them.
    #[must_use]
    pub fn reachable(
        &self,
        registration: &[String],
        permitted: impl Fn(&str) -> bool,
    ) -> Vec<String> {
        registration
            .iter()
            .filter(|name| permitted(name) && !self.refuses_call(name))
            .cloned()
            .collect()
    }

    /// The search server of a hidden, searchable tool (#7518): which kind of
    /// deferred tool it is, for example a control tool the roles permit.
    #[must_use]
    pub fn hidden_server(&self, name: &str) -> Option<&str> {
        if !self.is_hidden(name) {
            return None;
        }
        self.entries
            .iter()
            .find(|entry| entry.1 == name)
            .map(|entry| entry.0.as_str())
    }

    /// The tools revealed so far, in reveal order.
    #[must_use]
    pub fn revealed(&self) -> &[String] {
        &self.order
    }

    /// `registration` arranged for advertising: never-revealed tools in
    /// registration order, then revealed tools in reveal order. A revealed name
    /// that is not registered is skipped; the caller still filters by policy.
    #[must_use]
    pub fn arrange<'a>(&self, registration: &'a [String]) -> Vec<&'a String> {
        let mut arranged: Vec<&String> = registration
            .iter()
            .filter(|name| !self.revealed.contains(name.as_str()))
            .collect();
        arranged.extend(
            self.order
                .iter()
                .filter_map(|name| registration.iter().find(|known| *known == name)),
        );
        arranged
    }

    /// #7536: `registration` arranged for a route that loads deferred tools
    /// itself: every never-deferred tool in registration order, then every
    /// deferred tool in registration order, each with whether it is deferred.
    /// A reveal changes nothing here: a revealed tool stays deferred and the
    /// route expands it from the `tool_reference` its search result carries, so
    /// the list is the same before and after a reveal and on every relaunch.
    #[must_use]
    pub fn arrange_deferring<'a>(&self, registration: &'a [String]) -> Vec<(&'a String, bool)> {
        let (loaded, deferred): (Vec<&String>, Vec<&String>) = registration
            .iter()
            .partition(|name| !self.deferred.contains(name.as_str()));
        loaded
            .into_iter()
            .map(|name| (name, false))
            .chain(deferred.into_iter().map(|name| (name, true)))
            .collect()
    }
}

/// The tools the transcript revealed, in reveal order: each successful tool
/// result in history order names its tool, and a successful `tool_search`
/// result also names every tool it returned. Duplicates are kept out.
#[must_use]
pub fn transcript_reveals(history: &[ChatMessage]) -> Vec<String> {
    let mut calls: HashMap<&str, &str> = HashMap::new();
    let mut reveals: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut push = |name: &str, reveals: &mut Vec<String>| {
        if seen.insert(name.to_string()) {
            reveals.push(name.to_string());
        }
    };
    for message in history {
        for call in message.tool_calls.iter().filter(|call| !call.hosted) {
            calls.insert(call.id.as_str(), call.name.as_str());
        }
        if message.role != MessageRole::Tool || message.is_error {
            continue;
        }
        let Some(name) = message
            .tool_call_id
            .as_deref()
            .and_then(|id| calls.get(id).copied())
        else {
            continue;
        };
        if name == TOOL_SEARCH {
            for found in search_result_names(&message.content) {
                push(&found, &mut reveals);
            }
        } else {
            push(name, &mut reveals);
        }
    }
    reveals
}

/// The tools the stored event log revealed, in reveal order: the
/// [`transcript_reveals`] of the whole stored history, with every compaction
/// boundary skipped so nothing a compaction dropped is lost (#7523).
#[must_use]
pub fn stored_reveals(events: &[ConversationEvent]) -> Vec<String> {
    let uncompacted: Vec<ConversationEvent> = events
        .iter()
        .filter(|event| event.event_type != EventType::Compressed)
        .cloned()
        .collect();
    transcript_reveals(&crate::history::rebuild_history(&uncompacted))
}

/// Most reveals one compaction carries forward (#7541); the newest win.
pub const MAX_CARRIED_REVEALS: usize = 16;
/// Id prefix of the search exchange a compaction carries reveals in (#7541).
pub const CARRIED_REVEALS_ID_PREFIX: &str = "harness-reveals-";

/// #7541: the search exchange a compaction keeps in place of the `tool_search`
/// results it drops. On a route that loads deferred tools itself (#7536) a
/// revealed tool's definition stays in context only while a search result
/// naming it does (the result's `tool_reference`), and the tool list never
/// changes; so without this a compaction would leave the model a declared but
/// unloaded tool it already found, and it would search again.
///
/// The exchange is one `tool_search` call and its successful result, listing
/// each result entry the `dropped` messages' searches returned and no search in
/// `kept` returns again, verbatim (newest [`MAX_CARRIED_REVEALS`]). The wire
/// adds a `tool_reference` per entry exactly as for a real search, and
/// [`transcript_reveals`] reads it back, so a route that advertises reveals
/// keeps them too. Only the history decides it, so the live compaction and
/// the persisted rebuild produce the same exchange, and it stays in place
/// until the next compaction drops it and carries its entries again. `None`
/// when nothing would be lost.
#[must_use]
pub fn carried_reveals(
    history: &[ChatMessage],
    dropped: &[usize],
    kept: std::ops::Range<usize>,
) -> Option<[ChatMessage; 2]> {
    let searches: HashSet<&str> = history
        .iter()
        .flat_map(|message| message.tool_calls.iter())
        .filter(|call| !call.hosted && call.name == TOOL_SEARCH)
        .map(|call| call.id.as_str())
        .collect();
    let entries_of = |message: &ChatMessage| -> Vec<serde_json::Value> {
        let answered_search = message.role == MessageRole::Tool
            && !message.is_error
            && message
                .tool_call_id
                .as_deref()
                .is_some_and(|id| searches.contains(id));
        if !answered_search {
            return Vec::new();
        }
        serde_json::from_str::<serde_json::Value>(&message.content)
            .ok()
            .and_then(|value| value.get("results").and_then(|r| r.as_array()).cloned())
            .unwrap_or_default()
            .into_iter()
            .filter(|entry| entry.get("name").and_then(|n| n.as_str()).is_some())
            .collect()
    };
    let name_of = |entry: &serde_json::Value| entry["name"].as_str().unwrap_or("").to_string();
    let kept_end = kept.end.min(history.len());
    let still_loaded: HashSet<String> = history[kept.start.min(kept_end)..kept_end]
        .iter()
        .flat_map(entries_of)
        .map(|entry| name_of(&entry))
        .collect();
    // Each name once, at its newest position, with its newest entry.
    let mut newest: HashMap<String, (usize, serde_json::Value)> = HashMap::new();
    let mut position = 0;
    for &index in dropped {
        let Some(message) = history.get(index) else {
            continue;
        };
        for entry in entries_of(message) {
            let name = name_of(&entry);
            if !still_loaded.contains(&name) {
                newest.insert(name, (position, entry));
            }
            position += 1;
        }
    }
    if newest.is_empty() {
        return None;
    }
    let mut chosen: Vec<(usize, serde_json::Value)> = newest.into_values().collect();
    chosen.sort_by_key(|(position, _)| std::cmp::Reverse(*position));
    chosen.truncate(MAX_CARRIED_REVEALS);
    chosen.sort_by_key(|(position, _)| *position);
    let entries: Vec<serde_json::Value> = chosen.into_iter().map(|(_, entry)| entry).collect();
    let names: Vec<String> = entries.iter().map(name_of).collect();
    let used: HashSet<&str> = history
        .iter()
        .flat_map(|message| message.tool_calls.iter())
        .map(|call| call.id.as_str())
        .collect();
    let id = (0..)
        .map(|n| format!("{CARRIED_REVEALS_ID_PREFIX}{n}"))
        .find(|id| !used.contains(id.as_str()))
        .expect("an unused id");
    let mut call = ChatMessage::assistant("");
    call.tool_calls.push(crate::types::ToolCall {
        id: id.clone(),
        name: TOOL_SEARCH.to_string(),
        arguments: serde_json::json!({"query": names.join(" ")}).to_string(),
        hosted: false,
        hosted_result: None,
    });
    let result = serde_json::json!({
        "results": entries,
        "omitted": 0,
        "note": "Tools found before the conversation was compacted, carried forward.",
    });
    Some([call, ChatMessage::tool_result(id, result.to_string())])
}

/// The tool names a successful `tool_search` result returned, in result order.
#[must_use]
pub fn search_result_names(content: &str) -> Vec<String> {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(content) else {
        return Vec::new();
    };
    value
        .get("results")
        .and_then(serde_json::Value::as_array)
        .map(|results| {
            results
                .iter()
                .filter_map(|result| result.get("name").and_then(serde_json::Value::as_str))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ToolCall;

    fn names(list: &[&String]) -> Vec<String> {
        list.iter().map(|name| (*name).clone()).collect()
    }

    fn registration() -> Vec<String> {
        [
            "read_file",
            "mcp__docs__a",
            "mcp__docs__b",
            "control_x",
            "tool_search",
        ]
        .map(str::to_string)
        .to_vec()
    }

    #[test]
    fn a_reveal_appends_and_never_reorders_the_advertised_front() {
        let mut reveal = ToolReveal::default();
        reveal.defer(["mcp__docs__a".to_string(), "mcp__docs__b".to_string()]);
        let registration = registration();
        let advertised = |reveal: &ToolReveal| -> Vec<String> {
            names(
                &reveal
                    .arrange(&registration)
                    .into_iter()
                    .filter(|name| !reveal.is_hidden(name) && name.as_str() != "control_x")
                    .collect::<Vec<_>>(),
            )
        };
        let before = advertised(&reveal);
        assert_eq!(before, ["read_file", "tool_search"]);
        assert!(reveal.reveal("mcp__docs__b"));
        assert!(
            !reveal.reveal("mcp__docs__b"),
            "a second reveal changes nothing"
        );
        assert!(
            !reveal.reveal("read_file"),
            "only a deferred tool is revealed"
        );
        let after = advertised(&reveal);
        assert_eq!(after, ["read_file", "tool_search", "mcp__docs__b"]);
        assert_eq!(after[..before.len()], before[..]);
        reveal.defer_searchable(
            [("rsi-control".into(), "control_x".into(), String::new())],
            true,
        );
        assert_eq!(reveal.hidden_server("control_x"), Some("rsi-control"));
        // #7518: a hidden control tool is still reachable; a hidden MCP tool is not.
        assert_eq!(
            reveal.reachable(&registration, |name| name != "read_file"),
            ["mcp__docs__b", "control_x", "tool_search"]
        );
        assert!(reveal.reveal("control_x"));
        assert_eq!(reveal.hidden_server("control_x"), None);
        assert!(reveal.reveal("mcp__docs__a"));
        assert_eq!(
            names(&reveal.arrange(&registration)),
            [
                "read_file",
                "tool_search",
                "mcp__docs__b",
                "control_x",
                "mcp__docs__a"
            ]
        );
        reveal.defer(Vec::new());
        assert!(reveal.revealed().is_empty());
    }

    #[test]
    fn the_transcript_gives_back_each_reveal_in_its_original_order() {
        let call = |id: &str, name: &str| ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: "{}".into(),
            hosted: false,
            hosted_result: None,
        };
        let mut assistant = ChatMessage::assistant("");
        assistant.tool_calls = vec![call("1", TOOL_SEARCH), call("2", "control_x")];
        let mut refused = ChatMessage::tool_result("3", "denied");
        refused.is_error = true;
        let mut later = ChatMessage::assistant("");
        later.tool_calls = vec![call("3", "control_y"), call("4", "mcp__docs__a")];
        let history = vec![
            ChatMessage::user("go"),
            assistant,
            ChatMessage::tool_result(
                "1",
                r#"{"results":[{"name":"mcp__docs__b","server_id":"docs","summary":"b"},{"name":"mcp__docs__a","server_id":"docs","summary":"a"}],"omitted":0}"#,
            ),
            ChatMessage::tool_result("2", "ok"),
            later,
            refused,
            ChatMessage::tool_result("4", "called"),
        ];
        assert_eq!(
            transcript_reveals(&history),
            ["mcp__docs__b", "mcp__docs__a", "control_x"]
        );
    }

    /// #7523: the deferred catalog holds any tool. A hidden control tool stays
    /// callable and searchable; a hidden MCP tool is refused until revealed;
    /// adding entries keeps earlier deferrals and reveals.
    #[test]
    fn the_deferred_catalog_holds_callable_and_refused_tools_7523() {
        let entry = |server: &str, name: &str| (server.into(), name.into(), format!("{name} doc"));
        let mut reveal = ToolReveal::default();
        reveal.defer(["mcp__docs__a".to_string()]);
        reveal.defer_searchable([entry("docs", "mcp__docs__a")], false);
        assert!(reveal.reveal("mcp__docs__a"));
        reveal.defer_searchable(
            [
                entry("rsi-control", "rsi_control_list_jobs"),
                entry("rsi-control-other-roles", "rsi_control_spawn"),
            ],
            true,
        );
        assert_eq!(reveal.revealed(), ["mcp__docs__a"]);
        assert!(reveal.is_hidden("rsi_control_list_jobs"));
        assert!(!reveal.refuses_call("rsi_control_list_jobs"));
        assert!(!reveal.refuses_call("rsi_control_spawn"));
        reveal.defer_searchable([entry("docs", "mcp__docs__b")], false);
        assert!(reveal.refuses_call("mcp__docs__b"));
        let names: Vec<&str> = reveal
            .search_entries()
            .iter()
            .map(|entry| entry.1.as_str())
            .collect();
        assert_eq!(
            names,
            [
                "mcp__docs__a",
                "rsi_control_list_jobs",
                "rsi_control_spawn",
                "mcp__docs__b"
            ]
        );
        assert!(reveal.reveal("rsi_control_spawn"));
        assert!(!reveal.is_hidden("rsi_control_spawn"));
    }

    /// #7536: the deferring arrangement keeps every tool, puts the deferred
    /// ones last, and is the same before and after a reveal.
    #[test]
    fn the_deferring_arrangement_is_unchanged_by_a_reveal_7536() {
        let registration = registration();
        let mut reveal = ToolReveal::default();
        reveal.defer(["mcp__docs__a".to_string(), "mcp__docs__b".to_string()]);
        reveal.defer_searchable(
            [("rsi-control".into(), "control_x".into(), String::new())],
            true,
        );
        let arranged = |reveal: &ToolReveal| -> Vec<(String, bool)> {
            reveal
                .arrange_deferring(&registration)
                .into_iter()
                .map(|(name, deferred)| (name.clone(), deferred))
                .collect()
        };
        let before = arranged(&reveal);
        let expected = [
            ("read_file", false),
            ("tool_search", false),
            ("mcp__docs__a", true),
            ("mcp__docs__b", true),
            ("control_x", true),
        ]
        .map(|(name, deferred)| (name.to_string(), deferred));
        assert_eq!(before, expected);
        assert!(reveal.reveal("control_x"));
        assert!(reveal.reveal("mcp__docs__a"));
        assert_eq!(arranged(&reveal), before);
        assert!(!reveal.refuses_call("mcp__docs__a"));
        assert!(reveal.refuses_call("mcp__docs__b"));
    }

    /// #7517: a tool its server stops listing leaves search but keeps its place
    /// among the advertised tools; a tool added later is hidden until a search
    /// reveals it, and then follows everything advertised before it.
    #[test]
    fn a_changed_catalog_never_moves_an_advertised_tool_7517() {
        let entry = |name: &str| ("docs".to_string(), name.to_string(), String::new());
        let mut registration = registration();
        let mut reveal = ToolReveal::default();
        reveal.defer(Vec::new());
        let launched = reveal.revision();
        reveal.defer_searchable([entry("mcp__docs__a"), entry("mcp__docs__b")], false);
        assert!(reveal.reveal("mcp__docs__a"));
        let advertised = |reveal: &ToolReveal, registration: &[String]| -> Vec<String> {
            (reveal.arrange(registration).into_iter())
                .filter(|name| !reveal.is_hidden(name))
                .cloned()
                .collect()
        };
        let before = advertised(&reveal, &registration);
        assert_eq!(before.last().map(String::as_str), Some("mcp__docs__a"));

        let revision = reveal.revision();
        assert!(revision > launched);
        reveal.forget_searchable("mcp__docs__a");
        reveal.forget_searchable("mcp__docs__never_there");
        assert_eq!(reveal.revision(), revision + 1);
        assert_eq!(reveal.search_entries().len(), 1);
        assert_eq!(advertised(&reveal, &registration), before);

        registration.push("mcp__docs__late".to_string());
        reveal.defer_searchable([entry("mcp__docs__late")], false);
        assert!(reveal.refuses_call("mcp__docs__late"));
        assert_eq!(advertised(&reveal, &registration), before);
        assert!(reveal.reveal("mcp__docs__late"));
        let after = advertised(&reveal, &registration);
        assert_eq!(after[..before.len()], before[..]);
        assert_eq!(after.last().map(String::as_str), Some("mcp__docs__late"));

        reveal.note_server("docs", "Product docs".to_string());
        assert_eq!(reveal.server_notes()["docs"], "Product docs");
        assert!(!reveal.search_offered());
        reveal.note_search_tool();
        reveal.defer(Vec::new());
        assert!(reveal.server_notes().is_empty());
        assert!(reveal.search_offered(), "the tool stays registered");
    }

    /// #8023: a restored deferred tool keeps its reveal; a plain tool stays unhidden.
    #[test]
    fn a_restored_tool_is_searchable_again_without_moving_the_reveal_8023() {
        let mut reveal = ToolReveal::default();
        reveal.defer(Vec::new());
        let entry = (
            "docs".to_string(),
            "mcp__docs__a".to_string(),
            String::new(),
        );
        reveal.defer_searchable([entry], false);
        assert!(reveal.reveal("mcp__docs__a"));
        assert!(!reveal.restore_searchable("docs", "mcp__docs__a", "A"));

        reveal.forget_searchable("mcp__docs__a");
        assert!(reveal.search_entries().is_empty());
        assert!(reveal.restore_searchable("docs", "mcp__docs__a", "A"));
        assert_eq!(reveal.search_entries().len(), 1);
        assert_eq!(reveal.revealed(), ["mcp__docs__a"]);

        assert!(!reveal.restore_searchable("docs", "mcp__docs__plain", "P"));
        assert!(!reveal.is_hidden("mcp__docs__plain"));
        assert_eq!(reveal.search_entries().len(), 1);
    }

    /// #7523 (review #7534): a compaction that drops a search result from the
    /// transcript does not drop its reveal from the stored log, even for a tool
    /// that was never called.
    #[test]
    fn a_compaction_keeps_the_stored_reveals_7523() {
        use rsi_common::types::Role;
        let session_id = uuid::Uuid::nil();
        let event = |sequence: i32, event_type: EventType, content: &str| ConversationEvent {
            id: 0,
            session_id,
            sequence,
            event_type,
            role: None,
            content: content.into(),
            tool_name: None,
            tool_input: None,
            created_at: chrono::Utc::now(),
            offload_id: None,
            tool_use_id: None,
            metadata: None,
        };
        let mut task = event(1, EventType::Message, "go");
        task.role = Some(Role::User);
        let mut search = event(2, EventType::ToolUse, "");
        search.tool_name = Some(TOOL_SEARCH.into());
        search.tool_use_id = Some("s1".into());
        let mut found = event(
            3,
            EventType::ToolResult,
            r#"{"results":[{"name":"rsi_control_list_jobs","server_id":"rsi-control","summary":"x"}],"omitted":0}"#,
        );
        found.tool_use_id = Some("s1".into());
        let mut later = event(4, EventType::Message, "next");
        later.role = Some(Role::User);
        let mut compaction = event(5, EventType::Compressed, "summary");
        compaction.metadata = Some(Box::new(serde_json::json!({"kept_messages": 1})));
        let events = vec![task, search, found, later, compaction];
        let compacted = crate::history::rebuild_history(&events);
        assert_eq!(stored_reveals(&events), ["rsi_control_list_jobs"]);
        // #7541: the compacted transcript carries the reveal forward as well.
        assert_eq!(transcript_reveals(&compacted), ["rsi_control_list_jobs"]);
    }

    fn found(names: &[&str]) -> String {
        let results: Vec<serde_json::Value> = names
            .iter()
            .map(|name| serde_json::json!({"name": name, "server_id": "docs", "summary": "s"}))
            .collect();
        serde_json::json!({"results": results, "omitted": 0}).to_string()
    }

    fn search_exchange(id: &str, names: &[&str]) -> [ChatMessage; 2] {
        let mut call = ChatMessage::assistant("");
        call.tool_calls = vec![ToolCall {
            id: id.into(),
            name: TOOL_SEARCH.into(),
            arguments: "{}".into(),
            hosted: false,
            hosted_result: None,
        }];
        [call, ChatMessage::tool_result(id, found(names))]
    }

    fn carried_names(exchange: &[ChatMessage; 2]) -> Vec<String> {
        assert_eq!(exchange[0].tool_calls[0].name, TOOL_SEARCH);
        assert_eq!(
            exchange[1].tool_call_id.as_deref(),
            Some(exchange[0].tool_calls[0].id.as_str())
        );
        search_result_names(&exchange[1].content)
    }

    /// #7541: only reveals the kept messages no longer load are carried, each
    /// once; failed searches and other tools' results carry nothing; at most
    /// the newest [`MAX_CARRIED_REVEALS`] are carried, in their order.
    #[test]
    fn a_compaction_carries_only_the_reveals_it_drops_7541() {
        let mut history = vec![ChatMessage::user("go")];
        history.extend(search_exchange("s1", &["mcp__docs__a", "mcp__docs__b"]));
        history.extend(search_exchange("s2", &["mcp__docs__a", "mcp__docs__c"]));
        history.extend(search_exchange("s3", &["mcp__docs__failed"]));
        history[6].is_error = true;
        let mut other = ChatMessage::assistant("");
        other.tool_calls = vec![ToolCall {
            id: "o1".into(),
            name: "read_file".into(),
            arguments: "{}".into(),
            hosted: false,
            hosted_result: None,
        }];
        history.extend([
            other,
            ChatMessage::tool_result("o1", found(&["mcp__docs__x"])),
        ]);
        history.extend(search_exchange("s4", &["mcp__docs__b"]));
        let dropped: Vec<usize> = (1..9).collect();
        let exchange = carried_reveals(&history, &dropped, 9..history.len()).unwrap();
        assert_eq!(carried_names(&exchange), ["mcp__docs__a", "mcp__docs__c"]);
        assert_eq!(exchange[0].tool_calls[0].id, "harness-reveals-0");

        // Nothing dropped is lost: no exchange.
        assert!(carried_reveals(&history, &[7, 8], 9..history.len()).is_none());

        let names: Vec<String> = (0..MAX_CARRIED_REVEALS + 4)
            .map(|n| format!("mcp__docs__t{n}"))
            .collect();
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let mut many = vec![ChatMessage::user("go")];
        many.extend(search_exchange("s1", &refs));
        let exchange = carried_reveals(&many, &[1, 2], 3..3).unwrap();
        assert_eq!(carried_names(&exchange), names[4..]);
    }

    /// #7541: a second compaction that drops the carried exchange carries its
    /// reveals again under a fresh id, with the newer reveals after them.
    #[test]
    fn a_repeated_compaction_carries_the_reveals_again_7541() {
        let mut history = vec![ChatMessage::user("go")];
        history.extend(search_exchange("s1", &["mcp__docs__a"]));
        history.push(ChatMessage::user("next"));
        crate::compaction::compact_in_place(
            &mut history,
            3,
            Some(ChatMessage::system("[Conversation summary: one]")),
        );
        assert_eq!(transcript_reveals(&history), ["mcp__docs__a"]);
        history.extend(search_exchange("s2", &["mcp__docs__b"]));
        history.push(ChatMessage::assistant("done"));
        history.push(ChatMessage::user("again"));
        let tail_start = history.len() - 1;
        crate::compaction::compact_in_place(
            &mut history,
            tail_start,
            Some(ChatMessage::system("[Conversation summary: two]")),
        );
        assert_eq!(
            transcript_reveals(&history),
            ["mcp__docs__a", "mcp__docs__b"]
        );
        let ids: Vec<&str> = history
            .iter()
            .flat_map(|message| &message.tool_calls)
            .map(|call| call.id.as_str())
            .collect();
        assert_eq!(ids, ["harness-reveals-1"]);
        let mut normalized = history.clone();
        assert_eq!(
            crate::normalize::normalize_history(&mut normalized),
            crate::normalize::RepairCount::default()
        );
    }
}
