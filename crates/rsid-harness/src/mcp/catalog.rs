//! One server's tool list across the re-lists of a launch (#7517).
//!
//! A server is listed when it connects, and again when it is restarted or
//! announces `notifications/tools/list_changed`. The first list is generation
//! 1; every re-list that differs is the next generation. The list a launch
//! started with never changes shape:
//!
//! - a tool that is no longer listed stays where it is and is refused when
//!   called ([`ServerCatalog::refusal`]), so the advertised front keeps its
//!   bytes;
//! - a new tool is appended after every known one, so the caller can offer it
//!   through search and advertise it after the tools already advertised;
//! - a tool whose definition changed keeps the definition the launch recorded
//!   (its [`fingerprint`]) and is flagged once, never silently replaced.

use serde_json::Value;
use sha2::{Digest, Sha256};

/// The fingerprint of one tool definition: SHA-256 over its name, description
/// and input schema, each length-prefixed so no two definitions share a
/// preimage.
#[must_use]
pub fn fingerprint(
    name: &str,
    description: Option<&str>,
    input_schema: Option<&Value>,
    read_only: bool,
) -> String {
    // #7517: a stored fingerprint must not depend on the order a server writes schema keys in.
    let schema = input_schema.map(|schema| {
        let mut sorted = schema.clone();
        sorted.sort_all_objects();
        sorted.to_string()
    });
    let mut digest = Sha256::new();
    digest.update([u8::from(read_only)]);
    for part in [Some(name), description, schema.as_deref()] {
        match part {
            Some(text) => {
                digest.update([1u8]);
                digest.update((text.len() as u64).to_be_bytes());
                digest.update(text.as_bytes());
            }
            None => digest.update([0u8]),
        }
    }
    hex::encode(digest.finalize())
}

// #1383: the removed names a catalog keeps to refuse; the oldest first-listed go first.
const MAX_REMOVED_NAMES: usize = 256;
const MAX_REMOVED_NAME_BYTES: usize = 32 * 1024;

#[derive(Debug, Clone)]
struct Entry {
    name: String,
    /// The definition recorded when the tool was first listed.
    fingerprint: String,
    /// The generation that first listed the tool.
    since: u64,
    listed: bool,
    /// The server now lists a different definition under this name.
    changed: bool,
    /// #7722: the bridge registered the tool; eviction never drops it.
    registered: bool,
}

/// What one re-list changed, by the server's own tool names in list order.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct CatalogDelta {
    /// The generation after this re-list.
    pub generation: u64,
    /// Listed for the first time: appended after every known tool.
    pub added: Vec<String>,
    /// No longer listed: refused when called.
    pub removed: Vec<String>,
    /// Listed again with the definition first recorded.
    pub restored: Vec<String>,
    /// Listed with a definition other than the one first recorded.
    pub changed: Vec<String>,
}

impl CatalogDelta {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.added.is_empty()
            && self.removed.is_empty()
            && self.restored.is_empty()
            && self.changed.is_empty()
    }
}

/// The tools one server has listed during a launch, in first-listed order.
#[derive(Debug, Clone)]
pub struct ServerCatalog {
    generation: u64,
    entries: Vec<Entry>,
}

impl ServerCatalog {
    /// Generation 1: the `(name, fingerprint)` pairs of the first list. A
    /// repeated name keeps its first definition.
    #[must_use]
    pub fn new(tools: impl IntoIterator<Item = (String, String)>) -> Self {
        let mut catalog = Self {
            generation: 1,
            entries: Vec::new(),
        };
        for (name, fingerprint) in tools {
            if catalog.entry(&name).is_none() {
                catalog.entries.push(Entry {
                    name,
                    fingerprint,
                    since: 1,
                    listed: true,
                    changed: false,
                    registered: false,
                });
            }
        }
        catalog
    }

    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Every tool the server has listed, in first-listed order, with the
    /// generation that first listed it.
    pub fn tools(&self) -> impl Iterator<Item = (&str, u64)> {
        self.entries
            .iter()
            .map(|entry| (entry.name.as_str(), entry.since))
    }

    /// #7722: the `(name, fingerprint)` the bridge registered from the current list; eviction never drops it, and the session's tool cap bounds the set.
    pub fn mark_registered(&mut self, tools: impl IntoIterator<Item = (String, String)>) {
        for (name, fingerprint) in tools {
            if let Some(entry) = self.entries.iter_mut().find(|entry| entry.name == name) {
                entry.registered = true;
                entry.changed = false;
                entry.fingerprint = fingerprint;
            }
        }
    }

