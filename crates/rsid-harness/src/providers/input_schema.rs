//! #5975: tool `input_schema` normalization for the Anthropic Messages API.
//!
//! The Messages API requires an object schema at the top level and refuses a
//! top-level `allOf`, `anyOf` or `oneOf` (`input_schema does not support oneOf,
//! allOf, or anyOf at the top level`). RSI's own control descriptors (the
//! `AgentSubmitJob` schema carries a top-level `allOf` of `if`/`then` branches)
//! and arbitrary MCP server schemas can have one, and one such tool fails the
//! whole request. The wire copy is flattened here; the tool's own schema is
//! unchanged and still validates every call on the daemon side.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value, json};

/// Top-level keywords the Messages API refuses in an `input_schema`.
pub const TOP_LEVEL_COMBINATORS: [&str; 3] = ["allOf", "anyOf", "oneOf"];

/// Prefix of the description a property gets when only some alternatives define it.
const PARTIAL_HINT_PREFIX: &str = "Used by only some of the alternatives: ";

/// Normalize an `input_schema` for the Messages API: `type: "object"` at the top
/// level and no top-level combinator. A top-level `allOf` is merged (every
/// branch's properties, every branch's `required`); a top-level `anyOf` or
/// `oneOf` becomes the union of its branches' properties, requiring only what
/// every branch requires. A property two branches define differently keeps
/// both under a nested combinator, which the API accepts. A note in the
/// schema `description` says what was flattened. A schema that is not an
/// object becomes `{"type":"object"}`.
///
/// Existing property constraints stay conjoined with alternative definitions;
/// unconstrained alternatives contribute no common requirements. A property only
/// some admitting alternatives define is not constrained (another alternative
/// accepts any value): it keeps its name with a description hint, never a type.
///
/// Flattening removes the combinators, so a `$ref` into one (`#/allOf/0/$defs/d`,
/// `#/anyOf/0/properties/x`) would dangle. Each such target is copied out of the
/// original schema into the root `$defs` under a unique name and the `$ref` is
/// rewritten to it, including references inside a copied target.
#[must_use]
pub fn normalize_input_schema(schema: Value) -> Value {
    let original = schema.clone();
    let mut normalized = flatten(schema);
    hoist_combinator_refs(&mut normalized, &original);
    normalized
}

fn flatten(schema: Value) -> Value {
    let Value::Object(mut object) = schema else {
        return json!({"type": "object"});
    };
    let had_properties = object.contains_key("properties");
    let mut properties = match object.remove("properties") {
        Some(Value::Object(properties)) => properties,
        _ => Map::new(),
    };
    let mut required = string_list(object.remove("required"));
    let mut notes = Vec::new();

    if let Some(branches) = object.remove("allOf") {
        for branch in branch_objects(branches) {
            let (branch_required, branch_properties) = branch_shape(branch);
            merge_properties(branch_properties, &mut properties, "allOf");
            required.extend(branch_required);
        }
        notes.push(
            "All listed parameters apply together (flattened from a JSON Schema allOf; \
             the daemon validates the full schema)."
                .to_string(),
        );
    }
    for keyword in ["anyOf", "oneOf"] {
        let Some(branches) = object.remove(keyword) else {
            continue;
        };
        let branches = branch_objects(branches);
        let total = branches.len();
        let mut common: Option<Vec<String>> = None;
        let mut defined_in: HashMap<String, usize> = HashMap::new();
        // Alternatives are disjoined with each other, then conjoined with the
        // properties accumulated from the top level and allOf (and prior groups).
        let mut alternative_properties = Map::new();
        for branch in branches {
            let (branch_required, branch_properties) = branch_shape(branch);
            for name in branch_properties.keys() {
                *defined_in.entry(name.clone()).or_default() += 1;
            }
            merge_properties(branch_properties, &mut alternative_properties, "anyOf");
            common = Some(match common {
                None => branch_required,
                Some(common) => common
                    .into_iter()
                    .filter(|name| branch_required.contains(name))
                    .collect(),
            });
        }
        let mut group_properties = Map::new();
        for (name, schema) in alternative_properties {
            if defined_in.get(&name) == Some(&total) {
                group_properties.insert(name, schema);
            } else if !properties.contains_key(&name) {
                // Some admitting alternative leaves the property unconstrained.
                group_properties.insert(name, partial_hint(&schema));
            }
        }
        merge_properties(group_properties, &mut properties, "allOf");
        required.extend(common.unwrap_or_default());
        notes.push(format!(
            "The parameters follow one of several alternative shapes (flattened from a JSON \
             Schema {keyword}); supply the fields of one alternative."
        ));
    }

    object.insert("type".into(), json!("object"));
    if had_properties || !properties.is_empty() {
        object.insert("properties".into(), Value::Object(properties));
    }
    let mut seen = Vec::new();
    required.retain(|name| {
        let fresh = !seen.contains(name);
        seen.push(name.clone());
        fresh
    });
    if !required.is_empty() {
        object.insert("required".into(), json!(required));
    }
    if !notes.is_empty() {
        let description = match object.remove("description") {
            Some(Value::String(existing)) if !existing.is_empty() => {
                format!("{existing}\n{}", notes.join("\n"))
            }
            _ => notes.join("\n"),
        };
        object.insert("description".into(), json!(description));
    }
    Value::Object(object)
}

