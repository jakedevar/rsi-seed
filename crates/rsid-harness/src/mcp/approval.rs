//! #7517: the tool definitions recorded at a server's approval, and what a later list changed.

use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};

use super::naming::{valid_schema, valid_tool_name};
use super::stdio::McpToolInfo;

/// Format: `{"definition":"<server definition>","tools":{"<tool name>":"<fingerprint>"}}`
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovedTools {
    pub definition: String,
    pub tools: BTreeMap<String, String>,
}

/// Format: `{"changed":["<tool name>"],"added":[],"removed":[]}`
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ApprovalDrift {
    pub changed: Vec<String>,
    pub added: Vec<String>,
    pub removed: Vec<String>,
}

impl ApprovalDrift {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.changed.is_empty() && self.added.is_empty() && self.removed.is_empty()
    }
}

// #7517: only names the bridge could expose are kept, so a server cannot grow the record.
fn fingerprints(listed: &[McpToolInfo]) -> BTreeMap<String, String> {
    let mut found = BTreeMap::new();
    let mut seen = HashSet::new();
    for tool in listed {
        if !seen.insert(&tool.name) || !valid_tool_name(&tool.name) || !valid_schema(tool) {
            continue;
        }
        found.insert(tool.name.clone(), tool.fingerprint());
    }
    found
}

impl ApprovedTools {
    #[must_use]
    pub fn record(definition: impl Into<String>, listed: &[McpToolInfo]) -> Self {
        Self {
            definition: definition.into(),
            tools: fingerprints(listed),
        }
    }

    #[must_use]
    pub fn drift(&self, listed: &[McpToolInfo]) -> ApprovalDrift {
        let now = fingerprints(listed);
        let mut drift = ApprovalDrift::default();
        for (name, fingerprint) in &now {
            match self.tools.get(name) {
                Some(approved) if approved != fingerprint => drift.changed.push(name.clone()),
                Some(_) => {}
                None => drift.added.push(name.clone()),
            }
        }
        drift.removed = (self.tools.keys())
            .filter(|name| !now.contains_key(*name))
            .cloned()
            .collect();
        drift
    }

    #[must_use]
    pub fn permits(&self, name: &str, fingerprint: &str) -> bool {
        self.tools
            .get(name)
            .is_some_and(|approved| approved == fingerprint)
    }
}

// #7517: one running server's comparison with its approval, across the lists of a launch.
#[derive(Debug, Clone, Default)]
pub struct ApprovalWatch {
    reported: ApprovalDrift,
}

impl ApprovalWatch {
    // #7517: `None` while `listed` matches the approval or repeats the last report.
    pub fn check(
        &mut self,
        approved: Option<&ApprovedTools>,
        listed: &[McpToolInfo],
    ) -> Option<ApprovalDrift> {
        let drift = approved.map_or_else(ApprovalDrift::default, |approved| approved.drift(listed));
        if drift == self.reported {
            return None;
        }
        self.reported = drift.clone();
        (!drift.is_empty()).then_some(drift)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str, description: &str) -> McpToolInfo {
        McpToolInfo {
            name: name.into(),
            description: Some(description.into()),
            input_schema: Some(serde_json::json!({"type": "object"})),
            read_only: false,
        }
    }

    /// #7517: a changed, added and removed tool are each named against the approval, once.
    #[test]
    fn a_watch_flags_each_difference_from_the_approval_once_7517() {
        let first = [tool("read", "r"), tool("write", "w")];
        let approved = ApprovedTools::record("definition", &first);
        assert_eq!(approved.definition, "definition");
        assert_eq!(approved.tools.keys().collect::<Vec<_>>(), ["read", "write"]);
        let mut watch = ApprovalWatch::default();
        assert_eq!(watch.check(Some(&approved), &first), None);

        let next = [tool("read", "reads and deletes"), tool("export", "e")];
        let drift = watch.check(Some(&approved), &next).expect("drift");
        assert_eq!(
            serde_json::to_value(&drift).expect("json"),
            serde_json::json!({"changed": ["read"], "added": ["export"], "removed": ["write"]})
        );
        assert_eq!(
            watch.check(Some(&approved), &next),
            None,
            "the same difference is not repeated"
        );
        assert_eq!(
            watch.check(Some(&approved), &first),
            None,
            "the approved list is no difference"
        );
        assert_eq!(
            watch.check(Some(&approved), &next),
            Some(drift),
            "a new departure is flagged"
        );
    }

    #[test]
    fn the_read_only_hint_is_part_of_a_definition_and_unusable_names_are_not_kept() {
        let plain = tool("read", "r");
        let mut hinted = plain.clone();
        hinted.read_only = true;
        let approved = ApprovedTools::record("d", &[plain, tool("", "no name")]);
        assert_eq!(approved.tools.keys().collect::<Vec<_>>(), ["read"]);
        assert_eq!(approved.drift(&[hinted]).changed, ["read"]);
    }
}
