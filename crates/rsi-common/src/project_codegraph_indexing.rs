//! #7945: per-project codegraph indexing switch, default on.
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Format: `<prefix><project-id>` holds `true` or `false`.
pub const STORE_KEY_PREFIX: &str = "project.codegraph_indexing.v1/";

#[must_use]
pub fn store_key(id: Uuid) -> String {
    format!("{STORE_KEY_PREFIX}{id}")
}

/// Format: `<prefix><project-id>` holds the JSON of the include/exclude lists.
pub const PATHS_STORE_KEY_PREFIX: &str = "project.codegraph_paths.v1/";

#[must_use]
pub fn paths_store_key(id: Uuid) -> String {
    format!("{PATHS_STORE_KEY_PREFIX}{id}")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GetProjectCodegraphPathsRequest {
    pub id: Uuid,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetProjectCodegraphPathsRequest {
    pub id: Uuid,
    #[serde(default)]
    pub include: Vec<String>,
    #[serde(default)]
    pub exclude: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectCodegraphPaths {
    pub id: Uuid,
    #[serde(default)]
    pub include: Vec<String>,
    #[serde(default)]
    pub exclude: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GetProjectCodegraphIndexingRequest {
    pub id: Uuid,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetProjectCodegraphIndexingRequest {
    pub id: Uuid,
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectCodegraphIndexing {
    pub id: Uuid,
    pub enabled: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_store_key_names_the_project_and_the_write_is_strict_7945() {
        let id = Uuid::nil();
        assert_eq!(
            store_key(id),
            "project.codegraph_indexing.v1/00000000-0000-0000-0000-000000000000"
        );
        let set: SetProjectCodegraphIndexingRequest =
            serde_json::from_value(serde_json::json!({"id": id, "enabled": false})).unwrap();
        assert!(!set.enabled);
        let extra = serde_json::from_value::<SetProjectCodegraphIndexingRequest>(
            serde_json::json!({"id": id, "enabled": false, "paths": []}),
        );
        assert!(extra.is_err());
    }
}