/// An unconstrained property that names the alternatives' definitions.
fn partial_hint(schema: &Value) -> Value {
    json!({"description": format!("{PARTIAL_HINT_PREFIX}{schema}")})
}

/// Rewrites every `$ref` that targets a removed top-level combinator.
struct Hoist<'a> {
    original: &'a Value,
    taken: HashSet<String>,
    names: HashMap<String, String>,
    defs: Map<String, Value>,
}

impl Hoist<'_> {
    /// The root-`$defs` reference replacing `reference`, or `None` when it does
    /// not target a combinator or its target cannot be resolved.
    fn target(&mut self, reference: &str) -> Option<String> {
        let fragment = reference.strip_prefix("#/")?;
        let first = fragment.split('/').next()?;
        if !TOP_LEVEL_COMBINATORS.contains(&first) {
            return None;
        }
        let pointer = format!("/{}", percent_decode(fragment)?);
        if let Some(name) = self.names.get(&pointer) {
            return Some(format!("#/$defs/{name}"));
        }
        let mut target = self.original.pointer(&pointer)?.clone();
        let base: String = pointer
            .trim_start_matches('/')
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let mut name = base.clone();
        let mut suffix = 2;
        while self.taken.contains(&name) {
            name = format!("{base}_{suffix}");
            suffix += 1;
        }
        self.taken.insert(name.clone());
        self.names.insert(pointer, name.clone());
        rewrite_schema(&mut target, self);
        self.defs.insert(name.clone(), target);
        Some(format!("#/$defs/{name}"))
    }
}