    /// #7517: whether the server now lists `name` with exactly `fingerprint`, the definition a call dispatches to.
    #[must_use]
    pub fn offers(&self, name: &str, fingerprint: &str) -> bool {
        self.entry(name)
            .is_some_and(|entry| entry.listed && !entry.changed && entry.fingerprint == fingerprint)
    }

    fn entry(&self, name: &str) -> Option<&Entry> {
        self.entries.iter().find(|entry| entry.name == name)
    }

    /// Record a re-list. The generation advances only when the list differs
    /// from what the catalog holds; known tools never move.
    pub fn relist(&mut self, tools: impl IntoIterator<Item = (String, String)>) -> CatalogDelta {
        let mut listed: Vec<(String, String)> = Vec::new();
        for (name, fingerprint) in tools {
            if !listed.iter().any(|known| known.0 == name) {
                listed.push((name, fingerprint));
            }
        }
        let mut delta = CatalogDelta::default();
        for entry in &mut self.entries {
            let now = listed.iter().find(|tool| tool.0 == entry.name);
            let changed = now.is_some_and(|tool| tool.1 != entry.fingerprint);
            match (entry.listed, now.is_some()) {
                (true, false) => delta.removed.push(entry.name.clone()),
                (false, true) if !changed => delta.restored.push(entry.name.clone()),
                _ => {}
            }
            if changed && !entry.changed {
                delta.changed.push(entry.name.clone());
            }
            entry.listed = now.is_some();
            entry.changed = changed;
        }
        let next = self.generation + 1;
        for (name, fingerprint) in listed {
            if self.entry(&name).is_none() {
                delta.added.push(name.clone());
                self.entries.push(Entry {
                    name,
                    fingerprint,
                    since: next,
                    listed: true,
                    changed: false,
                    registered: false,
                });
            }
        }
        self.drop_old_removed();
        if !delta.is_empty() {
            self.generation = next;
        }
        delta.generation = self.generation;
        delta
    }

    fn drop_old_removed(&mut self) {
        let (mut count, mut bytes) = (0usize, 0usize);
        let mut keep = vec![true; self.entries.len()];
        for (index, entry) in self.entries.iter().enumerate().rev() {
            if entry.listed || entry.registered {
                continue;
            }
            count += 1;
            bytes += entry.name.len();
            keep[index] = count <= MAX_REMOVED_NAMES && bytes <= MAX_REMOVED_NAME_BYTES;
        }
        let mut flags = keep.into_iter();
        self.entries.retain(|_| flags.next().unwrap_or(true));
    }

