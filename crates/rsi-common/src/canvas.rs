use serde::{Deserialize, Serialize};
use serde_json::{Value, value::RawValue};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use uuid::Uuid;

pub const PUBLISH_METHOD: &str = "AgentPublishCanvas";
pub const PUBLISH_TOOL: &str = "rsi_control_publish_canvas";
pub const MAX_PAYLOAD_BYTES: usize = 512 * 1024;
pub const MAX_FRAME_BYTES: usize = 2 * 1024 * 1024;
pub const DEFAULT_HISTORY_LIMIT: u8 = 25;
const MAX_HISTORY_LIMIT: u8 = 50;
pub const MAX_ID_BYTES: usize = 64;
pub const MAX_GROUPS: usize = 8;
pub const MAX_GROUP_LABEL_BYTES: usize = 64;
pub const MAX_EXPLANATION_BYTES: usize = 600;
pub const MAX_PATH_BYTES: usize = 160;
pub const MAX_GRAPH_NODES: usize = 1000;
pub const MAX_GRAPH_EDGES: usize = 2000;
pub const MAX_LABEL_BYTES: usize = 160;
pub const PROJECT_MAP_AUTHOR_ID: Uuid = Uuid::from_u128(0x7273_695f_6d61_4170_8000_7072_6f6a_6d61);

#[must_use]
pub fn project_map_key(project_id: Uuid) -> Uuid {
    Uuid::new_v5(&PROJECT_MAP_AUTHOR_ID, project_id.as_bytes())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CanvasKindV1 {
    Html,
    Graph3d,
}

impl CanvasKindV1 {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Html => "html",
            Self::Graph3d => "graph3d",
        }
    }

    pub const fn content_type(self) -> &'static str {
        match self {
            Self::Html => "text/html; charset=utf-8",
            Self::Graph3d => "application/vnd.rsi.canvas.graph3d+json;version=1",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CanvasError {
    InvalidContent,
    TooManyGroups,
    InvalidGroupId,
    DuplicateGroupId,
    InvalidGroupLabel,
    UnknownGroup,
    InvalidExplanation,
    InvalidPath,
    UnsupportedKind,
    TooLarge,
    OutOfScope,
    StorageFull,
    IdempotencyConflict,
    Busy,
    NotFound,
    StorageFailure,
}

impl CanvasError {
    pub const fn code(self) -> &'static str {
        match self {
            Self::InvalidContent => "invalid_content",
            Self::TooManyGroups => "too_many_groups",
            Self::InvalidGroupId => "invalid_group_id",
            Self::DuplicateGroupId => "duplicate_group_id",
            Self::InvalidGroupLabel => "invalid_group_label",
            Self::UnknownGroup => "unknown_group",
            Self::InvalidExplanation => "invalid_explanation",
            Self::InvalidPath => "invalid_path",
            Self::UnsupportedKind => "unsupported_kind",
            Self::TooLarge => "too_large",
            Self::OutOfScope => "out_of_scope",
            Self::StorageFull => "storage_full",
            Self::IdempotencyConflict => "idempotency_conflict",
            Self::Busy => "canvas_busy",
            Self::NotFound => "canvas_not_found",
            Self::StorageFailure => "storage_failure",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PublishFields<T> {
    idempotency_key: String,
    issue_id: Option<String>,
    title: String,
    kind: String,
    content: T,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Graph {
    version: u8,
    nodes: Vec<Node>,
    edges: Vec<Edge>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    groups: Vec<Group>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Group {
    id: String,
    label: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Node {
    id: String,
    label: String,
    position: [f64; 3],
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_present"
    )]
    group: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_present"
    )]
    explanation: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_present"
    )]
    path: Option<String>,
}

fn deserialize_present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Edge {
    source: String,
    target: String,
}

pub struct ValidatedCanvas {
    idempotency_key: Uuid,
    issue_id: Option<Uuid>,
    title: String,
    kind: CanvasKindV1,
    payload: Vec<u8>,
    sha256: String,
    title_sha256: String,
}

impl ValidatedCanvas {
    pub fn from_json(raw: &str) -> Result<Self, CanvasError> {
        if raw.len() > MAX_FRAME_BYTES {
            return Err(CanvasError::TooLarge);
        }
        let fields: PublishFields<&RawValue> =
            serde_json::from_str(raw).map_err(|_| CanvasError::InvalidContent)?;
        fields.validate()
    }

    pub fn from_value(value: &Value) -> Result<Self, CanvasError> {
        let bytes = serde_json::to_string(value).map_err(|_| CanvasError::InvalidContent)?;
        Self::from_json(&bytes)
    }