fn percent_decode(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = text.get(index + 1..index + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn rewrite_schema(schema: &mut Value, hoist: &mut Hoist<'_>) {
    match schema {
        Value::Object(object) => {
            let reference = object
                .get("$ref")
                .and_then(Value::as_str)
                .map(str::to_owned);
            if let Some(rewritten) = reference.and_then(|reference| hoist.target(&reference)) {
                object.insert("$ref".into(), json!(rewritten));
            }
            for (keyword, value) in object.iter_mut() {
                match keyword.as_str() {
                    // Annotation data is not schema.
                    "default" | "enum" | "const" | "examples" => {}
                    // Name-to-schema maps: a name is never a keyword.
                    "properties" | "patternProperties" | "$defs" | "definitions"
                    | "dependentSchemas" => {
                        if let Value::Object(schemas) = value {
                            for schema in schemas.values_mut() {
                                rewrite_schema(schema, hoist);
                            }
                        }
                    }
                    _ => rewrite_schema(value, hoist),
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                rewrite_schema(item, hoist);
            }
        }
        _ => {}
    }
}

fn hoist_combinator_refs(normalized: &mut Value, original: &Value) {
    let taken = match normalized.get("$defs") {
        None => HashSet::new(),
        Some(Value::Object(defs)) => defs.keys().cloned().collect(),
        Some(_) => return,
    };
    let mut hoist = Hoist {
        original,
        taken,
        names: HashMap::new(),
        defs: Map::new(),
    };
    rewrite_schema(normalized, &mut hoist);
    if hoist.defs.is_empty() {
        return;
    }
    if let Value::Object(root) = normalized
        && let Value::Object(defs) = root
            .entry("$defs")
            .or_insert_with(|| Value::Object(Map::new()))
    {
        defs.extend(hoist.defs);
    }
}

fn string_list(value: Option<Value>) -> Vec<String> {
    match value {
        Some(Value::Array(items)) => items
            .into_iter()
            .filter_map(|item| item.as_str().map(str::to_owned))
            .collect(),
        _ => Vec::new(),
    }
}

fn branch_objects(branches: Value) -> Vec<Map<String, Value>> {
    match branches {
        Value::Array(branches) => branches
            .into_iter()
            .filter_map(|branch| match branch {
                Value::Object(branch) => Some(branch),
                // `true` is an unconstrained alternative, like an empty object;
                // dropping it would incorrectly retain other branches' required.
                Value::Bool(true) => Some(Map::new()),
                // `false` cannot satisfy an alternative and contributes no shape.
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// One branch's `required` and properties (itself flattened first, so nested
/// top-level combinators flatten too).
fn branch_shape(branch: Map<String, Value>) -> (Vec<String>, Map<String, Value>) {
    let has_shape = TOP_LEVEL_COMBINATORS
        .iter()
        .chain(["properties", "required"].iter())
        .any(|key| branch.contains_key(*key));
    if !has_shape {
        // `if`/`then` and similar branches carry conditional constraints only;
        // the daemon still applies them.
        return (Vec::new(), Map::new());
    }
    let Value::Object(mut normalized) = flatten(Value::Object(branch)) else {
        return (Vec::new(), Map::new());
    };
    let properties = match normalized.remove("properties") {
        Some(Value::Object(properties)) => properties,
        _ => Map::new(),
    };
    (string_list(normalized.remove("required")), properties)
}

fn merge_properties(
    branch_properties: Map<String, Value>,
    properties: &mut Map<String, Value>,
    conflict: &str,
) {
    for (name, schema) in branch_properties {
        match properties.get_mut(&name) {
            None => {
                properties.insert(name, schema);
            }
            Some(existing) if *existing == schema => {}
            Some(existing) => {
                let previous = existing.take();
                *existing = json!({ conflict: [previous, schema] });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_hitting_schemas_keep_baseline_bytes() {
        let all_of_note = "All listed parameters apply together (flattened from a JSON Schema allOf; the daemon validates the full schema).";
        let alternatives_note = |keyword| {
            format!(
                "The parameters follow one of several alternative shapes (flattened from a JSON Schema {keyword}); supply the fields of one alternative."
            )
        };
        let cases = [
            (
                "plain",
                json!({"type": "object", "properties": {"x": {"type": "string"}}, "required": ["x"], "additionalProperties": false}),
                None,
            ),
            ("empty object", json!({"type": "object"}), None),
            (
                "nested alternatives",
                json!({"type": "object", "properties": {"x": {"anyOf": [{"type": "string"}, {"type": "null"}]}}}),
                None,
            ),
            (
                "root definitions",
                json!({"type": "object", "$defs": {"x": {"type": "string"}}, "properties": {"x": {"$ref": "#/$defs/x"}}}),
                None,
            ),
            (
                "typeless",
                json!({"properties": {"x": {}}}),
                Some(json!({"type": "object", "properties": {"x": {}}})),
            ),
            ("non object", json!(true), Some(json!({"type": "object"}))),
            (
                "conditional allOf",
                json!({"type": "object", "description": "Job", "allOf": [{"if": {"required": ["x"]}, "then": {"required": ["y"]}}]}),
                Some(json!({"type": "object", "description": format!("Job\n{all_of_note}")})),
            ),
            (
                "conjoined properties",
                json!({"allOf": [{"properties": {"x": {"type": "string"}}, "required": ["x"]}, {"properties": {"x": {"minLength": 1}}, "required": ["x"]}]}),
                Some(
                    json!({"type": "object", "properties": {"x": {"allOf": [{"type": "string"}, {"minLength": 1}]}}, "required": ["x"], "description": all_of_note}),
                ),
            ),
            (
                "definition names in properties and annotation data",
                json!({"allOf": [{"properties": {"$defs": {"type": "object", "default": {"$defs": 1}, "enum": [{"definitions": 2}]}}}]}),
                Some(
                    json!({"type": "object", "properties": {"$defs": {"type": "object", "default": {"$defs": 1}, "enum": [{"definitions": 2}]}}, "description": all_of_note}),
                ),
            ),
            (
                "anyOf",
                json!({"anyOf": [{"required": ["x"], "properties": {"x": {"type": "string"}}}, {"required": ["x"], "properties": {"x": {"type": "integer"}}}]}),
                Some(
                    json!({"type": "object", "required": ["x"], "properties": {"x": {"anyOf": [{"type": "string"}, {"type": "integer"}]}}, "description": alternatives_note("anyOf")}),
                ),
            ),
            (
                "oneOf",
                json!({"oneOf": [{"required": ["x"], "properties": {"x": {"type": "string"}}}, {"required": ["x"], "properties": {"x": {"type": "integer"}}}]}),
                Some(
                    json!({"type": "object", "required": ["x"], "properties": {"x": {"anyOf": [{"type": "string"}, {"type": "integer"}]}}, "description": alternatives_note("oneOf")}),
                ),
            ),
        ];
        for (name, schema, baseline) in &cases {
            let baseline = baseline.as_ref().unwrap_or(schema);
            assert_eq!(
                serde_json::to_vec(&normalize_input_schema(schema.clone())).unwrap(),
                serde_json::to_vec(baseline).unwrap(),
                "{name}"
            );
        }
        println!(
            "non-hitting schema table: {} byte-identical to baseline",
            cases.len()
        );
    }

    #[test]
    fn builtin_tool_specs_keep_baseline_bytes() {
        use crate::tools::{
            HarnessTool,
            apply_patch::ApplyPatchTool,
            code_search::CodeSearchTool,
            file::{EditFileTool, ReadFileTool, WriteFileTool},
            glob::GlobTool,
            grep::GrepTool,
            list_files::ListFilesTool,
            read_output::ReadOutputTool,
            view_image::ViewImageTool,
        };
        let read_output =
            ReadOutputTool::new(std::sync::Arc::new(rsi_common::spill::SpillConfig {
                root: std::path::PathBuf::from("unused"),
                max_bytes: 1024,
                max_lines: 100,
                disabled: true,
            }));
        let view_image = ViewImageTool::new(true);
        let tools: [&dyn HarnessTool; 10] = [
            &ReadFileTool,
            &WriteFileTool,
            &EditFileTool,
            &GlobTool,
            &GrepTool,
            &CodeSearchTool,
            &ListFilesTool,
            &ApplyPatchTool,
            &read_output,
            &view_image,
        ];
        for tool in tools {
            let schema: Value = serde_json::from_str(tool.parameters_json()).unwrap();
            // These real specs are already objects without top-level combinators.
            // The pre-fix normalizer emits their canonical serialized bytes unchanged.
            assert_eq!(
                serde_json::to_vec(&normalize_input_schema(schema.clone())).unwrap(),
                serde_json::to_vec(&schema).unwrap(),
                "{}",
                tool.name()
            );
        }
        println!(
            "built-in tool specs: {} byte-identical to baseline",
            tools.len()
        );
    }

    #[test]
    fn real_control_tool_specs_keep_baseline_bytes() {
        use rsi_common::agent_control_schema::AgentControlVerbV1;
        for verb in [
            AgentControlVerbV1::SubmitJob,
            AgentControlVerbV1::GetIssue,
            AgentControlVerbV1::ScheduleWake,
        ] {
            let descriptor = verb.descriptor();
            let schema = descriptor.parameters();
            let mut baseline = schema.clone();
            // The full SubmitJob descriptor has conditional allOf branches;
            // the pre-fix wire schema only drops those and appends this note.
            if verb == AgentControlVerbV1::SubmitJob {
                baseline.as_object_mut().unwrap().remove("allOf").unwrap();
                baseline["description"] = json!(
                    "All listed parameters apply together (flattened from a JSON Schema allOf; the daemon validates the full schema)."
                );
            }
            assert_eq!(
                serde_json::to_vec(&normalize_input_schema(schema)).unwrap(),
                serde_json::to_vec(&baseline).unwrap(),
                "{}",
                descriptor.method
            );
        }
    }

    #[test]
    fn unconstrained_alternatives_empty_common_required() {
        for keyword in ["anyOf", "oneOf"] {
            for unconstrained in [
                json!(true),
                json!({}),
                json!({"properties": {"y": {"type": "string"}}}),
            ] {
                for first in [true, false] {
                    let constrained =
                        json!({"required": ["x"], "properties": {"x": {"type": "string"}}});
                    let branches = if first {
                        json!([unconstrained, constrained, false])
                    } else {
                        json!([false, constrained, unconstrained])
                    };
                    let normalized =
                        normalize_input_schema(json!({"required": ["top"], keyword: branches}));
                    assert_eq!(
                        normalized["required"],
                        json!(["top"]),
                        "{keyword}, first={first}"
                    );
                }
            }
            let normalized = normalize_input_schema(json!({keyword: [false, {"required": ["x"]}]}));
            assert_eq!(normalized["required"], json!(["x"]));
        }
    }

    #[test]
    fn alternative_properties_remain_conjoined_with_existing_constraints() {
        for keyword in ["anyOf", "oneOf"] {
            for inherited_from_all_of in [false, true] {
                let top = json!({"enum": ["read", "write"]});
                let mut schema = json!({keyword: [
                    {"properties": {"mode": {"const": "read"}}},
                    {"properties": {"mode": {"const": "write"}}}
                ]});
                if inherited_from_all_of {
                    schema["allOf"] = json!([{"properties": {"mode": top}}]);
                } else {
                    schema["properties"] = json!({"mode": top});
                }
                let normalized = normalize_input_schema(schema);
                assert_eq!(
                    normalized["properties"]["mode"],
                    json!({"allOf": [top,
                        {"anyOf": [{"const": "read"}, {"const": "write"}]}
                    ]}),
                    "{keyword}, allOf={inherited_from_all_of}"
                );
            }
        }
    }

    fn collect_refs(value: &Value, refs: &mut Vec<String>) {
        match value {
            Value::Object(object) => {
                if let Some(reference) = object.get("$ref").and_then(Value::as_str) {
                    refs.push(reference.to_owned());
                }
                object.values().for_each(|value| collect_refs(value, refs));
            }
            Value::Array(items) => items.iter().for_each(|value| collect_refs(value, refs)),
            _ => {}
        }
    }

    /// Every local `$ref` resolves inside the normalized schema and none targets
    /// a removed top-level combinator.
    fn assert_refs_resolve(schema: &Value) {
        let mut refs = Vec::new();
        collect_refs(schema, &mut refs);
        for reference in refs {
            let pointer = reference.strip_prefix('#').unwrap_or(&reference);
            assert!(
                TOP_LEVEL_COMBINATORS
                    .iter()
                    .all(|keyword| !pointer.starts_with(&format!("/{keyword}"))),
                "{reference} targets a removed combinator in {schema}"
            );
            assert!(schema.pointer(pointer).is_some(), "{reference} in {schema}");
        }
    }

    #[test]
    fn branch_local_definitions_are_hoisted_into_root_defs() {
        // The #1249 probe.
        let probe = normalize_input_schema(json!({"allOf": [{
            "$defs": {"d": {}},
            "properties": {"x": {"$ref": "#/allOf/0/$defs/d"}},
        }]}));
        assert_accepted(&probe);
        assert_eq!(probe["properties"]["x"]["$ref"], "#/$defs/allOf_0__defs_d");
        assert_eq!(probe["$defs"], json!({"allOf_0__defs_d": {}}));
        assert_refs_resolve(&probe);

        for keyword in TOP_LEVEL_COMBINATORS {
            for definitions in ["$defs", "definitions"] {
                let schema = json!({"type": "object", keyword: [{
                    definitions: {"name": {"type": "string"}},
                    "properties": {"name": {"$ref": format!("#/{keyword}/0/{definitions}/name")}},
                }]});
                let normalized = normalize_input_schema(schema);
                assert_accepted(&normalized);
                assert_refs_resolve(&normalized);
                let reference = normalized["properties"]["name"]["$ref"].as_str().unwrap();
                assert_eq!(
                    normalized.pointer(reference.strip_prefix('#').unwrap()),
                    Some(&json!({"type": "string"})),
                    "{keyword}/{definitions}: {normalized}"
                );

                // A nested flatten hoists the target from its full path.
                let nested = normalize_input_schema(json!({"allOf": [{keyword: [{
                    definitions: {"name": {"type": "string"}},
                    "properties": {"name": {"$ref": format!("#/allOf/0/{keyword}/0/{definitions}/name")}},
                }]}]}));
                assert_accepted(&nested);
                assert_refs_resolve(&nested);
                let reference = nested["properties"]["name"]["$ref"].as_str().unwrap();
                assert_eq!(
                    nested.pointer(reference.strip_prefix('#').unwrap()),
                    Some(&json!({"type": "string"})),
                    "{keyword}/{definitions}: {nested}"
                );

                let in_property = normalize_input_schema(
                    json!({"type": "object", keyword: [{"properties": {
                        "name": {definitions: {"name": {"type": "string"}}, "$ref": format!("#/{keyword}/0/properties/name/{definitions}/name")}
                    }}]}),
                );
                assert_accepted(&in_property);
                assert_refs_resolve(&in_property);
            }
        }
    }

    #[test]
    fn hoisted_definition_names_are_unique_and_follow_nested_references() {
        let normalized = normalize_input_schema(json!({
            "$defs": {"allOf_0__defs_d": {"type": "integer"}},
            "properties": {"y": {"$ref": "#/$defs/allOf_0__defs_d"}},
            "allOf": [{
                "$defs": {"d": {"properties": {"z": {"$ref": "#/allOf/0/$defs/e"}}}, "e": {"type": "boolean"}},
                "properties": {"x": {"$ref": "#/allOf/0/$defs/d"}},
            }],
        }));
        assert_accepted(&normalized);
        assert_refs_resolve(&normalized);
        assert_eq!(
            normalized["properties"]["y"]["$ref"],
            "#/$defs/allOf_0__defs_d"
        );
        assert_eq!(
            normalized["$defs"]["allOf_0__defs_d"],
            json!({"type": "integer"})
        );
        let reference = normalized["properties"]["x"]["$ref"].as_str().unwrap();
        assert_eq!(reference, "#/$defs/allOf_0__defs_d_2");
        let hoisted = normalized
            .pointer(reference.strip_prefix('#').unwrap())
            .unwrap();
        let nested = hoisted["properties"]["z"]["$ref"].as_str().unwrap();
        assert_eq!(
            normalized.pointer(nested.strip_prefix('#').unwrap()),
            Some(&json!({"type": "boolean"}))
        );
    }

    #[test]
    fn a_property_only_some_alternatives_define_stays_unconstrained() {
        for keyword in ["anyOf", "oneOf"] {
            let hint = json!({"description": format!("{PARTIAL_HINT_PREFIX}{}", json!({"type": "string"}))});
            for branches in [
                json!([true, {"properties": {"x": {"type": "string"}}}]),
                json!([{"properties": {"x": {"type": "string"}}}, {"properties": {"y": {"type": "integer"}}}]),
                json!([{"properties": {"x": {"type": "string"}}}, {"if": {"required": ["x"]}}, false]),
            ] {
                let normalized = normalize_input_schema(json!({keyword: branches}));
                assert_accepted(&normalized);
                assert_eq!(normalized["properties"]["x"], hint, "{keyword}: {branches}");
            }
            // An existing constraint from outside the group is untouched.
            let normalized = normalize_input_schema(json!({
                "properties": {"x": {"type": "string", "minLength": 1}},
                keyword: [true, {"properties": {"x": {"type": "string"}}}],
            }));
            assert_eq!(
                normalized["properties"]["x"],
                json!({"type": "string", "minLength": 1})
            );
            // A property every admitting alternative defines is still constrained.
            let normalized = normalize_input_schema(json!({keyword: [
                {"properties": {"x": {"type": "string"}}}, false, {"properties": {"x": {"type": "integer"}}}
            ]}));
            assert_eq!(
                normalized["properties"]["x"],
                json!({"anyOf": [{"type": "string"}, {"type": "integer"}]})
            );
        }
    }

    #[test]
    fn a_reference_into_a_combinator_without_definitions_is_hoisted() {
        for keyword in TOP_LEVEL_COMBINATORS {
            let normalized = normalize_input_schema(json!({
                "properties": {"a": {"$ref": format!("#/{keyword}/0/properties/x")}},
                keyword: [
                    {"properties": {"x": {"type": "string"}}},
                    {"properties": {"y": {"type": "integer"}}},
                ],
            }));
            assert_accepted(&normalized);
            assert_refs_resolve(&normalized);
            let reference = normalized["properties"]["a"]["$ref"].as_str().unwrap();
            assert_eq!(
                normalized.pointer(reference.strip_prefix('#').unwrap()),
                Some(&json!({"type": "string"})),
                "{keyword}: {normalized}"
            );
        }
        // Refs to retained locations are untouched.
        let kept = json!({"type": "object", "$defs": {"d": {}}, "properties": {"a": {"$ref": "#/$defs/d"}, "b": {"$ref": "#/properties/a"}}});
        assert_eq!(normalize_input_schema(kept.clone()), kept);
    }

    #[test]
    fn separate_alternative_groups_remain_conjoined() {
        let normalized = normalize_input_schema(json!({
            "anyOf": [{"properties": {"x": {"minimum": 1}}}, {"properties": {"x": {"minimum": 2}}}],
            "oneOf": [{"properties": {"x": {"maximum": 3}}}, {"properties": {"x": {"maximum": 4}}}]
        }));
        assert_eq!(
            normalized["properties"]["x"],
            json!({"allOf": [
                {"anyOf": [{"minimum": 1}, {"minimum": 2}]},
                {"anyOf": [{"maximum": 3}, {"maximum": 4}]}
            ]})
        );
    }

    fn assert_accepted(schema: &Value) {
        assert_eq!(schema["type"], "object", "{schema}");
        for keyword in TOP_LEVEL_COMBINATORS {
            assert!(schema.get(keyword).is_none(), "{keyword} left in {schema}");
        }
    }

    #[test]
    fn a_plain_object_schema_is_unchanged() {
        let schema = json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["path"],
            "properties": {"path": {"type": "string"}},
        });
        assert_eq!(normalize_input_schema(schema.clone()), schema);
    }

    #[test]
    fn a_top_level_all_of_of_conditional_branches_keeps_the_object_properties() {
        // The AgentSubmitJob shape: properties at the top, an allOf of if/then.
        let schema = json!({
            "type": "object",
            "required": ["kind", "params"],
            "properties": {"kind": {"type": "string"}, "params": {"type": "object"}},
            "allOf": [
                {"if": {"properties": {"kind": {"const": "test"}}}, "then": {"properties": {"params": {}}}},
            ],
        });
        let normalized = normalize_input_schema(schema);
        assert_accepted(&normalized);
        assert_eq!(normalized["required"], json!(["kind", "params"]));
        assert_eq!(normalized["properties"]["kind"], json!({"type": "string"}));
        assert!(
            normalized["description"]
                .as_str()
                .is_some_and(|text| text.contains("allOf"))
        );
    }

    #[test]
    fn a_top_level_all_of_merges_branch_properties_and_requirements() {
        let schema = json!({
            "allOf": [
                {"type": "object", "required": ["a"], "properties": {"a": {"type": "string"}}},
                {"type": "object", "required": ["b"], "properties": {"b": {"type": "integer"}}},
            ],
        });
        let normalized = normalize_input_schema(schema);
        assert_accepted(&normalized);
        assert_eq!(normalized["required"], json!(["a", "b"]));
        assert_eq!(normalized["properties"]["b"], json!({"type": "integer"}));
    }

    #[test]
    fn a_top_level_one_of_or_any_of_is_a_union_requiring_only_common_fields() {
        for keyword in ["oneOf", "anyOf"] {
            let schema = json!({
                keyword: [
                    {"type": "object", "required": ["id", "path"], "properties": {"id": {"type": "string"}, "path": {"type": "string"}}},
                    {"type": "object", "required": ["id", "url"], "properties": {"id": {"type": "integer"}, "url": {"type": "string"}}},
                ],
            });
            let normalized = normalize_input_schema(schema);
            assert_accepted(&normalized);
            assert_eq!(normalized["required"], json!(["id"]), "{keyword}");
            assert_eq!(
                normalized["properties"]["id"],
                json!({"anyOf": [{"type": "string"}, {"type": "integer"}]})
            );
            // `path` and `url` are each defined by one alternative only, so the
            // other alternative accepts any value: a hint, never a type.
            assert_eq!(
                normalized["properties"]["url"],
                json!({"description": format!("{PARTIAL_HINT_PREFIX}{}", json!({"type": "string"}))}),
                "{keyword}"
            );
        }
    }

    #[test]
    fn nested_combinators_inside_properties_are_kept() {
        let schema = json!({
            "type": "object",
            "properties": {"target": {"oneOf": [{"type": "null"}, {"type": "string"}]}},
        });
        assert_eq!(normalize_input_schema(schema.clone()), schema);
    }

    #[test]
    fn a_non_object_or_typeless_schema_becomes_an_object_schema() {
        assert_eq!(
            normalize_input_schema(json!(true)),
            json!({"type": "object"})
        );
        let typeless = normalize_input_schema(json!({"properties": {"q": {"type": "string"}}}));
        assert_accepted(&typeless);
        assert_eq!(typeless["properties"]["q"], json!({"type": "string"}));
    }
}