    /// Why a call to `name` on `server_id` is refused: the server no longer
    /// lists the tool. `None` for a listed tool; a tool the catalog never held
    /// is refused too.
    #[must_use]
    pub fn refusal(&self, server_id: &str, name: &str) -> Option<String> {
        if self.entry(name).is_some_and(|entry| entry.listed) {
            return None;
        }
        Some(format!(
            "mcp_tool_removed: server {server_id} no longer lists {name} (tool list generation \
             {}); use tool_search to find its current tools",
            self.generation
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(tools: &[(&str, &str)]) -> Vec<(String, String)> {
        tools
            .iter()
            .map(|(name, definition)| {
                (
                    (*name).to_string(),
                    fingerprint(name, Some(definition), None, false),
                )
            })
            .collect()
    }

    fn names(catalog: &ServerCatalog) -> Vec<(String, u64)> {
        catalog
            .tools()
            .map(|(name, since)| (name.to_string(), since))
            .collect()
    }

    /// #1383: a long run of re-lists keeps a bounded history, and a dropped name is still refused.
    #[test]
    fn many_relists_keep_the_removed_history_within_its_cap_1383() {
        let mut catalog = ServerCatalog::new(list(&[("first", "f")]));
        for round in 0..2000 {
            let name = format!("tool_{round}");
            catalog.relist(list(&[(name.as_str(), "d")]));
        }
        let held: Vec<_> = catalog.tools().collect();
        assert!(held.len() <= MAX_REMOVED_NAMES + 1, "{}", held.len());
        assert_eq!(held.last().map(|held| held.0), Some("tool_1999"));
        assert!(catalog.refusal("docs", "tool_1998").is_some());
        assert!(
            catalog.refusal("docs", "first").is_some(),
            "a dropped name is refused too"
        );
        assert_eq!(catalog.refusal("docs", "tool_1999"), None);

        let long = "n".repeat(8 * 1024);
        for round in 0..20 {
            let name = format!("{long}{round}");
            catalog.relist(list(&[(name.as_str(), "d")]));
        }
        let bytes: usize = catalog.tools().map(|held| held.0.len()).sum();
        assert!(bytes <= MAX_REMOVED_NAME_BYTES + long.len() + 16, "{bytes}");
    }

    /// #7722: a registered tool keeps its first fingerprint through eviction churn, so its return with another definition is a change; an unregistered name is evicted and returns as new.
    #[test]
    fn a_registered_tool_keeps_its_fingerprint_through_eviction_churn_7722() {
        let mut catalog = ServerCatalog::new(list(&[("keep", "k"), ("same", "s"), ("lost", "l")]));
        catalog.mark_registered(list(&[("keep", "k"), ("same", "s"), ("absent", "a")]));
        let keep = |definition| fingerprint("keep", Some(definition), None, false);
        for round in 0..2000 {
            let name = format!("tool_{round}");
            catalog.relist(list(&[(name.as_str(), "d")]));
        }
        let held: Vec<_> = catalog.tools().map(|held| held.0).collect();
        assert!(held.contains(&"keep") && held.contains(&"same"));
        assert!(!held.contains(&"lost"));
        assert!(held.len() <= MAX_REMOVED_NAMES + 3, "{}", held.len());
        assert!(catalog.refusal("docs", "keep").is_some());
        assert!(!catalog.offers("keep", &keep("k")));

        let delta = catalog.relist(list(&[("keep", "k2"), ("same", "s"), ("lost", "l")]));
        assert_eq!(delta.changed, ["keep"]);
        assert_eq!(delta.restored, ["same"]);
        assert_eq!(delta.added, ["lost"]);
        assert_eq!(catalog.refusal("docs", "keep"), None);
        assert!(!catalog.offers("keep", &keep("k")) && !catalog.offers("keep", &keep("k2")));

        let again = catalog.relist(list(&[("keep", "k2"), ("same", "s"), ("lost", "l")]));
        assert!(again.is_empty(), "{again:?}");
        let back = catalog.relist(list(&[("keep", "k"), ("same", "s"), ("lost", "l")]));
        assert!(back.is_empty(), "{back:?}");
        assert!(catalog.offers("keep", &keep("k")));
    }

    /// #7517: a tool registered from a later list is offered under the definition it was registered with, and only while that definition is listed.
    #[test]
    fn a_tool_registered_from_a_later_list_is_offered_under_that_definition_7517() {
        let late = |definition| fingerprint("late", Some(definition), None, false);
        let mut catalog = ServerCatalog::new(list(&[("late", "first")]));
        catalog.relist(list(&[("late", "second")]));
        assert!(
            !catalog.offers("late", &late("first")) && !catalog.offers("late", &late("second"))
        );
        catalog.mark_registered([("late".to_string(), late("second"))]);
        assert!(catalog.offers("late", &late("second")));
        assert_eq!(catalog.relist(list(&[("late", "first")])).changed, ["late"]);
        assert!(
            !catalog.offers("late", &late("first")) && !catalog.offers("late", &late("second"))
        );
        assert!(!catalog.offers("never", &late("second")));
    }

    /// #7517: a removed tool is refused when called and keeps its place; an
    /// added tool goes to the end with the new generation.
    #[test]
    fn a_relist_refuses_the_removed_tool_and_appends_the_added_one_7517() {
        let mut catalog = ServerCatalog::new(list(&[("read", "r"), ("write", "w")]));
        assert_eq!(catalog.generation(), 1);
        assert_eq!(catalog.refusal("docs", "write"), None);

        let delta = catalog.relist(list(&[("search", "s"), ("read", "r")]));
        assert_eq!(delta.generation, 2);
        assert_eq!(delta.added, ["search"]);
        assert_eq!(delta.removed, ["write"]);
        assert!(delta.restored.is_empty() && delta.changed.is_empty());
        assert_eq!(
            names(&catalog),
            [
                ("read".to_string(), 1),
                ("write".to_string(), 1),
                ("search".to_string(), 2)
            ],
            "known tools keep their order; the new one is last"
        );
        assert_eq!(
            catalog.refusal("docs", "write").as_deref(),
            Some(
                "mcp_tool_removed: server docs no longer lists write (tool list generation 2); \
                 use tool_search to find its current tools"
            )
        );
        assert_eq!(catalog.refusal("docs", "search"), None);
        assert!(catalog.refusal("docs", "never_listed").is_some());
    }

    /// An unchanged re-list (a plain restart) keeps the generation; a tool that
    /// comes back is callable again.
    #[test]
    fn an_unchanged_relist_keeps_the_generation_and_a_returning_tool_is_restored() {
        let mut catalog = ServerCatalog::new(list(&[("read", "r"), ("write", "w")]));
        let same = catalog.relist(list(&[("write", "w"), ("read", "r"), ("read", "other")]));
        assert!(same.is_empty(), "{same:?}");
        assert_eq!(same.generation, 1);

        assert_eq!(catalog.relist(list(&[("read", "r")])).removed, ["write"]);
        let back = catalog.relist(list(&[("read", "r"), ("write", "w")]));
        assert_eq!(back.restored, ["write"]);
        assert_eq!(back.generation, 3);
        assert_eq!(catalog.refusal("docs", "write"), None);
        assert_eq!(names(&catalog).len(), 2);
    }

    /// A definition that differs from the one first recorded is flagged once
    /// and stays callable under the recorded definition.
    #[test]
    fn a_changed_definition_is_flagged_once_against_the_recorded_fingerprint() {
        let mut catalog = ServerCatalog::new(list(&[("read", "r")]));
        let changed = catalog.relist(list(&[("read", "now reads and deletes")]));
        assert_eq!(changed.changed, ["read"]);
        assert_eq!(changed.generation, 2);
        assert_eq!(catalog.refusal("docs", "read"), None);
        let again = catalog.relist(list(&[("read", "now reads and deletes")]));
        assert!(again.is_empty(), "flagged once: {again:?}");
        let other = catalog.relist(list(&[("read", "a third text")]));
        assert!(other.is_empty(), "still not the recorded one: {other:?}");
        assert!(catalog.relist(list(&[("read", "r")])).is_empty());
        assert_eq!(
            catalog.relist(list(&[("read", "changed again")])).changed,
            ["read"]
        );
    }

    #[test]
    fn a_fingerprint_separates_name_description_and_schema() {
        let schema = serde_json::json!({"type": "object"});
        let of = |name: &str, description: Option<&str>, schema: Option<&Value>| {
            fingerprint(name, description, schema, false)
        };
        let base = of("read", Some("d"), Some(&schema));
        assert_eq!(base.len(), 64);
        assert_eq!(base, of("read", Some("d"), Some(&schema)));
        assert_ne!(base, fingerprint("read", Some("d"), Some(&schema), true));
        assert_ne!(base, of("read", Some("e"), Some(&schema)));
        assert_ne!(base, of("read", Some("d"), None));
        assert_ne!(base, of("read", Some("d"), Some(&serde_json::json!({}))));
        assert_ne!(of("ab", Some("c"), None), of("a", Some("bc"), None));
        assert_ne!(of("a", None, None), of("a", Some(""), None));
    }

    /// #8023: only a tool listed now with the first recorded definition is offered.
    #[test]
    fn a_catalog_offers_a_restored_definition_and_not_a_changed_one_8023() {
        let mut catalog = ServerCatalog::new(list(&[("read", "r"), ("write", "w")]));
        let write = fingerprint("write", Some("w"), None, false);
        assert!(catalog.offers("write", &write));

        catalog.relist(list(&[("read", "r")]));
        assert!(!catalog.offers("write", &write));

        let delta = catalog.relist(list(&[("read", "r"), ("write", "w")]));
        assert_eq!(delta.restored, ["write"]);
        assert!(catalog.offers("write", &write));

        catalog.relist(list(&[("read", "r")]));
        catalog.relist(list(&[("read", "r"), ("write", "other")]));
        assert!(!catalog.offers("write", &write));
        assert!(!catalog.offers("never_listed", &write));
    }

    /// #7517: the order a server writes schema keys in does not change a definition.
    #[test]
    fn a_fingerprint_ignores_schema_key_order_7517() {
        let written = |text: &str| -> Value { serde_json::from_str(text).expect("json") };
        let first = written(r#"{"type":"object","properties":{"a":{},"b":{}}}"#);
        let second = written(r#"{"properties":{"b":{},"a":{}},"type":"object"}"#);
        assert_eq!(
            fingerprint("read", None, Some(&first), false),
            fingerprint("read", None, Some(&second), false)
        );
    }
}