    pub const fn idempotency_key(&self) -> Uuid {
        self.idempotency_key
    }

    pub const fn issue_id(&self) -> Option<Uuid> {
        self.issue_id
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    pub const fn kind(&self) -> CanvasKindV1 {
        self.kind
    }

    pub fn payload(&self) -> &[u8] {
        &self.payload
    }

    pub fn sha256(&self) -> &str {
        &self.sha256
    }

    pub fn title_sha256(&self) -> &str {
        &self.title_sha256
    }
}

impl<'a> PublishFields<&'a RawValue> {
    fn validate(self) -> Result<ValidatedCanvas, CanvasError> {
        use CanvasError::{InvalidContent, TooLarge, UnsupportedKind};
        let idempotency_key = canonical_uuid(&self.idempotency_key)?;
        let issue_id = self.issue_id.as_deref().map(canonical_uuid).transpose()?;
        if self.title.is_empty()
            || self.title.len() > 160
            || self.title.chars().any(char::is_control)
        {
            return Err(InvalidContent);
        }
        let content = self.content.get();
        let (kind, payload) = match self.kind.as_str() {
            "html" => {
                let html: String = serde_json::from_str(content).map_err(|_| InvalidContent)?;
                if html.contains('\0') {
                    return Err(InvalidContent);
                }
                (CanvasKindV1::Html, html.into_bytes())
            }
            "graph3d" => (CanvasKindV1::Graph3d, graph_payload(content)?),
            _ => return Err(UnsupportedKind),
        };
        if payload.len() > MAX_PAYLOAD_BYTES {
            return Err(TooLarge);
        }
        Ok(ValidatedCanvas {
            idempotency_key,
            issue_id,
            title_sha256: digest(self.title.as_bytes()),
            title: self.title,
            kind,
            sha256: digest(&payload),
            payload,
        })
    }
}

fn canonical_uuid(text: &str) -> Result<Uuid, CanvasError> {
    Uuid::parse_str(text)
        .ok()
        .filter(|id| !id.is_nil() && id.to_string() == text)
        .ok_or(CanvasError::InvalidContent)
}

fn graph_payload(raw: &str) -> Result<Vec<u8>, CanvasError> {
    use CanvasError::InvalidContent;
    let mut graph: Graph = serde_json::from_str(raw).map_err(|_| InvalidContent)?;
    if graph.version != 1
        || !(1..=MAX_GRAPH_NODES).contains(&graph.nodes.len())
        || graph.edges.len() > MAX_GRAPH_EDGES
    {
        return Err(InvalidContent);
    }
    let group_ids = graph_group_ids(&graph.groups)?;
    let mut ids = HashSet::with_capacity(graph.nodes.len());
    for node in &mut graph.nodes {
        if node.id.is_empty()
            || !valid_graph_text(&node.id, MAX_ID_BYTES)
            || !valid_graph_text(&node.label, MAX_LABEL_BYTES)
            || !ids.insert(node.id.as_str())
        {
            return Err(InvalidContent);
        }
        if node
            .group
            .as_deref()
            .is_some_and(|id| !group_ids.contains(id))
        {
            return Err(CanvasError::UnknownGroup);
        }
        if node
            .explanation
            .as_deref()
            .is_some_and(|text| !valid_graph_text(text, MAX_EXPLANATION_BYTES))
        {
            return Err(CanvasError::InvalidExplanation);
        }
        if node
            .path
            .as_deref()
            .is_some_and(|text| !valid_graph_text(text, MAX_PATH_BYTES))
        {
            return Err(CanvasError::InvalidPath);
        }
        for coordinate in &mut node.position {
            if !(-10000.0..=10000.0).contains(coordinate) {
                return Err(InvalidContent);
            }
            if *coordinate == 0.0 {
                *coordinate = 0.0;
            }
        }
    }
    let mut edges = HashSet::with_capacity(graph.edges.len());
    for edge in &graph.edges {
        if !ids.contains(edge.source.as_str())
            || !ids.contains(edge.target.as_str())
            || !edges.insert((edge.source.as_str(), edge.target.as_str()))
        {
            return Err(InvalidContent);
        }
    }
    serde_json::to_vec(&graph).map_err(|_| InvalidContent)
}

fn graph_group_ids(groups: &[Group]) -> Result<HashSet<&str>, CanvasError> {
    if groups.len() > MAX_GROUPS {
        return Err(CanvasError::TooManyGroups);
    }
    let mut ids = HashSet::with_capacity(groups.len());
    for group in groups {
        if group.id.is_empty() || !valid_graph_text(&group.id, MAX_ID_BYTES) {
            return Err(CanvasError::InvalidGroupId);
        }
        if !valid_graph_text(&group.label, MAX_GROUP_LABEL_BYTES) {
            return Err(CanvasError::InvalidGroupLabel);
        }
        if !ids.insert(group.id.as_str()) {
            return Err(CanvasError::DuplicateGroupId);
        }
    }
    Ok(ids)
}

fn valid_graph_text(text: &str, max_bytes: usize) -> bool {
    text.len() <= max_bytes && !text.contains('\0')
}

fn digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanvasPublishReceiptV1 {
    pub item_id: Uuid,
    pub created_at: String,
    pub sha256: String,
    pub deduplicated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanvasItemV1 {
    pub id: Uuid,
    pub project_id: Uuid,
    pub source_session_id: Uuid,
    pub issue_id: Option<Uuid>,
    pub title: String,
    pub kind: CanvasKindV1,
    pub version: u8,
    pub content_type: String,
    pub byte_length: u32,
    pub sha256: String,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CanvasHistoryRequestV1 {
    pub project_id: Uuid,
    pub before_sequence: Option<i64>,
    pub limit: Option<u8>,
}

impl CanvasHistoryRequestV1 {
    pub fn page_size(&self) -> Result<u8, CanvasError> {
        let limit = self.limit.unwrap_or(DEFAULT_HISTORY_LIMIT);
        if self.project_id.is_nil()
            || self.before_sequence.is_some_and(|sequence| sequence <= 0)
            || !(1..=MAX_HISTORY_LIMIT).contains(&limit)
        {
            return Err(CanvasError::InvalidContent);
        }
        Ok(limit)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanvasHistoryPageV1 {
    pub items: Vec<CanvasItemV1>,
    pub next_before_sequence: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CanvasDeleteRequestV1 {
    pub project_id: Uuid,
    pub item_id: Uuid,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanvasDeleteReceiptV1 {
    pub item_id: Uuid,
    pub deleted_at: String,
    pub deduplicated: bool,
}

pub fn tool_frame_error(line: &str, call_method: &str) -> Option<(Option<Value>, CanvasError)> {
    #[derive(Deserialize)]
    struct Call<'a> {
        name: String,
        #[serde(borrow)]
        arguments: Option<&'a RawValue>,
    }
    #[derive(Deserialize)]
    struct Frame<'a> {
        id: Option<Value>,
        method: String,
        #[serde(borrow)]
        params: Option<Call<'a>>,
    }

    let frame: Frame<'_> = serde_json::from_str(line).ok()?;
    let call = frame.params?;
    if frame.method != call_method || call.name != PUBLISH_TOOL {
        return None;
    }
    let error = if line.len() > MAX_FRAME_BYTES {
        CanvasError::TooLarge
    } else {
        ValidatedCanvas::from_json(call.arguments.map_or("", RawValue::get)).err()?
    };
    Some((frame.id, error))
}

pub fn is_publish_tool(name: &str) -> bool {
    matches!(
        name,
        PUBLISH_TOOL
            | "mcp__rsi-agent__rsi_control_publish_canvas"
            | "mcp__rsi_agent__rsi_control_publish_canvas"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // #9627: load crate-local canvas fixture so exported and standalone workspaces compile cleanly.
    const GROUPED_GRAPH: &str = include_str!("../fixtures/canvas/graph3d-grouped.json");

    fn html(content: Value) -> Value {
        json!({"idempotency_key": Uuid::new_v4(), "title": "Example", "kind": "html", "content": content})
    }

    fn graph_request(graph: &str) -> String {
        format!(
            r#"{{"idempotency_key":"5d73c05d-1040-49f7-92ab-0123456789ab","title":"Graph","kind":"graph3d","content":{graph}}}"#
        )
    }

    #[test]
    fn canvas_payload_and_serialized_caps_are_independent() {
        let content = "é".repeat(MAX_PAYLOAD_BYTES / 2);
        let input = ValidatedCanvas::from_value(&html(json!(content))).unwrap();
        assert_eq!(input.payload(), content.as_bytes());
        assert_eq!(
            ValidatedCanvas::from_value(&html(json!(content + "a"))).err(),
            Some(CanvasError::TooLarge)
        );
        let raw =
            serde_json::to_string(&html(json!("\u{0001}".repeat(MAX_PAYLOAD_BYTES)))).unwrap();
        assert_eq!(
            ValidatedCanvas::from_json(&raw).err(),
            Some(CanvasError::TooLarge)
        );
    }

    #[test]
    fn canvas_refuses_forged_context_bad_types_and_controls() {
        let valid = html(json!("<html>ok</html>"));
        for field in ["session_id", "source_session_id", "project_id", "path"] {
            let mut input = valid.clone();
            input[field] = json!(Uuid::new_v4());
            assert_eq!(
                ValidatedCanvas::from_value(&input).err(),
                Some(CanvasError::InvalidContent)
            );
        }
        for (field, value) in [
            ("content", json!({})),
            ("content", json!("nul\0")),
            ("title", json!("a\n")),
            ("title", json!("é".repeat(81))),
            ("issue_id", json!("not-a-uuid")),
            ("idempotency_key", json!(Uuid::nil())),
        ] {
            let mut input = valid.clone();
            input[field] = value;
            assert_eq!(
                ValidatedCanvas::from_value(&input).err(),
                Some(CanvasError::InvalidContent)
            );
        }
        let mut input = valid;
        input["kind"] = json!("markdown");
        assert_eq!(
            ValidatedCanvas::from_value(&input).err(),
            Some(CanvasError::UnsupportedKind)
        );
    }

    #[test]
    fn canvas_graph_canonicalizes_fields_and_checks_shape_duplicates_and_depth() {
        let first =
            r#"{"version":1,"nodes":[{"id":"a","label":"A","position":[0,1,2]}],"edges":[]}"#;
        let reordered = r#"{"edges":[],"nodes":[{"position":[-0.0,1e0,2.0],"label":"A","id":"a"}],"version":1}"#;
        let first = ValidatedCanvas::from_json(&graph_request(first)).unwrap();
        let reordered = ValidatedCanvas::from_json(&graph_request(reordered)).unwrap();
        assert_eq!(
            first.payload(),
            br#"{"version":1,"nodes":[{"id":"a","label":"A","position":[0.0,1.0,2.0]}],"edges":[]}"#
        );
        assert_eq!(first.payload(), reordered.payload());
        assert_eq!(first.sha256(), reordered.sha256());
        for bad in [
            r#"{"version":1,"version":1,"nodes":[],"edges":[]}"#,
            r#"{"version":1,"nodes":[{"id":"a","id":"b","label":"","position":[0,0,0]}],"edges":[]}"#,
            r#"{"version":1,"nodes":[{"id":"a","label":"","position":[0,0,0]},{"id":"a","label":"","position":[0,0,0]}],"edges":[]}"#,
            r#"{"version":1,"nodes":[{"id":"a","label":"","position":[0,0,0]}],"edges":[{"source":"a","target":"b"}]}"#,
            r#"{"version":1,"nodes":[{"id":"a","label":"","position":[0,0,0]}],"edges":[{"source":"a","target":"a"},{"source":"a","target":"a"}]}"#,
            r#"{"version":1,"nodes":[{"id":"a","label":"","position":[0,10001,0]}],"edges":[]}"#,
            r#"{"version":1,"nodes":[{"id":"a","label":"","position":[0,1e999,0]}],"edges":[]}"#,
            r#"{"version":1,"nodes":[{"id":"a","label":"","position":[0,0,0],"texture":"x"}],"edges":[]}"#,
        ] {
            assert_eq!(
                ValidatedCanvas::from_json(&graph_request(bad)).err(),
                Some(CanvasError::InvalidContent)
            );
        }
        let deep = format!(
            r#"{{"version":1,"nodes":{}0{},"edges":[]}}"#,
            "[".repeat(200),
            "]".repeat(200)
        );
        assert_eq!(
            ValidatedCanvas::from_json(&graph_request(&deep)).err(),
            Some(CanvasError::InvalidContent)
        );
    }

    #[test]
    fn canvas_plain_graph_fixture_keeps_its_digest() {
        // #9627: load crate-local plain graph fixture preserving canonical SHA-256 digest.
        let graph = include_str!("../fixtures/canvas/graph3d-concept.json");
        let plain = ValidatedCanvas::from_json(&graph_request(graph)).unwrap();
        assert_eq!(plain.payload().len(), 3971);
        assert_eq!(
            plain.sha256(),
            "67228281af4d53c700e6b408c63d549e7efe56ca99fc111562f4ad46a84e3621"
        );

        let mut empty_groups: Value = serde_json::from_str(graph).unwrap();
        empty_groups["groups"] = json!([]);
        let empty = ValidatedCanvas::from_json(&graph_request(&empty_groups.to_string())).unwrap();
        assert_eq!(empty.payload(), plain.payload());
    }

    #[test]
    fn canvas_grouped_graph_fixtures_preserve_annotations_and_legend_order() {
        for graph in [
            GROUPED_GRAPH,
            // #9627: load sanitized crate-local grouped graph fixture.
            include_str!("../fixtures/canvas/how-seed-fits-together.json"),
        ] {
            let input = ValidatedCanvas::from_json(&graph_request(graph)).unwrap();
            let canonical: Value = serde_json::from_slice(input.payload()).unwrap();
            let original: Value = serde_json::from_str(graph).unwrap();
            assert_eq!(canonical["groups"], original["groups"]);
            for (node, expected) in canonical["nodes"]
                .as_array()
                .unwrap()
                .iter()
                .zip(original["nodes"].as_array().unwrap())
            {
                for field in ["group", "explanation", "path"] {
                    assert_eq!(node.get(field), expected.get(field));
                }
            }
            let reordered = ValidatedCanvas::from_value(
                &serde_json::from_str(&graph_request(&canonical.to_string())).unwrap(),
            )
            .unwrap();
            assert_eq!(reordered.payload(), input.payload());
            assert_eq!(reordered.sha256(), input.sha256());
        }
    }

    #[test]
    fn canvas_grouped_graph_accepts_inclusive_byte_limits_and_empty_label() {
        let mut graph: Value = serde_json::from_str(GROUPED_GRAPH).unwrap();
        let id = "é".repeat(32);
        graph["groups"][0] = json!({"id": id, "label": "é".repeat(32)});
        graph["groups"][1]["label"] = json!("");
        graph["nodes"][0]["group"] = json!(id);
        graph["nodes"][0]["explanation"] = json!("é".repeat(300));
        graph["nodes"][0]["path"] = json!("é".repeat(80));
        let input = ValidatedCanvas::from_json(&graph_request(&graph.to_string())).unwrap();
        let canonical: Value = serde_json::from_slice(input.payload()).unwrap();
        assert_eq!(canonical["groups"], graph["groups"]);
        assert_eq!(
            canonical["nodes"][0]["explanation"],
            graph["nodes"][0]["explanation"]
        );
        assert_eq!(canonical["nodes"][0]["path"], graph["nodes"][0]["path"]);
    }

    #[test]
    fn canvas_grouped_graph_refuses_invalid_annotations_with_typed_reasons() {
        use CanvasError::*;
        let graph: Value = serde_json::from_str(GROUPED_GRAPH).unwrap();
        let nine_groups: Vec<_> = (0..9)
            .map(|n| json!({"id": n.to_string(), "label": ""}))
            .collect();
        for (pointer, value, reason) in [
            ("/groups", json!(nine_groups), TooManyGroups),
            (
                "/groups/1/id",
                graph["groups"][0]["id"].clone(),
                DuplicateGroupId,
            ),
            ("/groups/0/id", json!(""), InvalidGroupId),
            ("/groups/0/id", json!("é".repeat(32) + "x"), InvalidGroupId),
            (
                "/groups/0/label",
                json!("é".repeat(32) + "x"),
                InvalidGroupLabel,
            ),
            ("/nodes/0/group", json!("missing"), UnknownGroup),
            ("/groups", json!([]), UnknownGroup),
            (
                "/nodes/0/explanation",
                json!("é".repeat(300) + "x"),
                InvalidExplanation,
            ),
            ("/nodes/0/path", json!("é".repeat(80) + "x"), InvalidPath),
            ("/groups/0/id", json!("x\0"), InvalidGroupId),
            ("/groups/0/label", json!("x\0"), InvalidGroupLabel),
            ("/nodes/0/group", json!("x\0"), UnknownGroup),
            ("/nodes/0/explanation", json!("x\0"), InvalidExplanation),
            ("/nodes/0/path", json!("x\0"), InvalidPath),
            ("/groups", Value::Null, InvalidContent),
            ("/nodes/0/group", Value::Null, InvalidContent),
            ("/nodes/0/explanation", Value::Null, InvalidContent),
            ("/nodes/0/path", Value::Null, InvalidContent),
        ] {
            let mut invalid = graph.clone();
            *invalid.pointer_mut(pointer).unwrap() = value;
            assert_eq!(
                ValidatedCanvas::from_json(&graph_request(&invalid.to_string())).err(),
                Some(reason),
                "{pointer}"
            );
        }
        for pointer in ["", "/groups/0", "/nodes/0", "/edges/0"] {
            let mut invalid = graph.clone();
            invalid.pointer_mut(pointer).unwrap()["color"] = json!("blue");
            assert_eq!(
                ValidatedCanvas::from_json(&graph_request(&invalid.to_string())).err(),
                Some(InvalidContent),
                "{pointer}"
            );
        }
    }
}

pub fn strip_frame_terminator(line: &str) -> &str {
    line.strip_suffix("\r\n")
        .or_else(|| line.strip_suffix('\n'))
        .unwrap_or(line)
}
