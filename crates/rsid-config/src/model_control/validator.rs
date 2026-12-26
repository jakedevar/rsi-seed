use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use rsi_common::model_control::PaidRisk;
use syn::ext::IdentExt;
use syn::visit::{self, Visit};
use syn::{
    Attribute, Block, Expr, ExprAssign, ExprBinary, ExprCall, ExprMacro, ExprMethodCall, ExprPath,
    ExprReference, FnArg, ImplItem, Item, ItemImpl, LitStr, Local, Pat, PatIdent, Signature, Type,
    UseTree,
};

use super::registry::{
    self, AllowedExclusionOperation, CapabilityConsumption, ExecutionBoundaryContract,
    ExecutionRoute, NonInvocationContract, PrimitiveKind,
};

const START_MARKER: &str = "## Registered Invocation Purposes";
const EXCLUSION_MARKER: &str = "## Explicit Non-Invocation Exclusions";

#[derive(Debug, Clone)]
pub enum RouteDisposition {
    Boundaries(Vec<String>),
    Excluded(String),
    Retired,
}

#[derive(Debug, Clone)]
pub struct PurposeDisposition {
    pub purpose: String,
    pub paid_risk: PaidRisk,
    pub route: RouteDisposition,
}

#[derive(Debug, Clone)]
pub struct ValidationInput {
    pub repo_root: PathBuf,
    /// Every Rust source tree the sink discovery walks. Production includes
    /// the daemon source inventory in `rsi_common::daemon_sources`, except
    /// the harness value core whose admitted ports delegate to daemon sinks.
    pub source_roots: Vec<PathBuf>,
    pub markdown: Option<(PathBuf, String, String)>,
    pub purposes: Vec<PurposeDisposition>,
    pub boundaries: Vec<ExecutionBoundaryContract>,
    pub exclusions: Vec<NonInvocationContract>,
}

#[derive(Debug, Clone)]
pub struct ValidationReport {
    pub inventory: Vec<String>,
}

impl ValidationInput {
    pub fn production(repo_root: PathBuf) -> Self {
        let purposes = registry::REGISTRY
            .iter()
            .map(|entry| {
                let route = match registry::execution_route(entry.purpose) {
                    ExecutionRoute::Boundaries(ids) => RouteDisposition::Boundaries(
                        ids.iter().map(|id| (*id).to_string()).collect(),
                    ),
                    ExecutionRoute::Excluded(id) => RouteDisposition::Excluded(id.to_string()),
                    ExecutionRoute::Retired => RouteDisposition::Retired,
                };
                PurposeDisposition {
                    purpose: entry.purpose.as_str().to_string(),
                    paid_risk: entry.paid_risk,
                    route,
                }
            })
            .collect();
        Self {
            source_roots: rsi_common::daemon_sources::daemon_source_roots(&repo_root)
                // Preserve the validator's existing scope: the store-free harness
                // loop calls Admission's opaque, already-admitted chat port. Its
                // concrete model sinks remain in rsid::session::harness::loop_ports.
                // Recognizing that admitted delegation is tracked in #4368.
                .filter(|root| !root.ends_with("rsid-harness/src"))
                .collect(),
            markdown: Some((
                repo_root.join("docs/reference/model-invocation-registry.md"),
                registry::render_markdown_table(),
                registry::render_exclusion_markdown_table(),
            )),
            repo_root,
            purposes,
            boundaries: registry::EXECUTION_BOUNDARIES.to_vec(),
            exclusions: registry::NON_INVOCATIONS.to_vec(),
        }
    }
}

pub fn validate_repository(input: ValidationInput) -> Result<ValidationReport, String> {
    let mut violations = Vec::new();
    validate_markdown(&input, &mut violations);
    validate_routes(&input, &mut violations);

    let mut parsed_files = HashMap::new();
    let files = parse_discovery_files(&input, &mut parsed_files, &mut violations);
    let socket_aliases = workspace_socket_aliases(
        &files
            .iter()
            .filter_map(|(path, _)| parsed_files.get(path))
            .collect::<Vec<_>>(),
    );
    let scope = ValidationScope {
        input: &input,
        socket_aliases: &socket_aliases,
    };
    for contract in &input.boundaries {
        validate_boundary(&scope, contract, &mut parsed_files, &mut violations);
    }
    for contract in &input.exclusions {
        validate_exclusion(&scope, contract, &mut parsed_files, &mut violations);
    }

    let discovered = discover_repository_sinks(&scope, &files, &parsed_files, &mut violations);
    validate_closed_join(&input, &discovered, &mut violations);

    if !violations.is_empty() {
        violations.sort();
        violations.dedup();
        return Err(format!(
            "model-control structural validation failed:\n{}",
            violations.join("\n")
        ));
    }

    let mut inventory = Vec::new();
    for purpose in &input.purposes {
        match &purpose.route {
            RouteDisposition::Boundaries(ids) => inventory.push(format!(
                "purpose={} risk={:?} boundaries={}",
                purpose.purpose,
                purpose.paid_risk,
                ids.join(",")
            )),
            RouteDisposition::Excluded(id) => inventory.push(format!(
                "purpose={} risk={:?} exclusion={id}",
                purpose.purpose, purpose.paid_risk
            )),
            RouteDisposition::Retired => {
                inventory.push(format!("purpose={} retired", purpose.purpose))
            }
        }
    }
    for sink in discovered {
        inventory.push(format!(
            "sink={} item={} kind={:?} count={}",
            sink.path, sink.item, sink.kind, sink.count
        ));
    }
    inventory.sort();
    Ok(ValidationReport { inventory })
}

fn validate_markdown(input: &ValidationInput, violations: &mut Vec<String>) {
    let Some((path, expected_purposes, expected_exclusions)) = &input.markdown else {
        return;
    };
    match fs::read_to_string(path) {
        Ok(document) => {
            validate_markdown_table(
                input,
                path,
                &document,
                START_MARKER,
                expected_purposes,
                "registry",
                violations,
            );
            validate_markdown_table(
                input,
                path,
                &document,
                EXCLUSION_MARKER,
                expected_exclusions,
                "exclusion",
                violations,
            );
        }
        Err(error) => violations.push(format!(
            "{}: failed to read registry Markdown: {error}",
            relative(&input.repo_root, path)
        )),
    }
}

fn validate_markdown_table(
    input: &ValidationInput,
    path: &Path,
    document: &str,
    marker: &str,
    expected: &str,
    label: &str,
    violations: &mut Vec<String>,
) {
    match extract_table(document, marker) {
        Ok(actual) if normalize(&actual) == normalize(expected) => {}
        Ok(_) => violations.push(format!(
            "{}: {label} Markdown drift; regenerate the table with `rsi-model-control-validate {}` \
             and paste it under the section marker",
            relative(&input.repo_root, path),
            if label == "exclusion" {
                "--print-exclusions"
            } else {
                "--print"
            }
        )),
        Err(error) => violations.push(format!("{}: {error}", relative(&input.repo_root, path))),
    }
}

fn extract_table(document: &str, marker: &str) -> Result<String, String> {
    let start = document
        .find(marker)
        .ok_or_else(|| format!("missing `{marker}` section"))?;
    let body = &document[start + marker.len()..];
    let section = body.find("\n## ").map_or(body, |end| &body[..end]);
    let table = section
        .find('|')
        .ok_or_else(|| "registry section has no Markdown table".to_string())?;
    Ok(section[table..].trim().to_string() + "\n")
}

fn normalize(value: &str) -> String {
    value.trim().replace("\r\n", "\n")
}

fn validate_routes(input: &ValidationInput, violations: &mut Vec<String>) {
    let boundary_ids = unique_ids(
        input.boundaries.iter().map(|contract| contract.id),
        "boundary",
        violations,
    );
    let exclusion_ids = unique_ids(
        input.exclusions.iter().map(|contract| contract.id),
        "exclusion",
        violations,
    );
    let mut purposes = HashSet::new();
    for purpose in &input.purposes {
        if !purposes.insert(purpose.purpose.as_str()) {
            violations.push(format!("duplicate purpose route `{}`", purpose.purpose));
        }
        match (&purpose.paid_risk, &purpose.route) {
            (PaidRisk::PaidCapable, RouteDisposition::Boundaries(ids)) if !ids.is_empty() => {
                for id in ids {
                    if !boundary_ids.contains(id.as_str()) {
                        violations.push(format!(
                            "purpose `{}` references missing boundary `{id}`",
                            purpose.purpose
                        ));
                    }
                }
            }
            (PaidRisk::PaidCapable, _) => violations.push(format!(
                "paid purpose `{}` has no execution boundary",
                purpose.purpose
            )),
            (PaidRisk::NonInvocation, RouteDisposition::Retired) => {}
            (PaidRisk::CatalogOnly | PaidRisk::NonInvocation, RouteDisposition::Excluded(id)) => {
                if !exclusion_ids.contains(id.as_str()) {
                    violations.push(format!(
                        "purpose `{}` references missing exclusion `{id}`",
                        purpose.purpose
                    ));
                }
            }
            (PaidRisk::CatalogOnly | PaidRisk::NonInvocation, _) => violations.push(format!(
                "non-invocation purpose `{}` maps to an execution boundary",
                purpose.purpose
            )),
            (PaidRisk::LocalOnly, RouteDisposition::Boundaries(ids)) if !ids.is_empty() => {
                for id in ids {
                    if !boundary_ids.contains(id.as_str()) {
                        violations.push(format!(
                            "local purpose `{}` references missing boundary `{id}`",
                            purpose.purpose
                        ));
                    }
                }
            }
            (PaidRisk::LocalOnly, RouteDisposition::Excluded(id)) => {
                if !exclusion_ids.contains(id.as_str()) {
                    violations.push(format!(
                        "local purpose `{}` references missing exclusion `{id}`",
                        purpose.purpose
                    ));
                }
            }
            (PaidRisk::LocalOnly, RouteDisposition::Boundaries(_) | RouteDisposition::Retired) => {
                violations.push(format!(
                    "local purpose `{}` has an empty execution route",
                    purpose.purpose
                ))
            }
        }
    }
}

fn unique_ids<'a>(
    ids: impl Iterator<Item = &'a str>,
    label: &str,
    violations: &mut Vec<String>,
) -> HashSet<&'a str> {
    let mut seen = HashSet::new();
    for id in ids {
        if !seen.insert(id) {
            violations.push(format!("duplicate {label} id `{id}`"));
        }
    }
    seen
}

fn validate_boundary(
    scope: &ValidationScope<'_>,
    contract: &ExecutionBoundaryContract,
    parsed_files: &mut HashMap<PathBuf, syn::File>,
    violations: &mut Vec<String>,
) {
    if contract.primitive_kind == PrimitiveKind::Unknown {
        violations.push(format!(
            "{}:{}: unknown primitive kind",
            contract.path, contract.item
        ));
        return;
    }
    if contract.primitive_kind == PrimitiveKind::NetworkConnect {
        violations.push(format!(
            "{}:{}: NetworkConnect is not a model execution primitive; register a NON_INVOCATIONS \
             row with AllowedExclusionOperation::NetworkProbe instead",
            contract.path, contract.item
        ));
        return;
    }
    let Some(file) = parse_registered_file(scope.input, contract.path, parsed_files, violations)
    else {
        return;
    };
    let matches = find_items(file, contract.item);
    if matches.len() != 1 {
        violations.push(format!(
            "{}:{}: expected exactly one AST item, found {}",
            contract.path,
            contract.item,
            matches.len()
        ));
        return;
    }
    let item = matches[0];
    let parameter = capability_parameter(item.signature, contract.capability_ident);
    match parameter {
        Some(parameter) if canonical_capability_type(file, parameter, contract.capability_type) => {
        }
        Some(_) => violations.push(format!(
            "{}:{}: capability `{}` must be the canonical by-value `crate::model_control::{}`",
            contract.path, contract.item, contract.capability_ident, contract.capability_type
        )),
        None => violations.push(format!(
            "{}:{}: missing capability parameter `{}`",
            contract.path, contract.item, contract.capability_ident
        )),
    }

    let mut facts = ItemFacts::new(
        contract.capability_ident,
        Some(contract.runtime_route),
        [contract.capability_ident.to_string()]
            .into_iter()
            .collect(),
        canonical_path_aliases(file),
    );
    facts.socket_aliases = Some(scope.socket_aliases);
    facts
        .post_builders
        .extend(signature_request_builders(item.signature));
    facts
        .http_clients
        .extend(signature_http_clients(item.signature));
    facts.visit_block(item.block);
    if facts.shadowed {
        violations.push(format!(
            "{}:{}: capability `{}` is shadowed",
            contract.path, contract.item, contract.capability_ident
        ));
    }
    if facts.assigned {
        violations.push(format!(
            "{}:{}: capability `{}` is assigned",
            contract.path, contract.item, contract.capability_ident
        ));
    }
    if facts.builder_flow_invalid {
        violations.push(format!(
            "{}:{}: request builder is shadowed, disconnected, or reassigned to a different flow",
            contract.path, contract.item
        ));
    }
    if facts.macro_sink {
        violations.push(format!(
            "{}:{}: model primitive is macro-wrapped",
            contract.path, contract.item
        ));
    }

    let primitive_count = facts.primitive_count(contract.primitive_kind);
    if primitive_count != contract.occurrences {
        violations.push(format!(
            "{}:{}: expected {} {:?} primitive(s), found {}",
            contract.path,
            contract.item,
            contract.occurrences,
            contract.primitive_kind,
            primitive_count
        ));
    }

    let (direct_uses, allowed_ident_uses) = match contract.consumption {
        CapabilityConsumption::BindHttpSend => (facts.bind_http_send, facts.bind_http_send),
        CapabilityConsumption::BindHttpOrProviderChat => (
            facts.bind_http_send + facts.provider_chat_argument,
            facts.bind_http_send + facts.provider_chat_argument,
        ),
        CapabilityConsumption::ProviderChatArgument => {
            (facts.provider_chat_argument, facts.provider_chat_argument)
        }
        CapabilityConsumption::SendCodexAppServer => {
            (facts.send_codex_app_server, facts.send_codex_app_server)
        }
        CapabilityConsumption::BindCommandSpawn => {
            (facts.bind_command_spawn, facts.bind_command_spawn)
        }
    };
    let expected_direct = match contract.consumption {
        CapabilityConsumption::BindHttpOrProviderChat => 2,
        _ => 1,
    };
    if direct_uses != expected_direct {
        violations.push(format!(
            "{}:{}: capability `{}` has {} direct consume path(s), expected {}",
            contract.path, contract.item, contract.capability_ident, direct_uses, expected_direct
        ));
    }
    let invocation_id_reads = if contract.consumption == CapabilityConsumption::BindCommandSpawn {
        facts.capability_invocation_id_reads
    } else {
        0
    };
    if facts.capability_invocation_id_reads > 1
        || facts.capability_uses != allowed_ident_uses + invocation_id_reads
    {
        violations.push(format!(
            "{}:{}: capability `{}` is borrowed, displaced, unused, or used outside its registered consume operation (uses={}, direct={})",
            contract.path,
            contract.item,
            contract.capability_ident,
            facts.capability_uses,
            allowed_ident_uses
        ));
    }
    if facts.raw_http_send != 0 || facts.raw_http_execute != 0 {
        violations.push(format!(
            "{}:{}: boundary contains detached raw HTTP execution (send={}, execute={})",
            contract.path, contract.item, facts.raw_http_send, facts.raw_http_execute,
        ));
    }
}

fn canonical_capability_type(file: &syn::File, ty: &Type, expected: &str) -> bool {
    let Type::Path(path) = ty else {
        return false;
    };
    if path.qself.is_some() {
        return false;
    }
    let segments: Vec<_> = path
        .path
        .segments
        .iter()
        .map(|segment| segment.ident.to_string())
        .collect();
    if MODEL_CONTROL_ROOTS
        .iter()
        .any(|root| segments == [*root, "model_control", expected])
    {
        return !file_defines_type(file, expected);
    }
    segments == [expected]
        && file_imports_model_control_type(file, expected)
        && !file_defines_type(file, expected)
}

/// The crate roots that name the one `model_control` module: `crate` inside
/// `rsid` (its facade re-exports this crate's module) and `rsid_store` inside
/// the daemon-family crates split out of `rsid` (#1021 P3, `rsid-providers`).
const MODEL_CONTROL_ROOTS: [&str; 2] = ["crate", "rsid_store"];

fn file_imports_model_control_type(file: &syn::File, expected: &str) -> bool {
    file.items.iter().any(|item| {
        let Item::Use(item_use) = item else {
            return false;
        };
        MODEL_CONTROL_ROOTS.iter().any(|root| {
            use_tree_contains(
                &item_use.tree,
                &mut Vec::new(),
                &[root, "model_control", expected],
            )
        })
    })
}

fn use_tree_contains(tree: &UseTree, prefix: &mut Vec<String>, expected: &[&str]) -> bool {
    match tree {
        UseTree::Path(path) => {
            prefix.push(path.ident.to_string());
            let found = use_tree_contains(&path.tree, prefix, expected);
            prefix.pop();
            found
        }
        UseTree::Name(name) => {
            prefix.push(name.ident.to_string());
            let found = prefix
                .iter()
                .map(String::as_str)
                .eq(expected.iter().copied());
            prefix.pop();
            found
        }
        UseTree::Rename(rename) => {
            prefix.push(rename.ident.to_string());
            let found = prefix
                .iter()
                .map(String::as_str)
                .eq(expected.iter().copied())
                && rename.rename == rename.ident;
            prefix.pop();
            found
        }
        UseTree::Group(group) => group
            .items
            .iter()
            .any(|tree| use_tree_contains(tree, prefix, expected)),
        UseTree::Glob(_) => false,
    }
}

fn canonical_path_aliases(file: &syn::File) -> HashMap<String, Vec<String>> {
    let mut aliases = HashMap::new();
    let mut ambiguous = HashSet::new();
    collect_use_aliases(&file.items, &mut aliases, &mut ambiguous);
    collect_type_aliases(&file.items, &mut aliases, &mut ambiguous);
    aliases
}

fn collect_use_aliases(
    items: &[Item],
    aliases: &mut HashMap<String, Vec<String>>,
    ambiguous: &mut HashSet<String>,
) {
    for item in items {
        match item {
            Item::Use(item_use) => {
                collect_use_tree_aliases(&item_use.tree, &mut Vec::new(), aliases, ambiguous);
            }
            Item::Mod(module) => {
                if let Some((_, nested)) = &module.content {
                    collect_use_aliases(nested, aliases, ambiguous);
                }
            }
            _ => {}
        }
    }
}

fn collect_use_tree_aliases(
    tree: &UseTree,
    prefix: &mut Vec<String>,
    aliases: &mut HashMap<String, Vec<String>>,
    ambiguous: &mut HashSet<String>,
) {
    match tree {
        UseTree::Path(path) => {
            prefix.push(path.ident.to_string());
            collect_use_tree_aliases(&path.tree, prefix, aliases, ambiguous);
            prefix.pop();
        }
        UseTree::Name(name) => {
            if name.ident == "self" {
                if let Some(parent) = prefix.last()
                    && parent != "self"
                {
                    insert_canonical_alias(parent.clone(), prefix.clone(), aliases, ambiguous);
                }
            } else {
                let mut canonical = prefix.clone();
                canonical.push(name.ident.to_string());
                insert_canonical_alias(name.ident.to_string(), canonical, aliases, ambiguous);
            }
        }
        UseTree::Rename(rename) => {
            if rename.ident == "self" {
                insert_canonical_alias(
                    rename.rename.to_string(),
                    prefix.clone(),
                    aliases,
                    ambiguous,
                );
            } else {
                let mut canonical = prefix.clone();
                canonical.push(rename.ident.to_string());
                insert_canonical_alias(rename.rename.to_string(), canonical, aliases, ambiguous);
            }
        }
        UseTree::Group(group) => {
            for tree in &group.items {
                collect_use_tree_aliases(tree, prefix, aliases, ambiguous);
            }
        }
        UseTree::Glob(_) => {}
    }
}

fn collect_type_aliases(
    items: &[Item],
    aliases: &mut HashMap<String, Vec<String>>,
    ambiguous: &mut HashSet<String>,
) {
    for item in items {
        match item {
            Item::Type(alias) => {
                if let Some(canonical) = resolved_type_path_segments(&alias.ty, aliases) {
                    insert_canonical_alias(alias.ident.to_string(), canonical, aliases, ambiguous);
                }
            }
            Item::Mod(module) => {
                if let Some((_, nested)) = &module.content {
                    collect_type_aliases(nested, aliases, ambiguous);
                }
            }
            _ => {}
        }
    }
}

fn insert_canonical_alias(
    local: String,
    canonical: Vec<String>,
    aliases: &mut HashMap<String, Vec<String>>,
    ambiguous: &mut HashSet<String>,
) {
    if ambiguous.contains(&local) {
        return;
    }
    match aliases.get(&local) {
        Some(existing) if existing != &canonical => {
            aliases.remove(&local);
            ambiguous.insert(local);
        }
        Some(_) => {}
        None => {
            aliases.insert(local, canonical);
        }
    }
}

fn file_defines_type(file: &syn::File, expected: &str) -> bool {
    file.items.iter().any(|item| match item {
        Item::Struct(item) => item.ident == expected,
        Item::Enum(item) => item.ident == expected,
        Item::Type(item) => item.ident == expected,
        Item::Union(item) => item.ident == expected,
        Item::Mod(module) => module.content.as_ref().is_some_and(|(_, items)| {
            items.iter().any(|item| match item {
                Item::Struct(item) => item.ident == expected,
                Item::Enum(item) => item.ident == expected,
                Item::Type(item) => item.ident == expected,
                Item::Union(item) => item.ident == expected,
                _ => false,
            })
        }),
        _ => false,
    })
}

fn validate_exclusion(
    scope: &ValidationScope<'_>,
    contract: &NonInvocationContract,
    parsed_files: &mut HashMap<PathBuf, syn::File>,
    violations: &mut Vec<String>,
) {
    if parse_registered_file(scope.input, contract.path, parsed_files, violations).is_none() {
        return;
    }
    let file_path = scope.input.repo_root.join(contract.path);
    let parsed: &HashMap<PathBuf, syn::File> = parsed_files;
    let Some(file) = parsed.get(&file_path) else {
        return;
    };
    let workspace = WorkspaceFiles {
        parsed,
        path: &file_path,
    };
    let matches = find_items(file, contract.item);
    let Some((item, facts)) = resolve_exclusion_item(file, &matches, scope) else {
        violations.push(format!(
            "{}:{}: expected exactly one exclusion AST item, found {}",
            contract.path,
            contract.item,
            matches.len()
        ));
        return;
    };
    let allowed_loopback_send_macro = contract.allowed_operation
        == AllowedExclusionOperation::LoopbackModelPost
        && facts.loopback_bound_posts == contract.occurrences
        && facts.bound_post_raw_send == contract.occurrences;
    if facts.macro_sink && !allowed_loopback_send_macro {
        violations.push(format!(
            "{}:{}: exclusion contains a macro-wrapped sink",
            contract.path, contract.item
        ));
    }
    let transport_factory_proof = contract.allowed_operation
        == AllowedExclusionOperation::TransportSpawn
        && transport_factory_proves_app_server(file, item.block, contract.proof_ident);
    let proof_present = match contract.allowed_operation {
        AllowedExclusionOperation::HttpGetProbe => {
            operation_proof_count(&facts.get_operation_proofs, contract.proof_ident, false)
                == contract.occurrences
        }
        AllowedExclusionOperation::NonModelHttpPost => {
            direct_operation_ident_count(&facts.post_operation_idents, contract.proof_ident)
                == contract.occurrences
                && !facts.local_bindings.contains(contract.proof_ident)
                && !facts.assigned_bindings.contains(contract.proof_ident)
                && validate_non_model_post_constant(
                    contract.path,
                    contract.item,
                    item.module_items,
                    contract.proof_ident,
                    violations,
                )
        }
        AllowedExclusionOperation::EgressVettedHttpPost => {
            egress_seam_is_named(contract, violations)
                && egress_post_is_vetted(item.block, contract.proof_ident, contract.occurrences)
        }
        AllowedExclusionOperation::CredentialHttpProbe => {
            credential_probe_is_bounded(item.block, contract.proof_ident)
        }
        AllowedExclusionOperation::BedrockSetupHttpProbe => {
            bedrock_setup_probe_is_bounded(item.block, contract.proof_ident)
        }
        AllowedExclusionOperation::TransportSpawn if transport_factory_proof => true,
        _ => {
            let utility = contract.allowed_operation == AllowedExclusionOperation::UtilityCliSpawn;
            if utility {
                // #932: the utility arm classifies its own proof; it never
                // reads the token-matched `operation_proofs`.
                utility_direct_proof_holds(file, item, contract.proof_ident, workspace)
                    || constructor_helper_proves(file, item, contract.proof_ident)
            } else {
                facts
                    .operation_proofs
                    .iter()
                    .any(|proof| direct_proof_matches(proof, contract.proof_ident))
            }
        }
    };
    let no_model_family =
        facts.provider_chat == 0 && facts.appserver_calls == 0 && facts.raw_http_execute == 0;
    let allowed = proof_present
        && !facts.builder_flow_invalid
        && match contract.allowed_operation {
            AllowedExclusionOperation::CatalogOnly => {
                facts.post == 0 && facts.spawn == 0 && facts.raw_http_send == 0 && no_model_family
            }
            AllowedExclusionOperation::HttpGetProbe => {
                facts.get == contract.occurrences
                    && facts.bound_get_raw_send == contract.occurrences
                    && facts.post == 0
                    && facts.spawn == 0
                    && no_model_family
            }
            AllowedExclusionOperation::NetworkProbe => {
                facts.network_connect == contract.occurrences
                    && facts.post == 0
                    && facts.spawn == 0
                    && facts.raw_http_send == 0
                    && no_model_family
            }
            AllowedExclusionOperation::TransportSpawn => {
                facts.spawn == contract.occurrences
                    && (facts.transport_spawn == contract.occurrences || transport_factory_proof)
                    && facts.post == 0
                    && facts.raw_http_send == 0
                    && no_model_family
            }
            AllowedExclusionOperation::UtilityCliSpawn => {
                facts.spawn == contract.occurrences
                    && !facts.model_executable
                    && facts.post == 0
                    && facts.raw_http_send == 0
                    && facts.network_connect == 0
                    && no_model_family
            }
            AllowedExclusionOperation::LoopbackModelPost => {
                facts.post == contract.occurrences
                    && facts.loopback_bound_posts == contract.occurrences
                    && facts.bound_post_raw_send == contract.occurrences
                    && facts.spawn == 0
                    && no_model_family
            }
            AllowedExclusionOperation::NonModelHttpPost => {
                facts.post == contract.occurrences
                    && facts.bound_post_raw_send == contract.occurrences
                    && !facts.model_endpoint
                    && facts.spawn == 0
                    && no_model_family
            }
            AllowedExclusionOperation::EgressVettedHttpPost => {
                facts.post == contract.occurrences
                    && facts.raw_http_send == contract.occurrences
                    && facts.raw_http_execute == 0
                    && !facts.model_endpoint
                    && facts.spawn == 0
                    && facts.network_connect == 0
                    && no_model_family
            }
            AllowedExclusionOperation::CredentialHttpProbe => {
                facts.post == contract.occurrences
                    && facts.get == 3
                    && facts.raw_http_send == contract.occurrences
                    && !facts.assigned_bindings.contains("request")
                    && facts.spawn == 0
                    && no_model_family
            }
            AllowedExclusionOperation::BedrockSetupHttpProbe => {
                facts.post == contract.occurrences
                    && facts.get == 0
                    && facts.raw_http_send == contract.occurrences
                    && facts.bound_post_raw_send == contract.occurrences
                    && !facts.assigned_bindings.contains("request")
                    && !facts.assigned_bindings.contains("url")
                    && facts.spawn == 0
                    && no_model_family
            }
        };
    if !allowed {
        violations.push(format!(
            "{}:{}: exclusion predicate {:?} failed (proof={}, proof_ident={}, post={}, get={}, spawn={}, chat={}, appserver={}, raw_send={}, bound_post={}, bound_get={}, loopback_bound={}, transport_bound={}, network_connect={})",
            contract.path,
            contract.item,
            contract.allowed_operation,
            proof_present,
            contract.proof_ident,
            facts.post,
            facts.get,
            facts.spawn,
            facts.provider_chat,
            facts.appserver_calls,
            facts.raw_http_send,
            facts.bound_post_raw_send,
            facts.bound_get_raw_send,
            facts.loopback_bound_posts,
            facts.transport_spawn,
            facts.network_connect,
        ));
    }
}

/// The one item an `EgressVettedHttpPost` row may name: the hop every Harness
/// egress request takes (hub #7522). A POST to a URL that is not a source
/// literal is admitted there and nowhere else, as `ADMITTED_CLI_SEAM` is the
/// one sealed CLI spawn.
const EGRESS_POST_SEAM: (&str, &str) = (
    "crates/rsid-providers/src/harness_api/egress.rs",
    "EgressFetcher::send_vetted",
);

fn egress_seam_is_named(contract: &NonInvocationContract, violations: &mut Vec<String>) -> bool {
    if (contract.path, contract.item) == EGRESS_POST_SEAM {
        return true;
    }
    violations.push(format!(
        "{}:{}: AllowedExclusionOperation::EgressVettedHttpPost is reserved for {}:{}; send \
         the request through EgressFetcher::open, or register a fixed-host POST as \
         AllowedExclusionOperation::NonModelHttpPost with a literal URL constant",
        contract.path, contract.item, EGRESS_POST_SEAM.0, EGRESS_POST_SEAM.1
    ));
    false
}

/// The shape that makes the egress hop's POST safe to send to a URL no source
/// literal names. The item must call the vetting method `proof_ident` on
/// `self` once per POST, and build its HTTP client with exactly one
/// `.redirect(..Policy::none())`, one `.no_proxy()` and one
/// `.resolve_to_addrs(..)` (the pin to the vetted addresses). A second
/// redirect policy, a `.proxy(..)`, a relaxed TLS check or any of those calls
/// hidden in macro tokens fails the proof.
fn egress_post_is_vetted(block: &Block, proof_ident: &str, occurrences: usize) -> bool {
    #[derive(Default)]
    struct HopShape<'a> {
        proof_ident: &'a str,
        vets: usize,
        redirects_off: usize,
        no_proxy: usize,
        pins: usize,
        weakened: bool,
        /// The immutable binding the vetting call's answer is bound to
        /// (`let pinned = self.vet(..).await?;`), once seen.
        vetted_binding: Option<String>,
        /// How many patterns bind that name anywhere in the item: one means
        /// the pin cannot read a shadowing or rebound value.
        binding_patterns: HashMap<String, usize>,
        /// The binding each `.resolve_to_addrs(_, &binding)` pins, `None` for
        /// an argument that is not a plain borrow of a local, and whether the
        /// vetted binding already existed at that pin.
        pin_sources: Vec<Option<(String, bool)>>,
        vet_hops: Vec<Option<String>>,
        sent_urls: Vec<Option<String>>,
        scoped_hosts: Vec<(String, String)>,
        pin_hosts: Vec<Option<String>>,
        host_shadowed: bool,
        host_mutable: bool,
        host_names: HashSet<String>,
        mutated_roots: HashSet<String>,
        url_assigned: bool,
        macro_bound: HashSet<String>,
    }
    impl<'ast> HopShape<'_> {
        fn note_mutated_place(&mut self, place: &Expr) {
            if let Some(root) = place_root(place, &mut self.url_assigned) {
                self.mutated_roots.insert(root);
            }
        }
    }
    impl<'ast> Visit<'ast> for HopShape<'_> {
        fn visit_local(&mut self, node: &'ast Local) {
            if let (Pat::Ident(binding), Some(init)) = (&node.pat, &node.init)
                && binding.by_ref.is_none()
                && binding.mutability.is_none()
                && binding.subpat.is_none()
                && self.vetted_binding.is_none()
                && is_self_call_result(&init.expr, self.proof_ident)
            {
                self.vetted_binding = Some(binding.ident.to_string());
            }
            visit::visit_local(self, node);
        }

        fn visit_expr_if(&mut self, node: &'ast syn::ExprIf) {
            let scope = match node.cond.as_ref() {
                Expr::Let(cond) => host_target_hop(&cond.expr).map(|hop| (cond, hop)),
                _ => None,
            };
            let Some((cond, hop)) = scope else {
                visit::visit_expr_if(self, node);
                return;
            };
            self.visit_pat(&cond.pat);
            self.visit_expr(&cond.expr);
            let depth = self.scoped_hosts.len();
            let mut names = PatNames::default();
            names.visit_pat(&cond.pat);
            self.host_mutable |= names.mutable;
            self.host_names.extend(names.names.iter().cloned());
            self.scoped_hosts
                .extend(names.names.into_iter().map(|name| (name, hop.clone())));
            self.visit_block(&node.then_branch);
            self.scoped_hosts.truncate(depth);
            if let Some((_, otherwise)) = &node.else_branch {
                self.visit_expr(otherwise);
            }
        }

        fn visit_pat_ident(&mut self, node: &'ast PatIdent) {
            let name = node.ident.to_string();
            if self.scoped_hosts.iter().any(|(host, _)| *host == name) {
                self.host_shadowed = true;
            }
            *self
                .binding_patterns
                .entry(node.ident.to_string())
                .or_default() += 1;
            visit::visit_pat_ident(self, node);
        }

        fn visit_expr_assign(&mut self, node: &'ast ExprAssign) {
            self.note_mutated_place(&node.left);
            visit::visit_expr_assign(self, node);
        }

        fn visit_expr_binary(&mut self, node: &'ast ExprBinary) {
            if is_compound_assignment(&node.op) {
                self.note_mutated_place(&node.left);
            }
            visit::visit_expr_binary(self, node);
        }

        fn visit_expr_reference(&mut self, node: &'ast ExprReference) {
            if node.mutability.is_some() {
                self.note_mutated_place(&node.expr);
            }
            visit::visit_expr_reference(self, node);
        }

        fn visit_expr_call(&mut self, node: &'ast ExprCall) {
            if let Expr::Path(path) = node.func.as_ref()
                && path_names_request_verb(&path.path)
            {
                self.weakened = true;
            }
            visit::visit_expr_call(self, node);
        }

        fn visit_expr_path(&mut self, node: &'ast ExprPath) {
            if node.path.segments.len() > 1 && path_names_request_verb(&node.path) {
                self.weakened = true;
            }
            visit::visit_expr_path(self, node);
        }

        fn visit_expr_method_call(&mut self, node: &'ast ExprMethodCall) {
            let name = node.method.to_string();
            if name.starts_with("set_") || name.ends_with("_mut") {
                self.note_mutated_place(&node.receiver);
            }
            match name.as_str() {
                vet if vet == self.proof_ident && expr_is_ident(&node.receiver, "self") => {
                    self.vets += 1;
                    self.vet_hops.push(match node.args.first() {
                        Some(Expr::Reference(borrow)) if borrow.mutability.is_none() => {
                            direct_path_ident(&borrow.expr)
                        }
                        _ => None,
                    });
                }
                "get" | "post" | "delete" | "put" | "patch" | "head" if node.args.len() == 1 => {
                    self.sent_urls.push(hop_url_owner(&node.args[0]));
                }
                "request" | "execute" => self.weakened = true,
                "redirect" => {
                    if node.args.len() == 1 && expression_is_redirect_policy_none(&node.args[0]) {
                        self.redirects_off += 1;
                    } else {
                        self.weakened = true;
                    }
                }
                "no_proxy" if node.args.is_empty() => self.no_proxy += 1,
                "resolve_to_addrs" => {
                    self.pins += 1;
                    let source = match node.args.iter().nth(1) {
                        Some(Expr::Reference(borrow)) if borrow.mutability.is_none() => {
                            expression_ident(&borrow.expr)
                        }
                        _ => None,
                    };
                    self.pin_sources
                        .push(source.map(|ident| (ident, self.vetted_binding.is_some())));
                    let host = match node.args.first() {
                        Some(Expr::Reference(borrow)) if borrow.mutability.is_none() => {
                            direct_path_ident(&borrow.expr)
                        }
                        Some(other) => direct_path_ident(other),
                        None => None,
                    };
                    self.pin_hosts.push(host.and_then(|host| {
                        self.scoped_hosts
                            .iter()
                            .rev()
                            .find(|(name, _)| *name == host)
                            .map(|(_, hop)| hop.clone())
                    }));
                }
                "proxy"
                | "danger_accept_invalid_certs"
                | "danger_accept_invalid_hostnames"
                | "resolve"
                | "dns_resolver" => self.weakened = true,
                _ => {}
            }
            visit::visit_expr_method_call(self, node);
        }

        fn visit_macro(&mut self, node: &'ast syn::Macro) {
            let compact: String = node
                .tokens
                .to_string()
                .chars()
                .filter(|character| !character.is_whitespace())
                .collect();
            let hidden_request = REQUEST_VERBS.iter().any(|verb| {
                compact.contains(&format!(".{verb}(")) || compact.contains(&format!("::{verb}("))
            });
            if hidden_request
                || [
                    ".redirect(",
                    ".proxy(",
                    ".no_proxy(",
                    ".resolve(",
                    ".resolve_to_addrs(",
                    ".dns_resolver(",
                    ".danger_accept_invalid_",
                    "Client::builder(",
                    "Client::new(",
                ]
                .iter()
                .any(|needle| compact.contains(needle))
            {
                self.weakened = true;
            }
            let mut tokens = MacroTokens::default();
            scan_macro_tokens(node.tokens.clone(), &mut tokens);
            self.weakened |= tokens.declares || tokens.field_assigned;
            self.macro_bound.extend(tokens.bound);
            visit::visit_macro(self, node);
        }
    }

    let mut shape = HopShape {
        proof_ident,
        ..HopShape::default()
    };
    shape.visit_block(block);
    // The pin must carry the vetted addresses and nothing else: the second
    // argument is a borrow of the one immutable binding the vetting call was
    // bound to, bound before the pin and by no other pattern (hub review
    // #7624 N1). Which addresses `vet` returns is `vet`'s own contract, tested
    // where it is defined.
    let pinned_to_the_vetted_addresses = match (&shape.vetted_binding, shape.pin_sources.as_slice())
    {
        (Some(vetted), [Some((pinned, bound_before))]) => {
            vetted == pinned
                && *bound_before
                && shape.binding_patterns.get(vetted).copied() == Some(1)
                && !shape.macro_bound.contains(vetted)
                && !shape.mutated_roots.contains(vetted)
        }
        _ => false,
    };
    // #7678: the request URL and the pinned host both come from the one hop `vet` receives.
    let sent_to_the_vetted_hop = match shape.vet_hops.first() {
        Some(Some(hop)) => {
            shape
                .vet_hops
                .iter()
                .all(|vetted| vetted.as_ref() == Some(hop))
                && !shape.sent_urls.is_empty()
                && shape
                    .sent_urls
                    .iter()
                    .all(|sent| sent.as_ref() == Some(hop))
                && !shape.binding_patterns.contains_key(hop)
                && !shape.host_shadowed
                && !shape.host_mutable
                && !shape.url_assigned
                && !shape.mutated_roots.contains(hop)
                && !shape.macro_bound.contains(hop)
                && shape.host_names.is_disjoint(&shape.macro_bound)
                && matches!(shape.pin_hosts.as_slice(), [Some(pinned)] if pinned == hop)
        }
        _ => false,
    };
    !shape.weakened
        && sent_to_the_vetted_hop
        && shape.vets == occurrences
        && shape.redirects_off == 1
        && shape.no_proxy == 1
        && shape.pins == 1
        && pinned_to_the_vetted_addresses
}

#[derive(Default)]
struct PatNames {
    names: Vec<String>,
    mutable: bool,
}

impl<'ast> Visit<'ast> for PatNames {
    fn visit_pat_ident(&mut self, node: &'ast PatIdent) {
        self.mutable |= node.mutability.is_some();
        self.names.push(node.ident.to_string());
        visit::visit_pat_ident(self, node);
    }
}

const REQUEST_VERBS: [&str; 9] = [
    "get", "post", "put", "patch", "delete", "head", "request", "execute", "send",
];

fn path_names_request_verb(path: &syn::Path) -> bool {
    path.segments
        .last()
        .is_some_and(|segment| REQUEST_VERBS.iter().any(|verb| segment.ident == *verb))
}

fn is_compound_assignment(op: &syn::BinOp) -> bool {
    use syn::BinOp::{
        AddAssign, BitAndAssign, BitOrAssign, BitXorAssign, DivAssign, MulAssign, RemAssign,
        ShlAssign, ShrAssign, SubAssign,
    };
    matches!(
        op,
        AddAssign(_)
            | SubAssign(_)
            | MulAssign(_)
            | DivAssign(_)
            | RemAssign(_)
            | BitXorAssign(_)
            | BitAndAssign(_)
            | BitOrAssign(_)
            | ShlAssign(_)
            | ShrAssign(_)
    )
}

fn place_root(place: &Expr, url_field: &mut bool) -> Option<String> {
    match place {
        Expr::Field(field) => {
            if matches!(&field.member, syn::Member::Named(member) if member == "url") {
                *url_field = true;
            }
            place_root(&field.base, url_field)
        }
        Expr::Index(index) => place_root(&index.expr, url_field),
        Expr::Paren(inner) => place_root(&inner.expr, url_field),
        Expr::Group(inner) => place_root(&inner.expr, url_field),
        Expr::Unary(inner) => place_root(&inner.expr, url_field),
        Expr::Reference(inner) => place_root(&inner.expr, url_field),
        Expr::Tuple(tuple) => tuple
            .elems
            .iter()
            .filter_map(|element| place_root(element, url_field))
            .next(),
        other => direct_path_ident(other),
    }
}

#[derive(Default)]
struct MacroTokens {
    bound: HashSet<String>,
    declares: bool,
    field_assigned: bool,
}

fn scan_macro_tokens(tokens: proc_macro2::TokenStream, found: &mut MacroTokens) {
    use proc_macro2::{Spacing, TokenTree};
    let trees: Vec<TokenTree> = tokens.into_iter().collect();
    for (index, tree) in trees.iter().enumerate() {
        match tree {
            TokenTree::Group(group) => scan_macro_tokens(group.stream(), found),
            TokenTree::Ident(ident) => {
                let word = ident.to_string();
                if matches!(word.as_str(), "let" | "macro_rules") {
                    found.declares = true;
                }
                if matches!(word.as_str(), "mut" | "ref")
                    && let Some(TokenTree::Ident(next)) = trees.get(index + 1)
                {
                    found.bound.insert(next.to_string());
                }
                let assigned = matches!(
                    trees.get(index + 1),
                    Some(TokenTree::Punct(punct))
                        if punct.as_char() == '=' && punct.spacing() == Spacing::Alone
                );
                if assigned {
                    found.bound.insert(word);
                    found.field_assigned |= matches!(
                        index.checked_sub(1).and_then(|before| trees.get(before)),
                        Some(TokenTree::Punct(punct)) if punct.as_char() == '.'
                    );
                }
            }
            _ => {}
        }
    }
}

fn hop_url_owner(expression: &Expr) -> Option<String> {
    match expression {
        Expr::Paren(inner) => hop_url_owner(&inner.expr),
        // #7467: stringify! keeps this syn method name out of the git fetch/clone source scan.
        Expr::MethodCall(call) if call.method == stringify!(clone) && call.args.is_empty() => {
            hop_url_owner(&call.receiver)
        }
        Expr::Field(field) if matches!(&field.member, syn::Member::Named(member) if member == "url") => {
            direct_path_ident(&field.base)
        }
        _ => None,
    }
}

fn host_target_hop(expression: &Expr) -> Option<String> {
    let Expr::Call(call) = expression else {
        return None;
    };
    let Expr::Path(path) = call.func.as_ref() else {
        return None;
    };
    (path.path.is_ident("host_target") && call.args.len() == 1)
        .then(|| hop_url_owner(&call.args[0]))
        .flatten()
}

/// `self.<proof_ident>(..)`, possibly followed by `.await` and `?`: the
/// expression a vetted-address binding is initialised from.
fn is_self_call_result(expression: &Expr, proof_ident: &str) -> bool {
    match expression {
        Expr::Await(awaited) => is_self_call_result(&awaited.base, proof_ident),
        Expr::Try(attempt) => is_self_call_result(&attempt.expr, proof_ident),
        Expr::Paren(inner) => is_self_call_result(&inner.expr, proof_ident),
        Expr::MethodCall(call) => {
            call.method == proof_ident && expr_is_ident(&call.receiver, "self")
        }
        _ => false,
    }
}

/// `Policy::none()` by any path ending in those two segments
/// (`reqwest::redirect::Policy::none()`), with no argument.
fn expression_is_redirect_policy_none(expression: &Expr) -> bool {
    let Expr::Call(call) = expression else {
        return false;
    };
    let Expr::Path(path) = call.func.as_ref() else {
        return false;
    };
    let segments: Vec<String> = path
        .path
        .segments
        .iter()
        .map(|segment| segment.ident.to_string())
        .collect();
    call.args.is_empty() && segments.ends_with(&["Policy".to_string(), "none".to_string()])
}

fn method<'a>(expr: &'a Expr, name: &str) -> Option<&'a ExprMethodCall> {
    match expr {
        Expr::MethodCall(call) if call.method == name && call.args.len() == 1 => Some(call),
        _ => None,
    }
}

fn macro_matches(expr: &Expr, path: &[&str], tokens: &str) -> bool {
    let Expr::Macro(expr) = expr else {
        return false;
    };
    expr.mac
        .path
        .segments
        .iter()
        .map(|segment| segment.ident.to_string())
        .eq(path.iter().copied())
        && expr.mac.tokens.to_string()
            == tokens
                .parse::<proc_macro2::TokenStream>()
                .expect("probe proof tokens")
                .to_string()
}

/// Both operator credential checks use fixed one-token payloads. Their URL
/// and request identity are checked separately at each source-bound send.
fn bounded_probe_post(expr: &Expr, setup: bool) -> bool {
    let Some(json) = method(expr, "json") else {
        return false;
    };
    let Some(Expr::Reference(payload)) = json.args.first() else {
        return false;
    };
    if payload.mutability.is_some()
        || !macro_matches(
            &payload.expr,
            &["serde_json", "json"],
            if setup {
                r#"{
            "anthropic_version": "bedrock-2023-05-31",
            "max_tokens": 1,
            "messages": [{"role": "user", "content": "ping"}],
        }"#
            } else {
                r#"{
            "model": crate::bedrock::BEDROCK_DEFAULT_MODEL,
            "max_tokens": 1,
            "messages": [{"role": "user", "content": "ping"}],
        }"#
            },
        )
    {
        return false;
    }
    let Some(auth) = method(&json.receiver, "bearer_auth") else {
        return false;
    };
    let Some(Expr::MethodCall(secret)) = auth.args.first() else {
        return false;
    };
    if secret.method != "expose"
        || !secret.args.is_empty()
        || !expr_is_ident(&secret.receiver, "secret")
    {
        return false;
    }
    let Some(post) = method(&auth.receiver, "post") else {
        return false;
    };
    expr_is_ident(&post.receiver, "http")
        && if setup {
            expr_is_ident(post.args.first().expect("one POST argument"), "url")
        } else {
            macro_matches(
                post.args.first().expect("one POST argument"),
                &["format"],
                r#""{base}/openai/v1/chat/completions""#,
            )
        }
}

/// This credential check mixes catalog GETs with a bounded Bedrock model POST.
/// Keep its request identity and POST payload explicit rather than treating it
/// as a non-model HTTP operation.
fn credential_probe_is_bounded(block: &Block, proof_ident: &str) -> bool {
    struct ProbeShape {
        requests: usize,
        bounded: bool,
        sends: usize,
    }
    impl<'ast> Visit<'ast> for ProbeShape {
        fn visit_local(&mut self, local: &'ast Local) {
            if let Pat::Ident(ident) = &local.pat
                && ident.ident == "request"
            {
                self.requests += 1;
                if ident.mutability.is_none()
                    && let Some(init) = &local.init
                    && let Expr::Match(request) = init.expr.as_ref()
                    && expr_is_ident(&request.expr, "slot")
                    && request.arms.len() == 5
                {
                    self.bounded = request.arms.iter().any(|arm| {
                        let Pat::Path(pattern) = &arm.pat else {
                            return false;
                        };
                        let is_bedrock = pattern
                            .path
                            .segments
                            .iter()
                            .map(|segment| segment.ident.to_string())
                            .eq(["Slot", "Bedrock"]);
                        if !is_bedrock {
                            return false;
                        }
                        let Expr::Block(body) = arm.body.as_ref() else {
                            return false;
                        };
                        matches!(body.block.stmts.last(), Some(syn::Stmt::Expr(expr, None)) if bounded_probe_post(expr, false))
                    });
                }
            }
            visit::visit_local(self, local);
        }
        fn visit_expr_method_call(&mut self, call: &'ast ExprMethodCall) {
            if call.method == "send"
                && call.args.is_empty()
                && expr_is_ident(&call.receiver, "request")
            {
                self.sends += 1;
            }
            visit::visit_expr_method_call(self, call);
        }
    }
    let mut shape = ProbeShape {
        requests: 0,
        bounded: false,
        sends: 0,
    };
    shape.visit_block(block);
    proof_ident == "BEDROCK_DEFAULT_MODEL"
        && shape.requests == 1
        && shape.bounded
        && shape.sends == 1
}

fn bedrock_setup_probe_is_bounded(block: &Block, proof_ident: &str) -> bool {
    fn bounded_url(expr: &Expr) -> bool {
        let Expr::Match(url) = expr else {
            return false;
        };
        let Expr::Reference(base) = url.expr.as_ref() else {
            return false;
        };
        let Expr::Field(field) = base.expr.as_ref() else {
            return false;
        };
        if base.mutability.is_some()
            || !expr_is_ident(&field.base, "self")
            || !matches!(&field.member, syn::Member::Named(ident) if ident == "base")
            || url.arms.len() != 2
        {
            return false;
        }
        let some = &url.arms[0];
        let none = &url.arms[1];
        let Pat::TupleStruct(pattern) = &some.pat else {
            return false;
        };
        if !pattern.path.is_ident("Some")
            || pattern.elems.len() != 1
            || !matches!(pattern.elems.first(), Some(Pat::Ident(ident)) if ident.ident == "base" && ident.mutability.is_none() && ident.by_ref.is_none() && ident.subpat.is_none())
            // syn represents a bare unit variant as an identifier pattern.
            || !matches!(&none.pat, Pat::Ident(ident) if ident.ident == "None" && ident.mutability.is_none() && ident.by_ref.is_none() && ident.subpat.is_none())
            || !macro_matches(
                &some.body,
                &["format"],
                r#""{base}/model/{}/invoke", model.replace(':', "%3A")"#,
            )
        {
            return false;
        }
        let Expr::Call(call) = none.body.as_ref() else {
            return false;
        };
        matches!(call.func.as_ref(), Expr::Path(path) if path.path.segments.iter().map(|segment| segment.ident.to_string()).eq(["crate", "bedrock", "runtime_invoke_url"]))
            && call.args.len() == 3
            && expr_is_ident(&call.args[0], "region")
            && expr_is_ident(&call.args[1], "model")
            && matches!(&call.args[2], Expr::Lit(lit) if matches!(&lit.lit, syn::Lit::Bool(value) if !value.value))
    }

    #[derive(Default)]
    struct ProbeShape {
        requests: usize,
        urls: usize,
        bounded_request: bool,
        bounded_url: bool,
        sends: usize,
    }
    impl<'ast> Visit<'ast> for ProbeShape {
        fn visit_local(&mut self, local: &'ast Local) {
            if let Pat::Ident(ident) = &local.pat {
                if ident.ident == "request" {
                    self.requests += 1;
                    self.bounded_request = ident.mutability.is_none()
                        && local
                            .init
                            .as_ref()
                            .is_some_and(|init| bounded_probe_post(&init.expr, true));
                } else if ident.ident == "url" {
                    self.urls += 1;
                    self.bounded_url = ident.mutability.is_none()
                        && local
                            .init
                            .as_ref()
                            .is_some_and(|init| bounded_url(&init.expr));
                }
            }
            visit::visit_local(self, local);
        }

        fn visit_expr_method_call(&mut self, call: &'ast ExprMethodCall) {
            if call.method == "send"
                && call.args.is_empty()
                && expr_is_ident(&call.receiver, "request")
            {
                self.sends += 1;
            }
            visit::visit_expr_method_call(self, call);
        }
    }
    let mut shape = ProbeShape::default();
    shape.visit_block(block);
    proof_ident == "runtime_invoke_url"
        && shape.requests == 1
        && shape.urls == 1
        && shape.bounded_request
        && shape.bounded_url
        && shape.sends == 1
}

fn transport_factory_proves_app_server(file: &syn::File, block: &Block, name: &str) -> bool {
    let mut caller = ItemFacts::new("", None, HashSet::new(), canonical_path_aliases(file));
    caller.visit_block(block);
    if caller.spawn_command_proofs.len() != 1
        || !caller.spawn_command_proofs[0].contains(&format!("ident:{name}"))
        || caller.model_executable
    {
        return false;
    }
    let matches = find_items(file, name);
    if matches.len() != 1 {
        return false;
    }
    let mut factory = ItemFacts::new("", None, HashSet::new(), canonical_path_aliases(file));
    factory.visit_block(matches[0].block);
    factory.transport_commands.len() == 1
        && factory.process_commands.len() == 1
        && !factory.model_executable
        && factory.spawn == 0
        && factory.post == 0
        && factory.provider_chat == 0
        && factory.appserver_calls == 0
}

/// #911: a behaviour-neutral extraction of the command construction into a
/// same-file helper keeps the proof. The registered item may call exactly the
/// helpers it names in one level; a helper counts only when it is one unique
/// non-test item that reaches the proof constructor and is itself a pure
/// constructor (no spawn, send, model executable or model-family call), so the
/// item's own spawn is still the only one the predicate counts.
///
/// Hub #6312: the callee must resolve to that helper. A name the item binds or
/// imports itself (see `shadowed_callee_names`), or a helper outside the item's
/// own module, is refused rather than resolved.
///
/// #921 (hub #6313/#6314): if ANY callee of the item is shadowed, the whole
/// helper path is refused, not just that callee. The helper must CALL the
/// proof constructor (a one-segment call edge that its own bindings and
/// imports do not shadow); a bare path or a string literal naming it is not a
/// reach. A helper that opens a TCP connection is not a pure constructor.
fn constructor_helper_proves(file: &syn::File, item: AstItem<'_>, proof_ident: &str) -> bool {
    let callees = one_segment_callees(item.block);
    let shadowed = shadowed_callee_names(file, item);
    if shadowed.contains(SHADOW_GLOB) || callees.iter().any(|name| shadowed.contains(name)) {
        return false;
    }
    callees
        .iter()
        .filter(|name| name.as_str() != proof_ident)
        .any(|name| helper_calls_constructor_purely(file, item, name, proof_ident))
}

fn helper_calls_constructor_purely(
    file: &syn::File,
    item: AstItem<'_>,
    name: &str,
    proof_ident: &str,
) -> bool {
    let matches = find_items(file, name);
    if matches.len() != 1
        || !std::ptr::eq(matches[0].module_items, item.module_items)
        || !sole_unconditional_fn(item.module_items, name)
    {
        return false;
    }
    let helper_item = matches[0];
    let helper_shadowed = shadowed_callee_names(file, helper_item);
    if helper_shadowed.contains(SHADOW_GLOB) || helper_shadowed.contains(proof_ident) {
        return false;
    }
    if !one_segment_callees(helper_item.block).contains(proof_ident) {
        return false;
    }
    // #932: the helper produces the proved command too, so it must not be
    // generic, and it is traced like a constructor: the registered
    // constructor it calls and every other fn it reaches are read.
    if signature_is_generic(helper_item.signature) {
        return false;
    }
    fn_is_pure_constructor(file, item.module_items, name, &mut HashSet::new(), 0)
        && constructor_body_is_pure(file, item.module_items, proof_ident)
}

/// #923 (hub #6322): the helper's unshadowed call edge resolves to a fn in
/// the item's own module, so that fn's body is read too. It must be the one
/// non-test fn of that name in the file, carry no `cfg`, sit in the item's
/// module and be as pure as the helper. A constructor the file does not
/// define (reached only through a module glob, a macro or a prelude) is
/// refused.
///
/// #932 (hub #6365 item 2): the registered constructor must not be generic
/// (`signature_is_generic`): what it builds would depend on a type its caller
/// picks. Item 3: what it calls is read too (`fn_is_pure_constructor`).
fn constructor_body_is_pure(file: &syn::File, module_items: &[Item], proof_ident: &str) -> bool {
    let matches = find_items(file, proof_ident);
    if matches.len() == 1 && signature_is_generic(matches[0].signature) {
        return false;
    }
    fn_is_pure_constructor(file, module_items, proof_ident, &mut HashSet::new(), 0)
}

/// #932: how many fn calls deep the constructor trace reads before it fails
/// closed.
const MAX_CONSTRUCTOR_TRACE_DEPTH: usize = 8;

/// One-segment calls a constructor may make without a body to read: the
/// prelude's tuple-variant constructors.
const PRELUDE_VARIANT_CALLS: &[&str] = &["Some", "Ok", "Err"];

/// #932 (hub #6365 item 3): the helper-path purity rule, applied to a
/// constructor and, recursively, to every fn it reaches. The fn `name` must
/// be the one unconditional non-test fn of that name in `module_items` (the
/// exclusion item's module) and must build a value only
/// (`block_is_pure_constructor`). Then each one-segment callee of its body
/// must be a prelude variant (`Some`, `Ok`, `Err`) or such a pure fn itself;
/// a callee its own parameters, bindings or imports could name (a parameter
/// it calls, a closure, an imported fn) is refused, and so is a fn the module
/// does not define. A macro ident that names a module fn is traced too.
/// `visited` ends a cycle (each fn is checked once, on its first visit); a
/// chain deeper than `MAX_CONSTRUCTOR_TRACE_DEPTH` is refused.
///
/// A callee below the registered constructor may be generic
/// (`inherited_git_env(vars: impl IntoIterator<..>)`): its body and callees
/// are still read, and a method call on its argument is as unread as any
/// method call.
///
/// Not followed, and so not read: multi-segment callees (`Command::new`,
/// `lander_env::tokio_command("git")`, a fn in another file) and method
/// calls; hub #6343 macro expansions.
fn fn_is_pure_constructor(
    file: &syn::File,
    module_items: &[Item],
    name: &str,
    visited: &mut HashSet<String>,
    depth: usize,
) -> bool {
    if depth > MAX_CONSTRUCTOR_TRACE_DEPTH {
        return false;
    }
    if !visited.insert(name.to_string()) {
        return true;
    }
    let matches = find_items(file, name);
    if matches.len() != 1
        || !std::ptr::eq(matches[0].module_items, module_items)
        || !sole_unconditional_fn(module_items, name)
    {
        return false;
    }
    let constructor = matches[0];
    if !block_is_pure_constructor(file, constructor.block) {
        return false;
    }
    let mut edges = CallEdges::default();
    edges.visit_block(constructor.block);
    let shadowed = shadowed_names(file, constructor, false);
    call_edges_are_pure(file, module_items, &edges, &shadowed, visited, depth)
}

/// The names a node can call: its one-segment callees (`name(..)`,
/// `(name)(..)`) and every ident inside its macros.
#[derive(Default)]
struct CallEdges {
    callees: HashSet<String>,
    macro_idents: HashSet<String>,
}

impl<'ast> Visit<'ast> for CallEdges {
    fn visit_expr_call(&mut self, node: &'ast syn::ExprCall) {
        if let Some(callee) = callee_path_ident(node.func.as_ref()) {
            self.callees.insert(callee);
        }
        visit::visit_expr_call(self, node);
    }

    fn visit_macro(&mut self, node: &'ast syn::Macro) {
        collect_token_idents(node.tokens.clone(), &mut self.macro_idents);
        visit::visit_macro(self, node);
    }
}

fn call_edges_are_pure(
    file: &syn::File,
    module_items: &[Item],
    edges: &CallEdges,
    shadowed: &HashSet<String>,
    visited: &mut HashSet<String>,
    depth: usize,
) -> bool {
    let macro_fns: Vec<&String> = edges
        .macro_idents
        .iter()
        .filter(|ident| module_defines_fn(module_items, ident))
        .collect();
    if edges.callees.is_empty() && macro_fns.is_empty() {
        return true;
    }
    if shadowed.contains(SHADOW_GLOB) {
        return false;
    }
    let callees_pure = edges.callees.iter().all(|callee| {
        callee_is_pure_constructor(file, module_items, callee, shadowed, visited, depth)
    });
    callees_pure
        && macro_fns
            .iter()
            .all(|name| fn_is_pure_constructor(file, module_items, name, visited, depth + 1))
}

fn callee_is_pure_constructor(
    file: &syn::File,
    module_items: &[Item],
    callee: &str,
    shadowed: &HashSet<String>,
    visited: &mut HashSet<String>,
    depth: usize,
) -> bool {
    if shadowed.contains(callee) {
        return false;
    }
    if PRELUDE_VARIANT_CALLS.contains(&callee) {
        return true;
    }
    fn_is_pure_constructor(file, module_items, callee, visited, depth + 1)
}

fn module_defines_fn(module_items: &[Item], name: &str) -> bool {
    module_items.iter().any(
        |candidate| matches!(candidate, Item::Fn(function) if ident_name(&function.sig.ident) == name),
    )
}

/// #932 (hub #6365 item 2): a fn whose behaviour its caller picks: a type or
/// const parameter, or an `impl Trait` or `dyn Trait` argument (a method call
/// on it dispatches to an impl the validator does not read). Lifetime
/// parameters do not count.
fn signature_is_generic(signature: &Signature) -> bool {
    let type_or_const = signature
        .generics
        .params
        .iter()
        .any(|param| !matches!(param, syn::GenericParam::Lifetime(_)));
    if type_or_const {
        return true;
    }
    signature.inputs.iter().any(|input| match input {
        FnArg::Typed(argument) => type_names_a_trait(&argument.ty),
        FnArg::Receiver(_) => false,
    })
}

fn type_names_a_trait(ty: &Type) -> bool {
    #[derive(Default)]
    struct Traits(bool);
    impl<'ast> Visit<'ast> for Traits {
        fn visit_type_impl_trait(&mut self, _: &'ast syn::TypeImplTrait) {
            self.0 = true;
        }
        fn visit_type_trait_object(&mut self, _: &'ast syn::TypeTraitObject) {
            self.0 = true;
        }
    }
    let mut traits = Traits::default();
    traits.visit_type(ty);
    traits.0
}

/// A pure constructor builds a value only: no spawn, request, send, TCP
/// connection, model executable, model endpoint or model-family call.
fn block_is_pure_constructor(file: &syn::File, block: &Block) -> bool {
    let mut facts = ItemFacts::new("", None, HashSet::new(), canonical_path_aliases(file));
    facts.visit_block(block);
    facts_build_a_value_only(&facts)
}

fn facts_build_a_value_only(facts: &ItemFacts) -> bool {
    !facts.model_executable
        && !facts.model_endpoint
        && facts.spawn == 0
        && facts.post == 0
        && facts.get == 0
        && facts.raw_http_send == 0
        && facts.raw_http_execute == 0
        && facts.provider_chat == 0
        && facts.appserver_calls == 0
        && facts.network_connect == 0
}

/// #932 (hub #6365 item 1): whether the direct UtilityCliSpawn proof holds.
/// The proof is classified by how the item names it, strictest first:
///
/// 1. Called (`git_command()`, see `block_calls_name`): #923 (hub #6320)
///    the item must neither bind nor import that name (the
///    `shadowed_callee_names` set, as on the helper path), so the call can
///    only reach the module-level constructor; #927 that constructor's body is
///    read (`constructor_body_is_pure`), and #932 so is everything it calls.
/// 2. Bound (the spawned binding itself: `compiler_program`, `exe`, `command`,
///    `spec`): every value the binding takes must be pure
///    (`bound_proof_is_pure`). A parameter is its caller's value and is
///    accepted.
/// 3. A literal (`"git"`, `"--build-info"`, `"sleep 60 & wait"`): the item
///    must hold that exact string literal outside a macro, and not only in a
///    discarded statement (`let _ = "..";`, `"..";`). A word inside a longer
///    literal or in a macro's token text is no proof.
/// 4. A path call (`super::shell::f(..)`, `crate::a::f(..)`, `canary::f(..)`
///    through an imported module): #947 it must resolve to a pure fn in
///    another workspace file (`path_call_proof_is_pure`); one that does not
///    resolve is refused, never a name pin.
/// 5. Otherwise a path or method name outside macros (`SYSTEMCTL`,
///    `rsi_common::rolling_queue::DERIVED_FILTERS_FILE_ENV`, `try_wait`),
///    still a name pin. A name the file defines as a fn must be called
///    (rule 1) to prove.
///
/// A receiver use the binding exception skipped (`wrap!(name.clone()())`
/// beside a binding of `name` that may sit in another scope) still requires a
/// same-named module fn, if one exists, to be pure.
fn utility_direct_proof_holds(
    file: &syn::File,
    item: AstItem<'_>,
    proof_ident: &str,
    workspace: WorkspaceFiles<'_>,
) -> bool {
    let bound = item_binds_name(item, proof_ident);
    if block_calls_name(item.block, proof_ident, bound) {
        return called_proof_is_pure(file, item, proof_ident, workspace);
    }
    if skipped_receiver_reaches_impure_fn(file, item, proof_ident) {
        return false;
    }
    if bound {
        return bound_proof_is_pure(file, item, proof_ident);
    }
    if block_holds_exact_literal(item.block, proof_ident) {
        return true;
    }
    let path_calls = path_calls_ending_in(item.block, proof_ident);
    if !path_calls.is_empty() {
        return path_call_proof_is_pure(file, item, proof_ident, &path_calls, workspace);
    }
    unbound_path_proof_holds(file, item, proof_ident)
}

/// Rule 1. #947: a name the item's file imports (`use super::shell::f;`) is
/// followed to its definition in another workspace file
/// (`imported_constructor_is_pure`); any other shadow refuses it.
fn called_proof_is_pure(
    file: &syn::File,
    item: AstItem<'_>,
    proof_ident: &str,
    workspace: WorkspaceFiles<'_>,
) -> bool {
    let shadowed = shadowed_callee_names(file, item);
    if shadowed.contains(SHADOW_GLOB) {
        return false;
    }
    if shadowed.contains(proof_ident) {
        return imported_constructor_is_pure(file, item, proof_ident, workspace);
    }
    constructor_body_is_pure(file, item.module_items, proof_ident)
}

/// #947: the workspace files parsed for discovery, and the path of the file
/// that holds the exclusion item. Keys are the paths discovery read.
#[derive(Clone, Copy)]
struct WorkspaceFiles<'a> {
    parsed: &'a HashMap<PathBuf, syn::File>,
    path: &'a Path,
}

/// #947: rule 1 for a name the file imports. The item must not bind, declare,
/// import or macro-name it itself, must sit in the file's top-level module,
/// and the file must hold exactly one `use` leaf for that name: a plain,
/// unrenamed import in the top-level module (`use super::shell::f;`,
/// `use super::{shell::{f}};`). Its path resolves to a module file
/// (`resolve_module_path`), and the fn there must pass the same purity trace
/// as a same-file constructor (`cross_file_fn_is_pure`).
fn imported_constructor_is_pure(
    file: &syn::File,
    item: AstItem<'_>,
    proof_ident: &str,
    workspace: WorkspaceFiles<'_>,
) -> bool {
    let local = item_shadowed_names(item, true);
    if local.contains(SHADOW_GLOB) || local.contains(proof_ident) {
        return false;
    }
    if !find_items(file, proof_ident).is_empty()
        || module_defines_fn(item.module_items, proof_ident)
    {
        return false;
    }
    let Some(fn_path) = sole_top_level_import(file, item, proof_ident) else {
        return false;
    };
    cross_file_fn_is_pure(workspace, &fn_path)
}

/// #947: rule 4. Every path call of the proof must resolve to a pure fn in a
/// workspace file. Its first segment is `crate`, `super` or `self`, or a
/// module the file imports by a plain top-level `use` (`canary` from
/// `use super::canary::{self, ..}`) that the item does not shadow. A type
/// segment (`Shell::f`), a renamed import, an external crate or a qualified
/// self type does not resolve, and so refuses the proof.
fn path_call_proof_is_pure(
    file: &syn::File,
    item: AstItem<'_>,
    proof_ident: &str,
    path_calls: &[Option<Vec<String>>],
    workspace: WorkspaceFiles<'_>,
) -> bool {
    if item_shadowed_names(item, true).contains(proof_ident) {
        return false;
    }
    path_calls.iter().all(|segments| {
        segments
            .as_deref()
            .and_then(|segments| expand_call_path(file, item, segments))
            .is_some_and(|fn_path| cross_file_fn_is_pure(workspace, &fn_path))
    })
}

/// The full module path of a path call, with an imported head module
/// expanded to its `use` path.
fn expand_call_path(
    file: &syn::File,
    item: AstItem<'_>,
    segments: &[String],
) -> Option<Vec<String>> {
    let (head, rest) = segments.split_first()?;
    if matches!(head.as_str(), "crate" | "super" | "self") {
        return Some(segments.to_vec());
    }
    let local = item_shadowed_names(item, true);
    if local.contains(SHADOW_GLOB) || local.contains(head.as_str()) {
        return None;
    }
    let mut expanded = sole_top_level_import(file, item, head)?;
    expanded.extend(rest.iter().cloned());
    Some(expanded)
}

/// Every call in the block whose callee path has at least two segments and
/// ends in `name`, outside macros: `Some(segments)`, or `None` for a
/// qualified-self path (`<T as Trait>::name`), which never resolves.
fn path_calls_ending_in(block: &Block, name: &str) -> Vec<Option<Vec<String>>> {
    struct PathCalls<'n> {
        name: &'n str,
        calls: Vec<Option<Vec<String>>>,
    }
    impl<'ast> Visit<'ast> for PathCalls<'_> {
        fn visit_expr_call(&mut self, node: &'ast syn::ExprCall) {
            if let Expr::Path(path) = node.func.as_ref()
                && path.path.segments.len() > 1
                && path
                    .path
                    .segments
                    .last()
                    .is_some_and(|segment| ident_name(&segment.ident) == self.name)
            {
                let resolvable = path.qself.is_none() && path.path.leading_colon.is_none();
                self.calls.push(resolvable.then(|| {
                    path.path
                        .segments
                        .iter()
                        .map(|segment| ident_name(&segment.ident))
                        .collect()
                }));
            }
            visit::visit_expr_call(self, node);
        }
    }
    let mut calls = PathCalls {
        name,
        calls: Vec::new(),
    };
    calls.visit_block(block);
    calls.calls
}

/// One `use` leaf of a file: the path it imports and the name it binds.
/// `conditional` is set when its `use` item, or an inline module around it,
/// carries a `cfg` or `cfg_attr` attribute (#6453).
struct UseLeaf {
    path: Vec<String>,
    binds: String,
    renamed: bool,
    top_level: bool,
    leading_colon: bool,
    conditional: bool,
}

/// Whether `attrs` hold a `cfg` or `cfg_attr` attribute.
fn attrs_are_cfg_gated(attrs: &[syn::Attribute]) -> bool {
    attrs
        .iter()
        .any(|attr| attr.path().is_ident("cfg") || attr.path().is_ident("cfg_attr"))
}

/// #947: the import path of `name` when the file has exactly one `use` leaf
/// that binds or renames it, that leaf is a plain top-level import without a
/// leading `::`, and the item sits in the file's top-level module. A
/// `{self}` leaf imports the module its path names. #6453: a leaf under a
/// `cfg` or `cfg_attr` attribute is refused, like a cfg-gated `mod`
/// declaration (`child_module_file`): the compiled configuration may not
/// have that import in scope. It still counts as a leaf naming `name`, so
/// an unconditional twin beside it is ambiguous and refused too.
fn sole_top_level_import(file: &syn::File, item: AstItem<'_>, name: &str) -> Option<Vec<String>> {
    if !std::ptr::eq(item.module_items, file.items.as_slice()) {
        return None;
    }
    let mut leaves = Vec::new();
    collect_use_leaves(&file.items, true, false, &mut leaves);
    let naming: Vec<&UseLeaf> = leaves
        .iter()
        .filter(|leaf| leaf.binds == name || leaf.path.last().is_some_and(|last| last == name))
        .collect();
    let [leaf] = naming.as_slice() else {
        return None;
    };
    if leaf.renamed
        || leaf.conditional
        || !leaf.top_level
        || leaf.leading_colon
        || leaf.binds != name
    {
        return None;
    }
    Some(leaf.path.clone())
}

fn collect_use_leaves(
    items: &[Item],
    top_level: bool,
    conditional: bool,
    leaves: &mut Vec<UseLeaf>,
) {
    for item in items {
        match item {
            Item::Use(item_use) => {
                let context = UseLeafContext {
                    top_level,
                    leading_colon: item_use.leading_colon.is_some(),
                    conditional: conditional || attrs_are_cfg_gated(&item_use.attrs),
                };
                let mut prefix = Vec::new();
                use_tree_leaves(&item_use.tree, &mut prefix, context, leaves);
            }
            Item::Mod(module) => {
                let Some((_, module_items)) = &module.content else {
                    continue;
                };
                let gated = conditional || attrs_are_cfg_gated(&module.attrs);
                collect_use_leaves(module_items, false, gated, leaves);
            }
            _ => {}
        }
    }
}

/// What every leaf of one `use` item shares.
#[derive(Clone, Copy)]
struct UseLeafContext {
    top_level: bool,
    leading_colon: bool,
    conditional: bool,
}

fn use_tree_leaves(
    tree: &UseTree,
    prefix: &mut Vec<String>,
    context: UseLeafContext,
    leaves: &mut Vec<UseLeaf>,
) {
    let leaf = |path: Vec<String>, binds: String, renamed: bool| UseLeaf {
        path,
        binds,
        renamed,
        top_level: context.top_level,
        leading_colon: context.leading_colon,
        conditional: context.conditional,
    };
    match tree {
        UseTree::Path(path) => {
            prefix.push(ident_name(&path.ident));
            use_tree_leaves(&path.tree, prefix, context, leaves);
            prefix.pop();
        }
        UseTree::Name(name) if name.ident == "self" => {
            let Some(module) = prefix.last() else {
                return;
            };
            leaves.push(leaf(prefix.clone(), module.clone(), false));
        }
        UseTree::Name(name) => {
            let mut path = prefix.clone();
            path.push(ident_name(&name.ident));
            leaves.push(leaf(path, ident_name(&name.ident), false));
        }
        UseTree::Rename(rename) => {
            let mut path = prefix.clone();
            path.push(ident_name(&rename.ident));
            leaves.push(leaf(path, ident_name(&rename.rename), true));
        }
        UseTree::Group(group) => group
            .items
            .iter()
            .for_each(|tree| use_tree_leaves(tree, prefix, context, leaves)),
        UseTree::Glob(_) => {}
    }
}

/// #947: whether `fn_path` (module path segments, then the fn name) names a
/// fn in a workspace file that passes the constructor trace: the module path
/// resolves to one parsed file (`resolve_module_path`), the fn is the one
/// unconditional, non-generic fn of that name in its top-level module, and
/// `fn_is_pure_constructor` holds there. One hop: a fn that file only
/// re-exports is not followed, and inside it the trace keeps its same-file
/// rules (an imported or multi-segment callee there is not followed).
fn cross_file_fn_is_pure(workspace: WorkspaceFiles<'_>, fn_path: &[String]) -> bool {
    let Some((name, module_path)) = fn_path.split_last() else {
        return false;
    };
    let Some(target_path) = resolve_module_path(workspace, module_path) else {
        return false;
    };
    let Some(target) = workspace.parsed.get(&target_path) else {
        return false;
    };
    let top_level = target.items.as_slice();
    let matches = find_items(target, name);
    if matches.len() != 1 || !std::ptr::eq(matches[0].module_items, top_level) {
        return false;
    }
    if signature_is_generic(matches[0].signature) {
        return false;
    }
    fn_is_pure_constructor(target, top_level, name, &mut HashSet::new(), 0)
}

/// How many `super` or child-module steps a module path may take, and how
/// many parent hops the crate-root search may take.
const MAX_MODULE_PATH_STEPS: usize = 16;

/// #6454: the module lookups (each `child_module_file` and each uncached
/// `parent_module_file`) one `resolve_module_path` call may make in total,
/// shared by every step and every parent search nested inside a step.
/// `parent_module_file` results are memoised for the walk, so a maximal
/// path in a maximal-depth tree costs a linear number of lookups
/// (`a_maximal_depth_module_path_resolves_within_the_shared_budget_6454`
/// pins it).
const MAX_MODULE_WALK_LOOKUPS: usize = 256;

/// #947: the parsed file of a module path relative to the exclusion file:
/// `crate` (its crate root), `super` (its parent module) or `self`, then
/// child modules (`child_module_file`). Each step must be unambiguous. Any
/// other first segment (an external crate, a module in scope) is refused.
/// #6454: one shared lookup budget covers the whole walk; running out of it
/// anywhere refuses the path.
fn resolve_module_path(workspace: WorkspaceFiles<'_>, module_path: &[String]) -> Option<PathBuf> {
    ModuleWalk::new(workspace, MAX_MODULE_WALK_LOOKUPS).resolve(module_path)
}

/// #6454: one module-path resolution: the shared lookup budget and the
/// memoised parent of every module file it has looked up.
struct ModuleWalk<'a> {
    workspace: WorkspaceFiles<'a>,
    remaining: usize,
    spent: usize,
    /// Set once a lookup found the budget empty. A lookup refused that way
    /// may hide a second candidate (an ambiguity), so the walk then refuses
    /// whatever the remaining steps find (fail closed).
    exhausted: bool,
    parents: HashMap<PathBuf, Option<(PathBuf, bool)>>,
}

impl<'a> ModuleWalk<'a> {
    fn new(workspace: WorkspaceFiles<'a>, lookups: usize) -> Self {
        Self {
            workspace,
            remaining: lookups,
            spent: 0,
            exhausted: false,
            parents: HashMap::new(),
        }
    }

    fn resolve(&mut self, module_path: &[String]) -> Option<PathBuf> {
        let resolved = self.resolve_steps(module_path);
        if self.exhausted {
            return None;
        }
        resolved
    }

    fn resolve_steps(&mut self, module_path: &[String]) -> Option<PathBuf> {
        let (first, rest) = module_path.split_first()?;
        if rest.len() > MAX_MODULE_PATH_STEPS {
            return None;
        }
        let start = self.workspace.path;
        let mut current = match first.as_str() {
            "crate" => self.crate_root_file(start)?,
            "super" => self.parent_module_file(start)?.0,
            "self" => start.to_path_buf(),
            _ => return None,
        };
        for segment in rest {
            current = match segment.as_str() {
                "super" => self.parent_module_file(&current)?.0,
                _ => self.child_module_file(&current, segment)?.0,
            };
        }
        Some(current)
    }

    /// Spends one lookup; `None` (and the walk exhausted) when none is left.
    fn spend(&mut self) -> Option<()> {
        let Some(remaining) = self.remaining.checked_sub(1) else {
            self.exhausted = true;
            return None;
        };
        self.remaining = remaining;
        self.spent += 1;
        Some(())
    }
}

/// `src/lib.rs`, `src/main.rs`, `src/bin/<name>.rs` or
/// `src/bin/<name>/main.rs`.
fn path_is_crate_root(path: &Path) -> bool {
    let name = |path: Option<&Path>| {
        path.and_then(Path::file_name)
            .and_then(|name| name.to_str())
            .map(str::to_string)
    };
    let file_name = name(Some(path));
    let parent = path.parent();
    let grandparent = parent.and_then(Path::parent);
    let great_grandparent = grandparent.and_then(Path::parent);
    let in_src = name(parent).as_deref() == Some("src");
    let lib_or_main = matches!(file_name.as_deref(), Some("lib.rs" | "main.rs"));
    if lib_or_main && in_src {
        return true;
    }
    let is_rs = path.extension().is_some_and(|extension| extension == "rs");
    if is_rs
        && name(parent).as_deref() == Some("bin")
        && name(grandparent).as_deref() == Some("src")
    {
        return true;
    }
    file_name.as_deref() == Some("main.rs")
        && name(grandparent).as_deref() == Some("bin")
        && name(great_grandparent).as_deref() == Some("src")
}

/// The directory a layout-loaded module file's child modules live in.
fn module_children_dir(path: &Path) -> Option<PathBuf> {
    let parent = path.parent()?;
    let is_mod_rs = path.file_name().is_some_and(|name| name == "mod.rs");
    let is_lib_or_main_root = path_is_crate_root(path)
        && path
            .file_name()
            .is_some_and(|name| name == "lib.rs" || name == "main.rs");
    if is_mod_rs || is_lib_or_main_root {
        return Some(parent.to_path_buf());
    }
    Some(parent.join(path.file_stem()?))
}

/// The module name a non-root module file declares itself as.
fn module_name_of(path: &Path) -> Option<String> {
    let is_mod_rs = path.file_name().is_some_and(|name| name == "mod.rs");
    let name = if is_mod_rs {
        path.parent()?.file_name()?
    } else {
        path.file_stem()?
    };
    name.to_str().map(str::to_string)
}

/// The value of a `#[path = "..."]` attribute when it is a plain relative
/// path (no `..`, `.`, root or prefix component).
fn plain_relative_path_attr(attr: &syn::Attribute) -> Option<PathBuf> {
    let syn::Meta::NameValue(name_value) = &attr.meta else {
        return None;
    };
    let Expr::Lit(syn::ExprLit {
        lit: syn::Lit::Str(value),
        ..
    }) = &name_value.value
    else {
        return None;
    };
    let path = PathBuf::from(value.value());
    let plain = path
        .components()
        .all(|component| matches!(component, std::path::Component::Normal(_)));
    (plain && path.components().next().is_some()).then_some(path)
}

impl ModuleWalk<'_> {
    /// #947: the parsed module file of `parent`'s one top-level `mod module;`
    /// declaration, and whether a `#[path]` attribute named it. A declaration
    /// with an inline body, a `cfg` or `cfg_attr` attribute, several `#[path]`
    /// attributes or a non-plain path refuses it, and so does a duplicate
    /// declaration. A plain relative `#[path]` is read from the directory of
    /// the declaring file. Without one the file is exactly one of `name.rs` and
    /// `name/mod.rs` in the parent's children directory, and the parent must
    /// itself be layout-loaded (rustc reads a path-loaded file's children as a
    /// `mod.rs` file's, which the layout rule does not model). #6454: a parsed
    /// `parent` spends one lookup of the walk's budget.
    fn child_module_file(&mut self, parent: &Path, module: &str) -> Option<(PathBuf, bool)> {
        let parsed = self.workspace.parsed;
        let parent_file = parsed.get(parent)?;
        self.spend()?;
        let declarations: Vec<&syn::ItemMod> = parent_file
            .items
            .iter()
            .filter_map(|candidate| match candidate {
                Item::Mod(declaration) if ident_name(&declaration.ident) == module => {
                    Some(declaration)
                }
                _ => None,
            })
            .collect();
        let [declaration] = declarations.as_slice() else {
            return None;
        };
        if declaration.content.is_some() || attrs_are_cfg_gated(&declaration.attrs) {
            return None;
        }
        let path_attrs: Vec<&syn::Attribute> = declaration
            .attrs
            .iter()
            .filter(|attr| attr.path().is_ident("path"))
            .collect();
        match path_attrs.as_slice() {
            [] => self
                .layout_child_module_file(parent, module)
                .map(|file| (file, false)),
            [attr] => {
                let file = parent.parent()?.join(plain_relative_path_attr(attr)?);
                parsed.contains_key(&file).then_some((file, true))
            }
            _ => None,
        }
    }

    fn layout_child_module_file(&mut self, parent: &Path, module: &str) -> Option<PathBuf> {
        if self.loaded_by_path_attr(parent)? {
            return None;
        }
        let dir = module_children_dir(parent)?;
        let found: Vec<PathBuf> = [
            dir.join(format!("{module}.rs")),
            dir.join(module).join("mod.rs"),
        ]
        .into_iter()
        .filter(|candidate| self.workspace.parsed.contains_key(candidate))
        .collect();
        let [module_file] = found.as_slice() else {
            return None;
        };
        Some(module_file.clone())
    }

    /// `Some(true)` when the declaration that loads `path` carries a `#[path]`,
    /// `Some(false)` for a crate root or a layout-loaded file, `None` when its
    /// parent is not found.
    fn loaded_by_path_attr(&mut self, path: &Path) -> Option<bool> {
        if path_is_crate_root(path) {
            return Some(false);
        }
        self.parent_module_file(path).map(|(_, by_path)| by_path)
    }

    /// The one parsed file whose child-module declaration resolves to `path`,
    /// and whether that declaration carries a `#[path]`; `None` for a crate root
    /// or when none or several do. The candidates are the parents the layout
    /// allows: `<dir>.rs` and `<dir>/mod.rs`, and `<dir>/lib.rs` or
    /// `<dir>/main.rs` when they are crate roots. A path-loaded file is found
    /// only when its stem is its module name and it sits where such a parent
    /// can name it. #6454: memoised for the walk; an uncached search spends
    /// one lookup of the walk's budget.
    fn parent_module_file(&mut self, path: &Path) -> Option<(PathBuf, bool)> {
        if let Some(cached) = self.parents.get(path) {
            return cached.clone();
        }
        let found = self.search_parent_module_file(path);
        self.parents.insert(path.to_path_buf(), found.clone());
        found
    }

    fn search_parent_module_file(&mut self, path: &Path) -> Option<(PathBuf, bool)> {
        if path_is_crate_root(path) {
            return None;
        }
        self.spend()?;
        let module = module_name_of(path)?;
        let is_mod_rs = path.file_name().is_some_and(|name| name == "mod.rs");
        let own_dir = path.parent()?;
        let dir = if is_mod_rs {
            own_dir.parent()?
        } else {
            own_dir
        };
        let dir_name = dir.file_name()?.to_str()?;
        let candidates = [
            dir.parent()?.join(format!("{dir_name}.rs")),
            dir.join("mod.rs"),
            dir.join("lib.rs"),
            dir.join("main.rs"),
        ];
        let mut parents: Vec<(PathBuf, bool)> = Vec::new();
        for candidate in candidates {
            let named = candidate.file_name();
            let root_name = named.is_some_and(|name| name == "lib.rs" || name == "main.rs");
            if root_name && !path_is_crate_root(&candidate) {
                continue;
            }
            let Some((file, by_path)) = self.child_module_file(&candidate, &module) else {
                continue;
            };
            if file == path {
                parents.push((candidate, by_path));
            }
        }
        let [parent] = parents.as_slice() else {
            return None;
        };
        Some(parent.clone())
    }

    fn crate_root_file(&mut self, path: &Path) -> Option<PathBuf> {
        let mut current = path.to_path_buf();
        for _ in 0..MAX_MODULE_PATH_STEPS {
            if path_is_crate_root(&current) {
                return Some(current);
            }
            current = self.parent_module_file(&current)?.0;
        }
        None
    }
}

/// #932 (hub #6365 item 1): every value a bound proof takes in the item comes
/// from a pure expression: each `let` initializer, `if let`/`while let`,
/// `match` or `for` source whose pattern binds the name, and each assignment
/// to it. Pure means it builds a value only (`facts_build_a_value_only`) and
/// every fn it calls passes the constructor trace (`call_edges_are_pure`,
/// with the item's full shadow set). A `let name;` without initializer is
/// refused. A fn or closure parameter is the caller's value and is accepted:
/// the validator reads the item, not its callers.
///
/// Not traced: a later mutation through a method or a reference
/// (`name.clone_from(..)`, `std::mem::replace(&mut name, ..)`), and whether
/// the bound value is the one the item spawns.
fn bound_proof_is_pure(file: &syn::File, item: AstItem<'_>, proof_ident: &str) -> bool {
    let Some(sources) = binding_sources(item, proof_ident) else {
        return false;
    };
    let shadowed = shadowed_callee_names(file, item);
    sources
        .iter()
        .all(|source| initializer_is_pure(file, item, source, &shadowed))
}

fn initializer_is_pure(
    file: &syn::File,
    item: AstItem<'_>,
    source: &Expr,
    shadowed: &HashSet<String>,
) -> bool {
    let mut facts = ItemFacts::new("", None, HashSet::new(), canonical_path_aliases(file));
    facts.visit_expr(source);
    if !facts_build_a_value_only(&facts) {
        return false;
    }
    let mut edges = CallEdges::default();
    edges.visit_expr(source);
    call_edges_are_pure(
        file,
        item.module_items,
        &edges,
        shadowed,
        &mut HashSet::new(),
        0,
    )
}

/// The expressions a binding of `name` in the item takes its value from, or
/// `None` when one has none (`let name;`).
fn binding_sources(item: AstItem<'_>, name: &str) -> Option<Vec<Expr>> {
    struct Sources<'n> {
        name: &'n str,
        sources: Vec<Expr>,
        uninitialized: bool,
    }
    impl<'ast> Visit<'ast> for Sources<'_> {
        fn visit_local(&mut self, node: &'ast Local) {
            if pattern_binds(&node.pat, self.name) {
                match &node.init {
                    Some(init) => self.sources.push(init.expr.as_ref().clone()),
                    None => self.uninitialized = true,
                }
            }
            visit::visit_local(self, node);
        }
        fn visit_expr_let(&mut self, node: &'ast syn::ExprLet) {
            if pattern_binds(&node.pat, self.name) {
                self.sources.push(node.expr.as_ref().clone());
            }
            visit::visit_expr_let(self, node);
        }
        fn visit_expr_match(&mut self, node: &'ast syn::ExprMatch) {
            if node.arms.iter().any(|arm| {
                pattern_binds(
                    match &arm.pat {
                        Pat::Guard(guard) => &guard.pat,
                        pattern => pattern,
                    },
                    self.name,
                )
            }) {
                self.sources.push(node.expr.as_ref().clone());
            }
            visit::visit_expr_match(self, node);
        }
        fn visit_expr_for_loop(&mut self, node: &'ast syn::ExprForLoop) {
            if pattern_binds(&node.pat, self.name) {
                self.sources.push(node.expr.as_ref().clone());
            }
            visit::visit_expr_for_loop(self, node);
        }
        fn visit_expr_assign(&mut self, node: &'ast ExprAssign) {
            if expr_is_ident(&node.left, self.name) {
                self.sources.push(node.right.as_ref().clone());
            }
            visit::visit_expr_assign(self, node);
        }
    }
    let mut sources = Sources {
        name,
        sources: Vec::new(),
        uninitialized: false,
    };
    sources.visit_block(item.block);
    (!sources.uninitialized).then_some(sources.sources)
}

fn pattern_binds(pattern: &Pat, name: &str) -> bool {
    struct Binds<'n> {
        name: &'n str,
        found: bool,
    }
    impl<'ast> Visit<'ast> for Binds<'_> {
        fn visit_pat_ident(&mut self, node: &'ast PatIdent) {
            if ident_name(&node.ident) == self.name {
                self.found = true;
            }
            visit::visit_pat_ident(self, node);
        }
    }
    let mut binds = Binds { name, found: false };
    binds.visit_pat(pattern);
    binds.found
}

/// #932: whether the block holds the exact string literal `value` outside
/// any macro, other than in a statement that discards it.
fn block_holds_exact_literal(block: &Block, value: &str) -> bool {
    struct Literal<'v> {
        value: &'v str,
        found: bool,
    }
    impl<'ast> Visit<'ast> for Literal<'_> {
        fn visit_stmt(&mut self, node: &'ast syn::Stmt) {
            if statement_discards_a_literal(node) {
                return;
            }
            visit::visit_stmt(self, node);
        }
        fn visit_lit_str(&mut self, node: &'ast LitStr) {
            if node.value() == self.value {
                self.found = true;
            }
        }
    }
    let mut literal = Literal {
        value,
        found: false,
    };
    literal.visit_block(block);
    literal.found
}

/// `"..";` or `let _ = "..";`.
fn statement_discards_a_literal(statement: &syn::Stmt) -> bool {
    match statement {
        syn::Stmt::Expr(Expr::Lit(_), Some(_)) => true,
        syn::Stmt::Local(local) => {
            matches!(local.pat, Pat::Wild(_))
                && local.init.as_ref().is_some_and(|init| {
                    init.diverge.is_none() && matches!(init.expr.as_ref(), Expr::Lit(_))
                })
        }
        _ => false,
    }
}

/// #932: rule 5 (#947; rule 4 before) of `utility_direct_proof_holds`. A proof the file defines as
/// a fn proves only through a call; otherwise the item must name it as a path
/// segment or a method outside macros.
fn unbound_path_proof_holds(file: &syn::File, item: AstItem<'_>, proof_ident: &str) -> bool {
    if !find_items(file, proof_ident).is_empty()
        || module_defines_fn(item.module_items, proof_ident)
    {
        return false;
    }
    struct Names<'n> {
        name: &'n str,
        found: bool,
    }
    impl<'ast> Visit<'ast> for Names<'_> {
        fn visit_expr_path(&mut self, node: &'ast ExprPath) {
            if node
                .path
                .segments
                .last()
                .is_some_and(|segment| ident_name(&segment.ident) == self.name)
            {
                self.found = true;
            }
            visit::visit_expr_path(self, node);
        }
        fn visit_expr_method_call(&mut self, node: &'ast ExprMethodCall) {
            if ident_name(&node.method) == self.name {
                self.found = true;
            }
            visit::visit_expr_method_call(self, node);
        }
    }
    let mut names = Names {
        name: proof_ident,
        found: false,
    };
    names.visit_block(item.block);
    names.found
}

/// Whether a macro receiver use of `name` that the binding exception skipped
/// could reach an impure module fn of that name, or a file-level import of
/// that name (refused: the imported fn is not read).
fn skipped_receiver_reaches_impure_fn(
    file: &syn::File,
    item: AstItem<'_>,
    proof_ident: &str,
) -> bool {
    if !block_calls_name(item.block, proof_ident, false) {
        return false;
    }
    let mut imported = HashSet::new();
    collect_file_use_names(&file.items, &mut imported);
    if imported.contains(proof_ident) {
        return true;
    }
    if !module_defines_fn(item.module_items, proof_ident) {
        return false;
    }
    !constructor_body_is_pure(file, item.module_items, proof_ident)
}

/// Whether the item binds `name` itself outside any macro: a parameter or a
/// pattern binding in its body (`let`, `if let`, `match`, `for`, closure).
fn item_binds_name(item: AstItem<'_>, name: &str) -> bool {
    struct Binds<'n> {
        name: &'n str,
        found: bool,
    }
    impl<'ast> Visit<'ast> for Binds<'_> {
        fn visit_pat_ident(&mut self, node: &'ast PatIdent) {
            if ident_name(&node.ident) == self.name {
                self.found = true;
            }
            visit::visit_pat_ident(self, node);
        }
    }
    let mut binds = Binds { name, found: false };
    binds.visit_signature(item.signature);
    binds.visit_block(item.block);
    binds.found
}

/// Whether a block calls `name` as a one-segment callee, looking through
/// parentheses, groups, references and derefs (`(name)()`, `(&name)()`).
///
/// #927: macro tokens count too. `ItemFacts` records a macro's token text as
/// a proof, so a macro that names the proof (`wrap!(git_command())`,
/// `wrap!((git_command)())`, `wrap!(let f = git_command; f())`) carries the
/// direct proof. Any macro ident equal to it (raw `r#` stripped) therefore
/// counts as a call; every macro ident is in the shadow set, so such a call
/// is refused (fail closed). One exception keeps binding-style proofs: when
/// the item binds `name` itself (`name_is_bound`), a receiver use `name.`
/// inside a macro (`format!("{}", exe.display())`) is a use of that binding,
/// not a call. Without such a binding the name can only be the module fn, so
/// `wrap!(git_command.clone()())` still counts.
///
/// Hub #6343: this reads the source, not the expansion. A call that exists
/// only after a macro expands (`my_macro!()` whose definition emits
/// `git_command()`) is not seen. The proof recorder has the same blind spot
/// (its macro proof is the written tokens only), so such a call carries no
/// proof either.
fn block_calls_name(block: &Block, name: &str, name_is_bound: bool) -> bool {
    struct Calls<'n> {
        name: &'n str,
        name_is_bound: bool,
        found: bool,
    }
    impl<'ast> Visit<'ast> for Calls<'_> {
        fn visit_expr_call(&mut self, node: &'ast syn::ExprCall) {
            if callee_path_ident(node.func.as_ref()).is_some_and(|ident| ident == self.name) {
                self.found = true;
            }
            visit::visit_expr_call(self, node);
        }
        fn visit_macro(&mut self, node: &'ast syn::Macro) {
            if tokens_name_ident(node.tokens.clone(), self.name, self.name_is_bound) {
                self.found = true;
            }
            visit::visit_macro(self, node);
        }
    }
    let mut calls = Calls {
        name,
        name_is_bound,
        found: false,
    };
    calls.visit_block(block);
    calls.found
}

/// #927: an ident as Rust resolves it, without a raw `r#` prefix, so
/// `r#git_command` and `git_command` compare equal (the proof recorder
/// tokenizes `r#git_command` to `git_command`).
fn ident_name(ident: &proc_macro2::Ident) -> String {
    ident.unraw().to_string()
}

/// Whether a token stream holds the ident `name` (or `r#name`) at any depth.
/// With `skip_bound_receiver`, a mention followed by a single `.` (a method
/// or field receiver) is not counted.
fn tokens_name_ident(
    tokens: proc_macro2::TokenStream,
    name: &str,
    skip_bound_receiver: bool,
) -> bool {
    let tokens: Vec<proc_macro2::TokenTree> = tokens.into_iter().collect();
    tokens.iter().enumerate().any(|(index, token)| match token {
        proc_macro2::TokenTree::Ident(ident) if ident_name(ident) == name => {
            !(skip_bound_receiver && is_receiver_dot(tokens.get(index + 1)))
        }
        proc_macro2::TokenTree::Group(group) => {
            tokens_name_ident(group.stream(), name, skip_bound_receiver)
        }
        _ => false,
    })
}

/// A lone `.` (method or field access), not the first dot of `..`.
fn is_receiver_dot(token: Option<&proc_macro2::TokenTree>) -> bool {
    matches!(token, Some(proc_macro2::TokenTree::Punct(punct))
        if punct.as_char() == '.' && punct.spacing() == proc_macro2::Spacing::Alone)
}

fn callee_path_ident(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Paren(inner) => callee_path_ident(&inner.expr),
        Expr::Group(inner) => callee_path_ident(&inner.expr),
        Expr::Reference(inner) => callee_path_ident(&inner.expr),
        Expr::Unary(inner) => callee_path_ident(&inner.expr),
        Expr::Path(path) if path.qself.is_none() && path.path.segments.len() == 1 => {
            Some(ident_name(&path.path.segments[0].ident))
        }
        _ => None,
    }
}

/// Every name a block calls as a plain one-segment path (`name(..)`).
fn one_segment_callees(block: &Block) -> HashSet<String> {
    #[derive(Default)]
    struct Callees(HashSet<String>);
    impl<'ast> Visit<'ast> for Callees {
        fn visit_expr_call(&mut self, node: &'ast syn::ExprCall) {
            if let Expr::Path(path) = node.func.as_ref()
                && path.qself.is_none()
                && path.path.segments.len() == 1
            {
                self.0.insert(ident_name(&path.path.segments[0].ident));
            }
            visit::visit_expr_call(self, node);
        }
    }
    let mut callees = Callees::default();
    callees.visit_block(block);
    callees.0
}

/// #921 (hub #6313): an identifier-like proof (`git_command`) matches only a
/// whole identifier token of a recorded proof, so `git_command_v2` does not
/// carry it. Any other proof (a literal such as `127.0.0.1:11434` or
/// `sleep 60 & wait`) keeps substring matching.
fn direct_proof_matches(proof: &str, proof_ident: &str) -> bool {
    if proof == proof_ident {
        return true;
    }
    if !is_identifier_like(proof_ident) {
        return proof.contains(proof_ident);
    }
    proof
        .split(|character: char| !(character.is_alphanumeric() || character == '_'))
        .any(|token| token == proof_ident)
}

fn is_identifier_like(value: &str) -> bool {
    let mut characters = value.chars();
    let Some(first) = characters.next() else {
        return false;
    };
    (first.is_alphabetic() || first == '_')
        && characters.all(|character| character.is_alphanumeric() || character == '_')
}

/// The helper is the only fn of that name in the module, counting every `cfg`
/// variant `find_items` skips as test-only, and carries no `cfg`/`cfg_attr`:
/// a `#[cfg(not(test))]` twin would otherwise compile in place of the pure
/// body the proof read.
fn sole_unconditional_fn(module_items: &[Item], name: &str) -> bool {
    let same_name: Vec<_> = module_items
        .iter()
        .filter_map(|candidate| match candidate {
            Item::Fn(function) if function.sig.ident == name => Some(function),
            _ => None,
        })
        .collect();
    same_name.len() == 1
        && !same_name[0]
            .attrs
            .iter()
            .any(|attr| attr.path().is_ident("cfg") || attr.path().is_ident("cfg_attr"))
}

/// Marks a body item that can shadow any outer name (a glob import, or an item
/// kind the collector does not name), so no callee is followed.
const SHADOW_GLOB: &str = "*";

/// Hub #6312: every name a call in the exclusion item could resolve to other
/// than a module-level fn. It over-collects on purpose (fail closed):
/// - the item's parameters (every identifier in each parameter pattern);
/// - every pattern binding anywhere in its body (`let`, `if let`, `match`,
///   `for`, closure parameters, nested fn parameters);
/// - every item declared in its body (fn, static, const) and every `use`
///   there (leaf, alias, and a glob as `SHADOW_GLOB`); any other body item
///   kind (tuple struct, extern block, macro_rules, ...) is `SHADOW_GLOB`;
/// - every identifier inside a macro in its body (a macro can bind a name the
///   parser cannot see);
/// - every `use` leaf or alias anywhere in the file. A module-level glob is
///   not counted: the helper must sit in the item's own module, and a local
///   item there takes precedence over a glob import.
fn shadowed_callee_names(file: &syn::File, item: AstItem<'_>) -> HashSet<String> {
    shadowed_names(file, item, true)
}

/// #932: `shadowed_callee_names`, optionally without the idents of macros in
/// expression position. Such a macro expands to an expression, so a binding
/// it makes cannot reach the enclosing scope; the constructor trace leaves
/// them out so a `vec![step(..)]` beside a `step(..)` call does not refuse
/// it. A statement macro (`wrap!(..);`) is still counted.
fn shadowed_names(file: &syn::File, item: AstItem<'_>, expression_macros: bool) -> HashSet<String> {
    let mut names = item_shadowed_names(item, expression_macros);
    collect_file_use_names(&file.items, &mut names);
    names
}

/// `shadowed_names` without the file's `use` names: what the item itself
/// binds, declares, imports or names in a macro.
fn item_shadowed_names(item: AstItem<'_>, expression_macros: bool) -> HashSet<String> {
    struct Bindings {
        names: HashSet<String>,
        expression_macros: bool,
    }
    impl<'ast> Visit<'ast> for Bindings {
        fn visit_pat_ident(&mut self, node: &'ast PatIdent) {
            self.names.insert(ident_name(&node.ident));
            visit::visit_pat_ident(self, node);
        }
        fn visit_item(&mut self, node: &'ast Item) {
            match node {
                Item::Fn(function) => {
                    self.names.insert(ident_name(&function.sig.ident));
                }
                Item::Static(item_static) => {
                    self.names.insert(ident_name(&item_static.ident));
                }
                Item::Const(item_const) => {
                    self.names.insert(ident_name(&item_const.ident));
                }
                Item::Use(item_use) => collect_use_names(&item_use.tree, true, &mut self.names),
                // A tuple struct, extern block, macro_rules or any other body
                // item may bind a value name: refuse every callee.
                _ => {
                    self.names.insert(SHADOW_GLOB.to_string());
                }
            }
            visit::visit_item(self, node);
        }
        fn visit_expr_macro(&mut self, node: &'ast ExprMacro) {
            if self.expression_macros {
                visit::visit_expr_macro(self, node);
            }
        }
        fn visit_macro(&mut self, node: &'ast syn::Macro) {
            collect_token_idents(node.tokens.clone(), &mut self.names);
            visit::visit_macro(self, node);
        }
    }
    let mut bindings = Bindings {
        names: HashSet::new(),
        expression_macros,
    };
    bindings.visit_signature(item.signature);
    bindings.visit_block(item.block);
    bindings.names
}

fn collect_file_use_names(items: &[Item], names: &mut HashSet<String>) {
    for item in items {
        match item {
            Item::Use(item_use) => collect_use_names(&item_use.tree, false, names),
            Item::Mod(module) => {
                let Some((_, module_items)) = &module.content else {
                    continue;
                };
                collect_file_use_names(module_items, names);
            }
            _ => {}
        }
    }
}

// #1655: collect imported names while resolving `foo::{self}` to `foo` and `foo::{self as X}` to `X`.
fn collect_use_names(tree: &UseTree, count_glob: bool, names: &mut HashSet<String>) {
    collect_use_names_with_parent(tree, None, count_glob, names);
}

// #1655: track parent ident across UseTree::Path and UseTree::Group so `{self}` records the parent ident.
fn collect_use_names_with_parent(
    tree: &UseTree,
    parent: Option<&str>,
    count_glob: bool,
    names: &mut HashSet<String>,
) {
    match tree {
        UseTree::Path(path) => {
            let segment = ident_name(&path.ident);
            collect_use_names_with_parent(&path.tree, Some(&segment), count_glob, names);
        }
        UseTree::Name(name) => {
            let leaf = ident_name(&name.ident);
            if leaf == "self" {
                if let Some(parent_name) = parent
                    && parent_name != "self"
                {
                    names.insert(parent_name.to_string());
                }
            } else {
                names.insert(leaf);
            }
        }
        UseTree::Rename(rename) => {
            let source = ident_name(&rename.ident);
            let alias = ident_name(&rename.rename);
            if source == "self" {
                names.insert(alias);
            } else {
                names.insert(source);
                names.insert(alias);
            }
        }
        UseTree::Group(group) => group
            .items
            .iter()
            .for_each(|tree| collect_use_names_with_parent(tree, parent, count_glob, names)),
        UseTree::Glob(_) if count_glob => {
            names.insert(SHADOW_GLOB.to_string());
        }
        UseTree::Glob(_) => {}
    }
}

fn collect_token_idents(tokens: proc_macro2::TokenStream, names: &mut HashSet<String>) {
    for token in tokens {
        match token {
            proc_macro2::TokenTree::Ident(ident) => {
                names.insert(ident_name(&ident));
            }
            proc_macro2::TokenTree::Group(group) => collect_token_idents(group.stream(), names),
            _ => {}
        }
    }
}

fn operation_proof_count(
    operations: &[HashSet<String>],
    proof_ident: &str,
    allow_identifier: bool,
) -> usize {
    operations
        .iter()
        .filter(|proofs| {
            proofs.iter().any(|proof| {
                if let Some(ident) = proof.strip_prefix("ident:") {
                    return allow_identifier && ident == proof_ident;
                }
                let literal_or_macro = proof
                    .strip_prefix("literal:")
                    .or_else(|| proof.strip_prefix("macro:"));
                literal_or_macro.is_some_and(|value| {
                    (!allow_identifier
                        || !proof_ident
                            .chars()
                            .all(|character| character == '_' || character.is_ascii_alphanumeric()))
                        && value.contains(proof_ident)
                })
            })
        })
        .count()
}

fn direct_operation_ident_count(operations: &[Option<String>], proof_ident: &str) -> usize {
    operations
        .iter()
        .filter(|ident| ident.as_deref() == Some(proof_ident))
        .count()
}

fn validate_non_model_post_constant(
    path: &str,
    item: &str,
    module_items: &[Item],
    proof_ident: &str,
    violations: &mut Vec<String>,
) -> bool {
    let constants: Vec<_> = module_items
        .iter()
        .filter_map(|candidate| match candidate {
            Item::Const(definition) if definition.ident == proof_ident => Some(definition),
            _ => None,
        })
        .collect();
    let static_count = module_items
        .iter()
        .filter(|candidate| {
            matches!(candidate, Item::Static(definition) if definition.ident == proof_ident)
        })
        .count();
    if constants.len() != 1 || static_count != 0 {
        violations.push(format!(
            "{path}:{item}: non-model POST proof `{proof_ident}` must resolve to exactly one immutable module-level const (consts={}, statics={static_count})",
            constants.len(),
        ));
        return false;
    }

    let definition = constants[0];
    if !type_is_immutable_str_reference(&definition.ty) {
        violations.push(format!(
            "{path}:{item}: non-model POST proof `{proof_ident}` must have type `&str`"
        ));
        return false;
    }
    let Expr::Lit(literal) = definition.expr.as_ref() else {
        violations.push(format!(
            "{path}:{item}: non-model POST proof `{proof_ident}` must be a direct string literal"
        ));
        return false;
    };
    let syn::Lit::Str(url) = &literal.lit else {
        violations.push(format!(
            "{path}:{item}: non-model POST proof `{proof_ident}` must be a string literal"
        ));
        return false;
    };
    if is_model_family_destination(&url.value()) {
        violations.push(format!(
            "{path}:{item}: non-model POST proof `{proof_ident}` resolves to a model-family destination"
        ));
        return false;
    }
    true
}

fn type_is_immutable_str_reference(ty: &Type) -> bool {
    matches!(
        ty,
        Type::Reference(reference)
            if reference.mutability.is_none()
                && matches!(
                    reference.elem.as_ref(),
                    Type::Path(path) if path.qself.is_none() && path.path.is_ident("str")
                )
    )
}

fn parse_registered_file<'a>(
    input: &ValidationInput,
    relative_path: &str,
    parsed_files: &'a mut HashMap<PathBuf, syn::File>,
    violations: &mut Vec<String>,
) -> Option<&'a syn::File> {
    let path = input.repo_root.join(relative_path);
    if !parsed_files.contains_key(&path) {
        match fs::read_to_string(&path)
            .map_err(|error| format!("failed to read: {error}"))
            .and_then(|source| {
                rsi_common::rust_syntax::parse_file(&source).map_err(|error| error.to_string())
            }) {
            Ok(file) => {
                parsed_files.insert(path.clone(), file);
            }
            Err(error) => {
                violations.push(format!("{relative_path}: {error}"));
                return None;
            }
        }
    }
    parsed_files.get(&path)
}

// #1655: distinguish free functions from impl methods when checking exclusion twin parity.
#[derive(Clone, Copy, PartialEq, Eq)]
enum AstItemKind {
    Fn,
    ImplFn,
}

#[derive(Clone, Copy)]
struct AstItem<'a> {
    // #1655: keep item kind so a free fn can never pair with an impl method.
    kind: AstItemKind,
    // #1655: keep item visibility so complementary platform cfg twins must match visibility.
    vis: &'a syn::Visibility,
    signature: &'a Signature,
    block: &'a Block,
    module_items: &'a [Item],
    // #1655: keep item attributes so complementary platform cfg stubs can be distinguished from duplicate production items.
    attrs: &'a [Attribute],
}

// #1655: pure OS/platform cfg predicates allowed in a mutually exclusive cfg/not(cfg) exclusion pair.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PlatformCfgPredicate {
    Unix,
    Windows,
    TargetOs(String),
}

// #1655: collect ItemFacts for one exclusion candidate under the validation scope.
fn collect_exclusion_facts<'a>(
    file: &syn::File,
    item: AstItem<'_>,
    scope: &ValidationScope<'a>,
) -> ItemFacts<'a> {
    let mut facts = ItemFacts::new("", None, HashSet::new(), canonical_path_aliases(file));
    facts.socket_aliases = Some(scope.socket_aliases);
    facts
        .post_builders
        .extend(signature_request_builders(item.signature));
    facts
        .http_clients
        .extend(signature_http_clients(item.signature));
    facts
        .local_bindings
        .extend(signature_binding_idents(item.signature));
    facts.bind_socket_params(item.signature);
    facts.visit_block(item.block);
    facts
}

// #1655: accept a single exclusion item or an exact platform cfg/not(cfg) pair whose twin has matching visibility/signature and is a pure sink-free stub.
fn resolve_exclusion_item<'a, 's>(
    file: &syn::File,
    matches: &[AstItem<'a>],
    scope: &ValidationScope<'s>,
) -> Option<(AstItem<'a>, ItemFacts<'s>)> {
    match matches {
        [only] => Some((*only, collect_exclusion_facts(file, *only, scope))),
        [first, second]
            if complementary_platform_cfg_pair(*first, *second)
                && twins_have_signature_and_vis_parity(*first, *second) =>
        {
            let first_facts = collect_exclusion_facts(file, *first, scope);
            let second_facts = collect_exclusion_facts(file, *second, scope);
            let first_stub = !first_facts.macro_sink
                && facts_build_a_value_only(&first_facts)
                && is_pure_stub_twin(file, *first, scope);
            let second_stub = !second_facts.macro_sink
                && facts_build_a_value_only(&second_facts)
                && is_pure_stub_twin(file, *second, scope);
            match (first_stub, second_stub) {
                (false, true) => Some((*first, first_facts)),
                (true, false) => Some((*second, second_facts)),
                _ => None,
            }
        }
        _ => None,
    }
}

// #1655: require complementary platform cfg twins to share item kind, visibility, and fn signature types.
fn twins_have_signature_and_vis_parity(first: AstItem<'_>, second: AstItem<'_>) -> bool {
    first.kind == second.kind
        && visibilities_match(first.vis, second.vis)
        && signatures_have_parity(first.signature, second.signature)
}

// #1655: structural visibility equality without requiring extra syn traits.
fn visibilities_match(left: &syn::Visibility, right: &syn::Visibility) -> bool {
    match (left, right) {
        (syn::Visibility::Public(_), syn::Visibility::Public(_))
        | (syn::Visibility::Inherited, syn::Visibility::Inherited) => true,
        (syn::Visibility::Restricted(left), syn::Visibility::Restricted(right)) => {
            paths_match(&left.path, &right.path)
        }
        _ => false,
    }
}

// #1655: structural signature parity comparing modifiers, generics, parameter types (ignoring binding names), and return type.
fn signatures_have_parity(left: &Signature, right: &Signature) -> bool {
    left.constness.is_some() == right.constness.is_some()
        && left.asyncness.is_some() == right.asyncness.is_some()
        && matches!(
            (&left.safety, &right.safety),
            (syn::Safety::Safe(_), syn::Safety::Safe(_))
                | (syn::Safety::Unsafe(_), syn::Safety::Unsafe(_))
                | (syn::Safety::Default, syn::Safety::Default)
        )
        && abis_match(left.abi.as_ref(), right.abi.as_ref())
        && left.ident == right.ident
        && generics_match(&left.generics, &right.generics)
        && match (&left.variadic, &right.variadic) {
            (None, None) => true,
            (Some(left), Some(right)) => left.attrs.is_empty() && right.attrs.is_empty(),
            _ => false,
        }
        && left.inputs.len() == right.inputs.len()
        && left
            .inputs
            .iter()
            .zip(right.inputs.iter())
            .all(|(left_arg, right_arg)| fn_args_match(left_arg, right_arg))
        && return_types_match(&left.output, &right.output)
}

// #1655: compare optional extern ABI specifications structurally.
fn abis_match(left: Option<&syn::Abi>, right: Option<&syn::Abi>) -> bool {
    match (left, right) {
        (None, None) => true,
        (Some(left), Some(right)) => {
            left.name.as_ref().map(LitStr::value) == right.name.as_ref().map(LitStr::value)
        }
        _ => false,
    }
}

// #1655: compare generic parameter lists and optional where clauses, failing closed on unhandled forms.
fn generics_match(left: &syn::Generics, right: &syn::Generics) -> bool {
    if left.params.len() != right.params.len() {
        return false;
    }
    let params_equal = left
        .params
        .iter()
        .zip(right.params.iter())
        .all(|(left, right)| match (left, right) {
            (syn::GenericParam::Lifetime(left), syn::GenericParam::Lifetime(right)) => {
                left.attrs.is_empty()
                    && right.attrs.is_empty()
                    && left.lifetime.ident == right.lifetime.ident
                    && left.bounds.len() == right.bounds.len()
                    && left
                        .bounds
                        .iter()
                        .zip(right.bounds.iter())
                        .all(|(l, r)| l.ident == r.ident)
            }
            (syn::GenericParam::Type(left), syn::GenericParam::Type(right)) => {
                left.attrs.is_empty()
                    && right.attrs.is_empty()
                    && left.ident == right.ident
                    && type_param_bounds_match(&left.bounds, &right.bounds)
                    && match (&left.default, &right.default) {
                        (None, None) => true,
                        (Some((_, l)), Some((_, r))) => types_match(l, r),
                        _ => false,
                    }
            }
            (syn::GenericParam::Const(left), syn::GenericParam::Const(right)) => {
                left.attrs.is_empty()
                    && right.attrs.is_empty()
                    && left.ident == right.ident
                    && types_match(&left.ty, &right.ty)
                    && left.default.is_none()
                    && right.default.is_none()
            }
            _ => false,
        });
    let where_equal = match (&left.where_clause, &right.where_clause) {
        (None, None) => true,
        (Some(left), Some(right)) => {
            left.predicates.len() == right.predicates.len()
                && left
                    .predicates
                    .iter()
                    .zip(right.predicates.iter())
                    .all(|(left, right)| match (left, right) {
                        (
                            syn::WherePredicate::Lifetime(left),
                            syn::WherePredicate::Lifetime(right),
                        ) => {
                            left.lifetime.ident == right.lifetime.ident
                                && left.bounds.len() == right.bounds.len()
                                && left
                                    .bounds
                                    .iter()
                                    .zip(right.bounds.iter())
                                    .all(|(l, r)| l.ident == r.ident)
                        }
                        (syn::WherePredicate::Type(left), syn::WherePredicate::Type(right)) => {
                            left.lifetimes.is_none()
                                && right.lifetimes.is_none()
                                && types_match(&left.bounded_ty, &right.bounded_ty)
                                && type_param_bounds_match(&left.bounds, &right.bounds)
                        }
                        _ => false,
                    })
        }
        _ => false,
    };
    params_equal && where_equal
}

// #1655: compare function arguments by receiver shape or parameter type while requiring empty param attributes on both twins.
fn fn_args_match(left: &FnArg, right: &FnArg) -> bool {
    match (left, right) {
        (FnArg::Receiver(left), FnArg::Receiver(right)) => {
            left.attrs.is_empty()
                && right.attrs.is_empty()
                && left.mutability.is_some() == right.mutability.is_some()
                && match (&left.kind, &right.kind) {
                    (syn::ReceiverKind::Value, syn::ReceiverKind::Value) => true,
                    (
                        syn::ReceiverKind::Reference(_, left_lt, left_mut),
                        syn::ReceiverKind::Reference(_, right_lt, right_mut),
                    ) => {
                        left_lt.as_ref().map(|lt| lt.ident.to_string())
                            == right_lt.as_ref().map(|lt| lt.ident.to_string())
                            && left_mut.is_some() == right_mut.is_some()
                    }
                    (
                        syn::ReceiverKind::Typed(_, left_ty),
                        syn::ReceiverKind::Typed(_, right_ty),
                    ) => types_match(left_ty, right_ty),
                    _ => false,
                }
        }
        (FnArg::Typed(left), FnArg::Typed(right)) => {
            left.attrs.is_empty() && right.attrs.is_empty() && types_match(&left.ty, &right.ty)
        }
        _ => false,
    }
}

// #1655: compare function return types structurally.
fn return_types_match(left: &syn::ReturnType, right: &syn::ReturnType) -> bool {
    match (left, right) {
        (syn::ReturnType::Default, syn::ReturnType::Default) => true,
        (syn::ReturnType::Type(_, left), syn::ReturnType::Type(_, right)) => {
            types_match(left, right)
        }
        _ => false,
    }
}

// #1655: structural type comparison for twin signature parity, failing closed on exotic forms.
fn types_match(left: &Type, right: &Type) -> bool {
    match (unwrap_type_parens(left), unwrap_type_parens(right)) {
        (Type::Path(left), Type::Path(right)) => {
            let qself_equal = match (&left.qself, &right.qself) {
                (None, None) => true,
                (Some(left), Some(right)) => {
                    left.position == right.position && types_match(&left.ty, &right.ty)
                }
                _ => false,
            };
            qself_equal && paths_match(&left.path, &right.path)
        }
        (Type::Reference(left), Type::Reference(right)) => {
            left.lifetime.as_ref().map(|lt| lt.ident.to_string())
                == right.lifetime.as_ref().map(|lt| lt.ident.to_string())
                && left.mutability.is_some() == right.mutability.is_some()
                && types_match(&left.elem, &right.elem)
        }
        (Type::Tuple(left), Type::Tuple(right)) => {
            left.elems.len() == right.elems.len()
                && left
                    .elems
                    .iter()
                    .zip(right.elems.iter())
                    .all(|(l, r)| types_match(l, r))
        }
        (Type::Slice(left), Type::Slice(right)) => types_match(&left.elem, &right.elem),
        (Type::Ptr(left), Type::Ptr(right)) => {
            matches!(left.mutability, syn::PointerMutability::Mut(_))
                == matches!(right.mutability, syn::PointerMutability::Mut(_))
                && types_match(&left.elem, &right.elem)
        }
        (Type::Never(_), Type::Never(_)) => true,
        (Type::ImplTrait(left), Type::ImplTrait(right)) => {
            type_param_bounds_match(&left.bounds, &right.bounds)
        }
        (Type::TraitObject(left), Type::TraitObject(right)) => {
            left.dyn_token.is_some() == right.dyn_token.is_some()
                && type_param_bounds_match(&left.bounds, &right.bounds)
        }
        _ => false,
    }
}

// #1655: strip grouping parentheses around types before structural comparison.
fn unwrap_type_parens(mut ty: &Type) -> &Type {
    loop {
        match ty {
            Type::Paren(inner) => ty = &inner.elem,
            Type::Group(inner) => ty = &inner.elem,
            _ => return ty,
        }
    }
}

// #1655: structural syn::Path comparison including leading colons and path arguments.
fn paths_match(left: &syn::Path, right: &syn::Path) -> bool {
    left.leading_colon.is_some() == right.leading_colon.is_some()
        && left.segments.len() == right.segments.len()
        && left
            .segments
            .iter()
            .zip(right.segments.iter())
            .all(|(left, right)| {
                left.ident == right.ident && path_arguments_match(&left.arguments, &right.arguments)
            })
}

// #1655: compare angle-bracketed and parenthesized path arguments structurally.
fn path_arguments_match(left: &syn::PathArguments, right: &syn::PathArguments) -> bool {
    match (left, right) {
        (syn::PathArguments::None, syn::PathArguments::None) => true,
        (syn::PathArguments::AngleBracketed(left), syn::PathArguments::AngleBracketed(right)) => {
            left.args.len() == right.args.len()
                && left
                    .args
                    .iter()
                    .zip(right.args.iter())
                    .all(|(left, right)| match (left, right) {
                        (syn::GenericArgument::Lifetime(l), syn::GenericArgument::Lifetime(r)) => {
                            l.ident == r.ident
                        }
                        (syn::GenericArgument::Type(l), syn::GenericArgument::Type(r)) => {
                            types_match(l, r)
                        }
                        (
                            syn::GenericArgument::AssocType(l),
                            syn::GenericArgument::AssocType(r),
                        ) => {
                            l.ident == r.ident
                                && l.generics.is_none()
                                && r.generics.is_none()
                                && types_match(&l.ty, &r.ty)
                        }
                        _ => false,
                    })
        }
        (syn::PathArguments::Parenthesized(left), syn::PathArguments::Parenthesized(right)) => {
            left.inputs.len() == right.inputs.len()
                && left
                    .inputs
                    .iter()
                    .zip(right.inputs.iter())
                    .all(|(l, r)| types_match(&l.ty, &r.ty))
                && return_types_match(&left.output, &right.output)
        }
        _ => false,
    }
}

// #1655: compare trait/lifetime bound lists structurally, failing closed on unhandled bound forms.
fn type_param_bounds_match(
    left: &syn::punctuated::Punctuated<syn::TypeParamBound, syn::Token![+]>,
    right: &syn::punctuated::Punctuated<syn::TypeParamBound, syn::Token![+]>,
) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right.iter())
            .all(|(left, right)| match (left, right) {
                (syn::TypeParamBound::Lifetime(l), syn::TypeParamBound::Lifetime(r)) => {
                    l.ident == r.ident
                }
                (syn::TypeParamBound::Trait(l), syn::TypeParamBound::Trait(r)) => {
                    l.lifetimes.is_none()
                        && r.lifetimes.is_none()
                        && l.maybe.is_some() == r.maybe.is_some()
                        && paths_match(&l.path, &r.path)
                }
                _ => false,
            })
}

// #1655: positively verify a fallback twin body is only an immediate Err(..), Ok(None), or None return with zero side effects or prelude shadowing.
fn is_pure_stub_twin(file: &syn::File, stub: AstItem<'_>, scope: &ValidationScope<'_>) -> bool {
    let [stmt] = stub.block.stmts.as_slice() else {
        return false;
    };
    let expr = match stmt {
        syn::Stmt::Expr(expr, None) => unwrap_return_expr(expr),
        syn::Stmt::Expr(expr @ Expr::Return(_), Some(_)) => unwrap_return_expr(expr),
        _ => return false,
    };
    let Some(expr) = expr else {
        return false;
    };
    let shadowed = shadowed_callee_names(file, stub);
    let mut prelude_shadows = shadowed.clone();
    collect_module_scope_shadows(stub.module_items, &mut prelude_shadows);
    if prelude_shadows.contains(SHADOW_GLOB)
        || ["Err", "Ok", "Some", "None"]
            .iter()
            .any(|name| prelude_shadows.contains(*name))
    {
        return false;
    }
    is_pure_stub_return_expr(
        file,
        stub.module_items,
        expr,
        &shadowed,
        &prelude_shadows,
        scope,
    )
}

// #1655: collect all non-test module-scope value/type/import/macro names that can shadow prelude symbols in a stub twin.
fn collect_module_scope_shadows(module_items: &[Item], names: &mut HashSet<String>) {
    for item in module_items {
        if item_is_test(item) {
            continue;
        }
        match item {
            Item::Fn(function) => {
                names.insert(ident_name(&function.sig.ident));
            }
            Item::Const(constant) => {
                names.insert(ident_name(&constant.ident));
            }
            Item::Static(item_static) => {
                names.insert(ident_name(&item_static.ident));
            }
            Item::Struct(item_struct) => {
                names.insert(ident_name(&item_struct.ident));
            }
            Item::Enum(item_enum) => {
                names.insert(ident_name(&item_enum.ident));
            }
            Item::Type(item_type) => {
                names.insert(ident_name(&item_type.ident));
            }
            Item::Union(item_union) => {
                names.insert(ident_name(&item_union.ident));
            }
            Item::Trait(item_trait) => {
                names.insert(ident_name(&item_trait.ident));
            }
            Item::TraitAlias(alias) => {
                names.insert(ident_name(&alias.ident));
            }
            Item::Mod(module) => {
                names.insert(ident_name(&module.ident));
            }
            Item::ExternCrate(extern_crate) => {
                let name = extern_crate.rename.as_ref().map_or_else(
                    || ident_name(&extern_crate.ident),
                    |(_, alias)| ident_name(alias),
                );
                names.insert(name);
            }
            Item::Use(item_use) => collect_use_names(&item_use.tree, true, names),
            Item::ForeignMod(foreign) => {
                for foreign_item in &foreign.items {
                    match foreign_item {
                        syn::ForeignItem::Fn(function) => {
                            names.insert(ident_name(&function.sig.ident));
                        }
                        syn::ForeignItem::Static(item_static) => {
                            names.insert(ident_name(&item_static.ident));
                        }
                        syn::ForeignItem::Type(item_type) => {
                            names.insert(ident_name(&item_type.ident));
                        }
                        _ => {
                            names.insert(SHADOW_GLOB.to_string());
                        }
                    }
                }
            }
            Item::Impl(_) => {}
            _ => {
                names.insert(SHADOW_GLOB.to_string());
            }
        }
    }
}

// #1655: reject helper string conversions when any non-test trait in the file defines into/to_string/to_owned or a macro item.
fn file_defines_conversion_trait_method(items: &[Item]) -> bool {
    items.iter().any(|item| {
        if item_is_test(item) {
            return false;
        }
        match item {
            Item::Trait(item_trait) => item_trait.items.iter().any(|trait_item| match trait_item {
                syn::TraitItem::Fn(method) => matches!(
                    ident_name(&method.sig.ident).as_str(),
                    "into" | "to_string" | "to_owned"
                ),
                syn::TraitItem::Macro(_) | syn::TraitItem::Verbatim(_) => true,
                _ => false,
            }),
            Item::Mod(module) => module
                .content
                .as_ref()
                .is_some_and(|(_, nested)| file_defines_conversion_trait_method(nested)),
            _ => false,
        }
    })
}

// #1655: unwrap optional parentheses, groups, or a single explicit `return <expr>`.
fn unwrap_return_expr(expr: &Expr) -> Option<&Expr> {
    match expr {
        Expr::Paren(inner) => unwrap_return_expr(&inner.expr),
        Expr::Group(inner) => unwrap_return_expr(&inner.expr),
        Expr::Return(ret) => ret.expr.as_deref().map(unwrap_parens),
        other => Some(other),
    }
}

// #1655: strip expression grouping parentheses/groups without unwrapping blocks or calls.
fn unwrap_parens(mut expr: &Expr) -> &Expr {
    loop {
        match expr {
            Expr::Paren(inner) => expr = &inner.expr,
            Expr::Group(inner) => expr = &inner.expr,
            _ => return expr,
        }
    }
}

// #1655: accept only Err(<pure error>), Ok(None), or None in a pure platform stub body.
fn is_pure_stub_return_expr(
    file: &syn::File,
    module_items: &[Item],
    expr: &Expr,
    shadowed: &HashSet<String>,
    prelude_shadows: &HashSet<String>,
    scope: &ValidationScope<'_>,
) -> bool {
    match unwrap_parens(expr) {
        Expr::Path(path) => is_prelude_variant_path(path, prelude_shadows, "Option", "None"),
        Expr::Call(call) => {
            let Expr::Path(func) = unwrap_parens(call.func.as_ref()) else {
                return false;
            };
            if call.args.len() != 1 {
                return false;
            }
            let arg = unwrap_parens(&call.args[0]);
            if is_prelude_variant_path(func, prelude_shadows, "Result", "Err") {
                return is_pure_stub_error_payload(
                    file,
                    module_items,
                    arg,
                    shadowed,
                    prelude_shadows,
                    scope,
                );
            }
            if is_prelude_variant_path(func, prelude_shadows, "Result", "Ok") {
                return matches!(
                    arg,
                    Expr::Path(path) if is_prelude_variant_path(path, prelude_shadows, "Option", "None")
                );
            }
            false
        }
        _ => false,
    }
}

// #1655: match unshadowed prelude Result::{Ok,Err} or Option::None paths (bare or canonical std/core paths).
fn is_prelude_variant_path(
    path: &ExprPath,
    prelude_shadows: &HashSet<String>,
    enum_name: &str,
    variant_name: &str,
) -> bool {
    if path.qself.is_some() {
        return false;
    }
    let segments: Vec<String> = path
        .path
        .segments
        .iter()
        .map(|segment| ident_name(&segment.ident))
        .collect();
    match segments.as_slice() {
        [variant] if variant == variant_name => {
            path.path.leading_colon.is_none()
                && !prelude_shadows.contains(SHADOW_GLOB)
                && !prelude_shadows.contains(variant_name)
        }
        [ty, variant] if ty == enum_name && variant == variant_name => {
            path.path.leading_colon.is_none()
                && !prelude_shadows.contains(SHADOW_GLOB)
                && !prelude_shadows.contains(enum_name)
        }
        [root, module, ty, variant]
            if matches!(root.as_str(), "std" | "core")
                && ((enum_name == "Result" && module == "result")
                    || (enum_name == "Option" && module == "option"))
                && ty == enum_name
                && variant == variant_name =>
        {
            path.path.leading_colon.is_some()
                || (!prelude_shadows.contains(SHADOW_GLOB) && !prelude_shadows.contains(root))
        }
        _ => false,
    }
}

// #1655: allow literals, same-module struct/enum error values, or one call to a same-file pure error-constructor helper inside Err(..).
fn is_pure_stub_error_payload(
    file: &syn::File,
    module_items: &[Item],
    expr: &Expr,
    shadowed: &HashSet<String>,
    prelude_shadows: &HashSet<String>,
    scope: &ValidationScope<'_>,
) -> bool {
    if is_pure_stub_datum(module_items, expr) {
        return true;
    }
    let Expr::Call(call) = unwrap_parens(expr) else {
        return false;
    };
    let Expr::Path(func) = unwrap_parens(call.func.as_ref()) else {
        return false;
    };
    if func.qself.is_some() || func.path.leading_colon.is_some() || func.path.segments.len() != 1 {
        return false;
    }
    let helper_name = ident_name(&func.path.segments[0].ident);
    if shadowed.contains(SHADOW_GLOB)
        || shadowed.contains(&helper_name)
        || prelude_shadows.contains(SHADOW_GLOB)
    {
        return false;
    }
    let args: Vec<&Expr> = call.args.iter().map(unwrap_parens).collect();
    if !args.iter().all(|arg| is_pure_stub_datum(module_items, arg)) {
        return false;
    }
    is_pure_error_constructor_helper(
        file,
        module_items,
        &helper_name,
        &args,
        prelude_shadows,
        scope,
    )
}

// #1655: check a call-free pure datum (literal, tuple, or same-module struct/enum construction) with zero method calls, closures, loops, async/await, or macros.
fn is_pure_stub_datum(module_items: &[Item], expr: &Expr) -> bool {
    match unwrap_parens(expr) {
        Expr::Lit(_) => true,
        Expr::Tuple(tuple) => tuple
            .elems
            .iter()
            .all(|elem| is_pure_stub_datum(module_items, elem)),
        Expr::Path(path) => {
            path.qself.is_none() && is_same_module_unit_value(module_items, &path.path)
        }
        Expr::Struct(literal) => {
            literal.qself.is_none()
                && literal.rest.is_none()
                && find_same_module_named_fields(module_items, &literal.path).is_some()
                && literal
                    .fields
                    .iter()
                    .all(|field| is_pure_stub_datum(module_items, &field.expr))
        }
        Expr::Call(call) => {
            let Expr::Path(func) = unwrap_parens(call.func.as_ref()) else {
                return false;
            };
            func.qself.is_none()
                && find_same_module_unnamed_fields(module_items, &func.path, call.args.len())
                    .is_some()
                && call
                    .args
                    .iter()
                    .all(|arg| is_pure_stub_datum(module_items, arg))
        }
        _ => false,
    }
}

// #1655: classify helper parameters to restrict string conversions strictly to proven String targets.
#[derive(Clone, Copy)]
enum HelperParamKind {
    Plain,
    StrLitRef,
    StrLitIntoString,
}

// #1655: match an unshadowed immutable &str parameter type.
fn is_unshadowed_str_ref(ty: &Type) -> bool {
    let Type::Reference(reference) = unwrap_type_parens(ty) else {
        return false;
    };
    if reference.mutability.is_some() {
        return false;
    }
    let Type::Path(path) = unwrap_type_parens(&reference.elem) else {
        return false;
    };
    path.qself.is_none()
        && path.path.leading_colon.is_none()
        && path.path.segments.len() == 1
        && path.path.segments[0].arguments.is_empty()
        && ident_name(&path.path.segments[0].ident) == "str"
}

// #1655: match an unshadowed String, std::string::String, or alloc::string::String type.
fn is_unshadowed_string_type(ty: &Type, shadows: &HashSet<String>) -> bool {
    let Type::Path(path) = unwrap_type_parens(ty) else {
        return false;
    };
    if path.qself.is_some()
        || !path
            .path
            .segments
            .iter()
            .all(|segment| segment.arguments.is_empty())
    {
        return false;
    }
    let segments: Vec<String> = path
        .path
        .segments
        .iter()
        .map(|segment| ident_name(&segment.ident))
        .collect();
    match segments.as_slice() {
        [name] if name == "String" => {
            path.path.leading_colon.is_none()
                && !shadows.contains(SHADOW_GLOB)
                && !shadows.contains("String")
        }
        [root, module, name]
            if matches!(root.as_str(), "std" | "alloc")
                && module == "string"
                && name == "String" =>
        {
            path.path.leading_colon.is_some()
                || (!shadows.contains(SHADOW_GLOB) && !shadows.contains(root))
        }
        _ => false,
    }
}

// #1655: match an unshadowed single-bound `impl Into<String>` (or std/core::convert::Into<String>) parameter type.
fn is_unshadowed_impl_into_string(ty: &Type, shadows: &HashSet<String>) -> bool {
    let Type::ImplTrait(impl_trait) = unwrap_type_parens(ty) else {
        return false;
    };
    if impl_trait.bounds.len() != 1 {
        return false;
    }
    let syn::TypeParamBound::Trait(bound) = &impl_trait.bounds[0] else {
        return false;
    };
    if bound.lifetimes.is_some() || bound.maybe.is_some() {
        return false;
    }
    let segments: Vec<&syn::PathSegment> = bound.path.segments.iter().collect();
    let into_segment = match segments.as_slice() {
        [into] if ident_name(&into.ident) == "Into" => {
            if bound.path.leading_colon.is_some()
                || shadows.contains(SHADOW_GLOB)
                || shadows.contains("Into")
            {
                return false;
            }
            *into
        }
        [root, convert, into]
            if matches!(ident_name(&root.ident).as_str(), "std" | "core")
                && ident_name(&convert.ident) == "convert"
                && ident_name(&into.ident) == "Into"
                && root.arguments.is_empty()
                && convert.arguments.is_empty() =>
        {
            let root_name = ident_name(&root.ident);
            if bound.path.leading_colon.is_none()
                && (shadows.contains(SHADOW_GLOB) || shadows.contains(&root_name))
            {
                return false;
            }
            *into
        }
        _ => return false,
    };
    let syn::PathArguments::AngleBracketed(args) = &into_segment.arguments else {
        return false;
    };
    if args.args.len() != 1 {
        return false;
    }
    matches!(
        &args.args[0],
        syn::GenericArgument::Type(inner) if is_unshadowed_string_type(inner, shadows)
    )
}

// #1655: verify a same-file unconditional fn only constructs a same-module error struct/enum value from literals or proven String conversions.
fn is_pure_error_constructor_helper(
    file: &syn::File,
    module_items: &[Item],
    helper_name: &str,
    call_args: &[&Expr],
    prelude_shadows: &HashSet<String>,
    scope: &ValidationScope<'_>,
) -> bool {
    let matches = find_items(file, helper_name);
    let [helper] = matches.as_slice() else {
        return false;
    };
    if helper.kind != AstItemKind::Fn
        || !std::ptr::eq(helper.module_items, module_items)
        || !sole_unconditional_fn(module_items, helper_name)
        || helper.signature.asyncness.is_some()
        || matches!(helper.signature.safety, syn::Safety::Unsafe(_))
        || !helper.signature.generics.params.is_empty()
        || helper.signature.generics.where_clause.is_some()
        || helper.signature.inputs.len() != call_args.len()
    {
        return false;
    }
    let helper_facts = collect_exclusion_facts(file, *helper, scope);
    if helper_facts.macro_sink || !facts_build_a_value_only(&helper_facts) {
        return false;
    }
    let mut helper_shadows = prelude_shadows.clone();
    helper_shadows.extend(item_shadowed_names(*helper, true));
    let has_conversion_trait = file_defines_conversion_trait_method(&file.items);
    let mut params = HashMap::new();
    for (input, arg) in helper.signature.inputs.iter().zip(call_args.iter()) {
        let FnArg::Typed(typed) = input else {
            return false;
        };
        if !typed.attrs.is_empty() {
            return false;
        }
        let Pat::Ident(binding) = typed.pat.as_ref() else {
            return false;
        };
        if binding.subpat.is_some() {
            return false;
        }
        let is_str_lit = matches!(
            unwrap_parens(arg),
            Expr::Lit(literal) if matches!(literal.lit, syn::Lit::Str(_))
        );
        let kind = if is_str_lit && is_unshadowed_impl_into_string(&typed.ty, &helper_shadows) {
            HelperParamKind::StrLitIntoString
        } else if is_str_lit && is_unshadowed_str_ref(&typed.ty) {
            HelperParamKind::StrLitRef
        } else {
            HelperParamKind::Plain
        };
        params.insert(ident_name(&binding.ident), kind);
    }
    let [stmt] = helper.block.stmts.as_slice() else {
        return false;
    };
    let expr = match stmt {
        syn::Stmt::Expr(expr, None) => unwrap_return_expr(expr),
        syn::Stmt::Expr(expr @ Expr::Return(_), Some(_)) => unwrap_return_expr(expr),
        _ => return false,
    };
    let Some(expr) = expr else {
        return false;
    };
    is_pure_error_constructor_body(
        module_items,
        expr,
        &params,
        &helper_shadows,
        has_conversion_trait,
    )
}

// #1655: require the error-constructor helper body to build only a same-module struct or enum value with typed field checking.
fn is_pure_error_constructor_body(
    module_items: &[Item],
    expr: &Expr,
    params: &HashMap<String, HelperParamKind>,
    helper_shadows: &HashSet<String>,
    has_conversion_trait: bool,
) -> bool {
    match unwrap_parens(expr) {
        Expr::Path(path) => {
            path.qself.is_none() && is_same_module_unit_value(module_items, &path.path)
        }
        Expr::Struct(literal) => {
            if literal.qself.is_some() || literal.rest.is_some() {
                return false;
            }
            let Some(declared_fields) = find_same_module_named_fields(module_items, &literal.path)
            else {
                return false;
            };
            literal.fields.iter().all(|field| {
                let expected_ty = match &field.member {
                    syn::Member::Named(name) => declared_fields
                        .named
                        .iter()
                        .find(|declared| declared.ident.as_ref() == Some(name))
                        .map(|declared| &declared.ty),
                    syn::Member::Unnamed(_) => None,
                };
                is_pure_helper_field_expr(
                    module_items,
                    &field.expr,
                    expected_ty,
                    params,
                    helper_shadows,
                    has_conversion_trait,
                )
            })
        }
        Expr::Call(call) => {
            let Expr::Path(func) = unwrap_parens(call.func.as_ref()) else {
                return false;
            };
            if func.qself.is_some() {
                return false;
            }
            let Some(declared_fields) =
                find_same_module_unnamed_fields(module_items, &func.path, call.args.len())
            else {
                return false;
            };
            call.args
                .iter()
                .zip(declared_fields.unnamed.iter())
                .all(|(arg, declared)| {
                    is_pure_helper_field_expr(
                        module_items,
                        arg,
                        Some(&declared.ty),
                        params,
                        helper_shadows,
                        has_conversion_trait,
                    )
                })
        }
        _ => false,
    }
}

// #1655: disallow arbitrary .into() calls; admit .into()/.to_string()/.to_owned() only on proven string-literal params into unshadowed String fields.
fn is_pure_helper_field_expr(
    module_items: &[Item],
    expr: &Expr,
    expected_field_ty: Option<&Type>,
    params: &HashMap<String, HelperParamKind>,
    helper_shadows: &HashSet<String>,
    has_conversion_trait: bool,
) -> bool {
    match unwrap_parens(expr) {
        Expr::Lit(_) => true,
        Expr::Tuple(tuple) => tuple.elems.iter().all(|elem| {
            is_pure_helper_field_expr(
                module_items,
                elem,
                None,
                params,
                helper_shadows,
                has_conversion_trait,
            )
        }),
        Expr::Path(path) if path.qself.is_none() && path.path.leading_colon.is_none() => {
            if let Some(ident) = path.path.get_ident()
                && params.contains_key(&ident_name(ident))
            {
                return true;
            }
            is_same_module_unit_value(module_items, &path.path)
        }
        Expr::MethodCall(call)
            if call.args.is_empty()
                && call.turbofish.is_none()
                && !has_conversion_trait
                && !helper_shadows.contains(SHADOW_GLOB)
                && expected_field_ty
                    .is_some_and(|ty| is_unshadowed_string_type(ty, helper_shadows)) =>
        {
            let Expr::Path(path) = unwrap_parens(&call.receiver) else {
                return false;
            };
            if path.qself.is_some() || path.path.leading_colon.is_some() {
                return false;
            }
            let Some(ident) = path.path.get_ident() else {
                return false;
            };
            let param_kind = params.get(&ident_name(ident)).copied();
            match ident_name(&call.method).as_str() {
                "into" => {
                    !helper_shadows.contains("Into")
                        && matches!(param_kind, Some(HelperParamKind::StrLitIntoString))
                }
                "to_string" => {
                    !helper_shadows.contains("ToString")
                        && matches!(param_kind, Some(HelperParamKind::StrLitRef))
                }
                "to_owned" => {
                    !helper_shadows.contains("ToOwned")
                        && matches!(param_kind, Some(HelperParamKind::StrLitRef))
                }
                _ => false,
            }
        }
        other => is_pure_error_constructor_body(
            module_items,
            other,
            params,
            helper_shadows,
            has_conversion_trait,
        ),
    }
}

// #1655: match a unique same-module unit struct or unit enum variant (never a fn or external path).
fn is_same_module_unit_value(module_items: &[Item], path: &syn::Path) -> bool {
    if path.leading_colon.is_some() {
        return false;
    }
    let segments: Vec<String> = path
        .segments
        .iter()
        .map(|segment| ident_name(&segment.ident))
        .collect();
    match segments.as_slice() {
        [struct_name] => find_unique_module_struct(module_items, struct_name)
            .is_some_and(|item| matches!(item.fields, syn::Fields::Unit)),
        [enum_name, variant_name] => {
            find_unique_module_enum_variant(module_items, enum_name, variant_name)
                .is_some_and(|variant| matches!(variant.fields, syn::Fields::Unit))
        }
        _ => false,
    }
}

// #1655: resolve the named fields of a unique same-module struct or struct enum variant.
fn find_same_module_named_fields<'a>(
    module_items: &'a [Item],
    path: &syn::Path,
) -> Option<&'a syn::FieldsNamed> {
    if path.leading_colon.is_some() {
        return None;
    }
    let segments: Vec<String> = path
        .segments
        .iter()
        .map(|segment| ident_name(&segment.ident))
        .collect();
    let fields = match segments.as_slice() {
        [struct_name] => &find_unique_module_struct(module_items, struct_name)?.fields,
        [enum_name, variant_name] => {
            &find_unique_module_enum_variant(module_items, enum_name, variant_name)?.fields
        }
        _ => return None,
    };
    match fields {
        syn::Fields::Named(named) => Some(named),
        _ => None,
    }
}

// #1655: resolve the unnamed fields of a unique same-module tuple struct or tuple enum variant with exact arity.
fn find_same_module_unnamed_fields<'a>(
    module_items: &'a [Item],
    path: &syn::Path,
    arity: usize,
) -> Option<&'a syn::FieldsUnnamed> {
    if path.leading_colon.is_some() {
        return None;
    }
    let segments: Vec<String> = path
        .segments
        .iter()
        .map(|segment| ident_name(&segment.ident))
        .collect();
    let fields = match segments.as_slice() {
        [struct_name] => &find_unique_module_struct(module_items, struct_name)?.fields,
        [enum_name, variant_name] => {
            &find_unique_module_enum_variant(module_items, enum_name, variant_name)?.fields
        }
        _ => return None,
    };
    match fields {
        syn::Fields::Unnamed(unnamed) if unnamed.unnamed.len() == arity => Some(unnamed),
        _ => None,
    }
}

// #1655: find the single unconditional non-test struct of `name` in `module_items`.
fn find_unique_module_struct<'a>(
    module_items: &'a [Item],
    name: &str,
) -> Option<&'a syn::ItemStruct> {
    let found: Vec<&syn::ItemStruct> = module_items
        .iter()
        .filter_map(|item| match item {
            Item::Struct(def) if ident_name(&def.ident) == name => Some(def),
            _ => None,
        })
        .collect();
    let [only] = found.as_slice() else {
        return None;
    };
    (!has_cfg_test(&only.attrs) && !attrs_are_cfg_gated(&only.attrs)).then_some(only)
}

// #1655: find the single unconditional non-test enum variant `enum_name::variant_name` in `module_items`.
fn find_unique_module_enum_variant<'a>(
    module_items: &'a [Item],
    enum_name: &str,
    variant_name: &str,
) -> Option<&'a syn::Variant> {
    let found: Vec<&syn::ItemEnum> = module_items
        .iter()
        .filter_map(|item| match item {
            Item::Enum(def) if ident_name(&def.ident) == enum_name => Some(def),
            _ => None,
        })
        .collect();
    let [only] = found.as_slice() else {
        return None;
    };
    if has_cfg_test(&only.attrs) || attrs_are_cfg_gated(&only.attrs) {
        return None;
    }
    only.variants
        .iter()
        .find(|variant| ident_name(&variant.ident) == variant_name)
}

// #1655: verify two same-module items carry exact complementary platform cfg attributes (P and not(P)).
fn complementary_platform_cfg_pair(first: AstItem<'_>, second: AstItem<'_>) -> bool {
    if !std::ptr::eq(first.module_items, second.module_items) {
        return false;
    }
    let (Some((neg_first, pred_first)), Some((neg_second, pred_second))) = (
        platform_cfg_predicate(first.attrs),
        platform_cfg_predicate(second.attrs),
    ) else {
        return false;
    };
    pred_first == pred_second && neg_first != neg_second
}

// #1655: parse a single unconditional platform cfg predicate (or its single not(..) negation), failing closed on cfg_attr or multiple cfgs.
fn platform_cfg_predicate(attrs: &[Attribute]) -> Option<(bool, PlatformCfgPredicate)> {
    if attrs.iter().any(|attr| attr.path().is_ident("cfg_attr")) {
        return None;
    }
    let cfgs: Vec<&Attribute> = attrs
        .iter()
        .filter(|attr| attr.path().is_ident("cfg"))
        .collect();
    let [cfg] = cfgs.as_slice() else {
        return None;
    };
    let meta = cfg.parse_args::<syn::Meta>().ok()?;
    match meta {
        syn::Meta::List(list) if list.path.is_ident("not") => {
            let inner = list.parse_args::<syn::Meta>().ok()?;
            plain_platform_predicate(&inner).map(|pred| (true, pred))
        }
        other => plain_platform_predicate(&other).map(|pred| (false, pred)),
    }
}

// #1655: restrict platform cfg pairing to unix, windows, or non-empty target_os literals only.
fn plain_platform_predicate(meta: &syn::Meta) -> Option<PlatformCfgPredicate> {
    match meta {
        syn::Meta::Path(path) if path.is_ident("unix") => Some(PlatformCfgPredicate::Unix),
        syn::Meta::Path(path) if path.is_ident("windows") => Some(PlatformCfgPredicate::Windows),
        syn::Meta::NameValue(pair) if pair.path.is_ident("target_os") => match &pair.value {
            Expr::Lit(literal) => match &literal.lit {
                syn::Lit::Str(value) if !value.value().is_empty() => {
                    Some(PlatformCfgPredicate::TargetOs(value.value()))
                }
                _ => None,
            },
            _ => None,
        },
        _ => None,
    }
}

fn find_items<'a>(file: &'a syn::File, selector: &str) -> Vec<AstItem<'a>> {
    let mut found = Vec::new();
    find_items_in(&file.items, selector, false, &mut found);
    found
}

fn find_items_in<'a>(
    items: &'a [Item],
    selector: &str,
    inherited_test: bool,
    found: &mut Vec<AstItem<'a>>,
) {
    for item in items {
        let item_test = inherited_test || item_is_test(item);
        match item {
            Item::Fn(function) if !item_test && function.sig.ident == selector => {
                found.push(AstItem {
                    kind: AstItemKind::Fn,
                    vis: &function.vis,
                    signature: &function.sig,
                    block: &function.block,
                    module_items: items,
                    attrs: &function.attrs,
                });
            }
            Item::Impl(item_impl) if !item_test => {
                find_impl_items(item_impl, items, selector, found);
            }
            Item::Mod(module) => {
                if let Some((_, nested)) = &module.content {
                    find_items_in(nested, selector, item_test, found);
                }
            }
            _ => {}
        }
    }
}

fn find_impl_items<'a>(
    item_impl: &'a ItemImpl,
    module_items: &'a [Item],
    selector: &str,
    found: &mut Vec<AstItem<'a>>,
) {
    let Some((type_name, method_name)) = selector.split_once("::") else {
        return;
    };
    let Type::Path(self_type) = item_impl.self_ty.as_ref() else {
        return;
    };
    if !self_type
        .path
        .segments
        .last()
        .is_some_and(|segment| segment.ident == type_name)
    {
        return;
    }
    for item in &item_impl.items {
        if let ImplItem::Fn(method) = item
            && !has_cfg_test(&method.attrs)
            && method.sig.ident == method_name
        {
            found.push(AstItem {
                kind: AstItemKind::ImplFn,
                vis: &method.vis,
                signature: &method.sig,
                block: &method.block,
                module_items,
                attrs: &method.attrs,
            });
        }
    }
}

fn item_is_test(item: &Item) -> bool {
    match item {
        Item::Fn(item) => has_cfg_test(&item.attrs),
        Item::Impl(item) => has_cfg_test(&item.attrs),
        Item::Mod(item) => item.ident == "tests" || has_cfg_test(&item.attrs),
        _ => false,
    }
}

/// A test item: `#[test]`, `#[tokio::test]` (#1021 P3: a moved test lost the
/// shard `cfg` that used to mark it) or a `cfg` whose predicate requires
/// `test` (#920). A `cfg` that can hold in a production build, such as
/// `not(test)`, `any(unix, not(test))`, the test-shard gates or a feature named
/// `attest`, does not hide the item: it compiles there, so its sinks, twins
/// and proofs must be read.
fn has_cfg_test(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path().is_ident("test")
            || is_tokio_test(attr.path())
            || (attr.path().is_ident("cfg")
                && attr
                    .parse_args::<syn::Meta>()
                    .is_ok_and(|predicate| cfg_requires_test(&predicate)))
    })
}

/// Whether a `cfg` predicate can only hold in a test build: `test`, an `all`
/// with at least one arm that requires it, or a non-empty `any` whose every
/// arm requires it. `not(..)`, any other atom and an unparsable predicate fail
/// closed (they may hold in production). `feature = "test-seam"` counts as
/// test-only because every crate's `build.rs` refuses that feature in a
/// release build and only dev-dependency edges enable it.
fn cfg_requires_test(predicate: &syn::Meta) -> bool {
    match predicate {
        syn::Meta::Path(path) => path.is_ident("test"),
        syn::Meta::NameValue(pair) => is_test_seam_feature(pair),
        syn::Meta::List(list) => cfg_list_requires_test(list),
    }
}

fn cfg_list_requires_test(list: &syn::MetaList) -> bool {
    let Ok(arms) = list.parse_args_with(
        syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
    ) else {
        return false;
    };
    if list.path.is_ident("all") {
        return arms.iter().any(cfg_requires_test);
    }
    if list.path.is_ident("any") {
        return !arms.is_empty() && arms.iter().all(cfg_requires_test);
    }
    false
}

fn is_test_seam_feature(pair: &syn::MetaNameValue) -> bool {
    pair.path.is_ident("feature")
        && matches!(
            &pair.value,
            Expr::Lit(literal) if matches!(&literal.lit, syn::Lit::Str(value) if value.value() == "test-seam")
        )
}

fn is_tokio_test(path: &syn::Path) -> bool {
    path.leading_colon.is_none()
        && path.segments.len() == 2
        && path.segments[0].ident == "tokio"
        && path.segments[1].ident == "test"
}

fn capability_parameter<'a>(signature: &'a Signature, name: &str) -> Option<&'a Type> {
    signature.inputs.iter().find_map(|argument| match argument {
        FnArg::Typed(argument) => match argument.pat.as_ref() {
            Pat::Ident(ident) if ident.ident == name => Some(argument.ty.as_ref()),
            _ => None,
        },
        FnArg::Receiver(_) => None,
    })
}

fn signature_request_builders(signature: &Signature) -> HashSet<String> {
    signature_parameters_with_type(signature, "RequestBuilder")
}

fn signature_binding_idents(signature: &Signature) -> HashSet<String> {
    signature
        .inputs
        .iter()
        .filter_map(|argument| {
            let FnArg::Typed(argument) = argument else {
                return None;
            };
            let Pat::Ident(ident) = argument.pat.as_ref() else {
                return None;
            };
            Some(ident.ident.to_string())
        })
        .collect()
}

fn signature_http_clients(signature: &Signature) -> HashSet<String> {
    signature_parameters_with_type(signature, "Client")
}

fn signature_parameters_with_type(signature: &Signature, expected: &str) -> HashSet<String> {
    signature
        .inputs
        .iter()
        .filter_map(|argument| {
            let FnArg::Typed(argument) = argument else {
                return None;
            };
            let Pat::Ident(ident) = argument.pat.as_ref() else {
                return None;
            };
            type_has_terminal_ident(&argument.ty, expected).then(|| ident.ident.to_string())
        })
        .collect()
}

fn type_has_terminal_ident(ty: &Type, expected: &str) -> bool {
    match ty {
        Type::Path(path) => path
            .path
            .segments
            .last()
            .is_some_and(|segment| segment.ident == expected),
        Type::Reference(reference) => type_has_terminal_ident(&reference.elem, expected),
        Type::Paren(paren) => type_has_terminal_ident(&paren.elem, expected),
        Type::Group(group) => type_has_terminal_ident(&group.elem, expected),
        _ => false,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct DiscoveredSink {
    path: String,
    item: String,
    kind: PrimitiveKind,
    count: usize,
    typed_delegation: bool,
}

/// The non-test source files sink discovery walks, parsed into
/// `parsed_files`, with their repo-relative paths. #934: parsed before any
/// contract is judged, so the workspace socket aliases are known to every
/// judging site.
fn parse_discovery_files(
    input: &ValidationInput,
    parsed_files: &mut HashMap<PathBuf, syn::File>,
    violations: &mut Vec<String>,
) -> Vec<(PathBuf, String)> {
    let mut rust_paths = Vec::new();
    // A crate tree that does not exist contributes no sinks (an isolated
    // fixture carries only the files under test); at least one must exist.
    let roots: Vec<&PathBuf> = input
        .source_roots
        .iter()
        .filter(|source_root| source_root.exists())
        .collect();
    let roots = if roots.is_empty() {
        input.source_roots.iter().collect()
    } else {
        roots
    };
    for source_root in roots {
        if let Err(error) = collect_rust_paths(source_root, &mut rust_paths) {
            violations.push(error);
            return Vec::new();
        }
    }
    let mut files = Vec::new();
    for path in rust_paths {
        if source_file_is_test_module(&path) {
            continue;
        }
        let relative = relative(&input.repo_root, &path);
        if relative.ends_with("model_control/validator.rs")
            || relative.ends_with("bin/rsi-model-control-validate.rs")
        {
            continue;
        }
        if !parsed_files.contains_key(&path) {
            match fs::read_to_string(&path)
                .map_err(|error| error.to_string())
                .and_then(|source| {
                    rsi_common::rust_syntax::parse_file(&source).map_err(|error| error.to_string())
                }) {
                Ok(file) => {
                    parsed_files.insert(path.clone(), file);
                }
                Err(error) => {
                    violations.push(format!("{relative}: failed to parse: {error}"));
                    continue;
                }
            }
        }
        files.push((path, relative));
    }
    files
}

fn discover_repository_sinks(
    scope: &ValidationScope<'_>,
    files: &[(PathBuf, String)],
    parsed_files: &HashMap<PathBuf, syn::File>,
    violations: &mut Vec<String>,
) -> Vec<DiscoveredSink> {
    let mut discovered = Vec::new();
    for (path, relative) in files {
        let Some(file) = parsed_files.get(path) else {
            continue;
        };
        discover_items(
            file,
            &file.items,
            relative,
            false,
            scope,
            &mut discovered,
            violations,
        );
    }
    discovered
}

/// #934: what every judging site needs beside the file it judges: the input
/// and the workspace socket alias names.
struct ValidationScope<'a> {
    input: &'a ValidationInput,
    socket_aliases: &'a HashSet<String>,
}

/// #934: the names any discovery file declares as an alias of a TCP/UDP
/// socket type, at file level or in an inline module (`pub type Stream =
/// TcpStream;`, `pub use tokio::net::TcpStream as Stream;`, an impl's
/// associated `type Stream = TcpStream;`), followed through aliases of those
/// names in any file until no new name appears. Paths are resolved per file,
/// so `net::Stream::connect(a)` in another file never reaches the socket type
/// by its path; a path whose type segment is one of these names counts as a
/// socket path instead. Matched by name, so a workspace type that shares a
/// socket alias's name also counts (fail closed).
fn workspace_socket_aliases(files: &[&syn::File]) -> HashSet<String> {
    let file_aliases: Vec<_> = files
        .iter()
        .map(|file| canonical_path_aliases(file))
        .collect();
    let mut names = HashSet::new();
    loop {
        let before = names.len();
        for (file, aliases) in files.iter().zip(&file_aliases) {
            collect_socket_alias_names(&file.items, aliases, &mut names);
        }
        if names.len() == before {
            return names;
        }
    }
}

fn collect_socket_alias_names(
    items: &[Item],
    file_aliases: &HashMap<String, Vec<String>>,
    names: &mut HashSet<String>,
) {
    for item in items {
        match item {
            Item::Type(alias) => {
                insert_socket_alias_name(&alias.ident, &alias.ty, file_aliases, names);
            }
            Item::Use(item_use) => collect_use_tree_socket_aliases(&item_use.tree, names),
            Item::Impl(item_impl) => {
                for impl_item in &item_impl.items {
                    let ImplItem::Type(alias) = impl_item else {
                        continue;
                    };
                    insert_socket_alias_name(&alias.ident, &alias.ty, file_aliases, names);
                }
            }
            Item::Mod(module) => {
                let Some((_, nested)) = &module.content else {
                    continue;
                };
                collect_socket_alias_names(nested, file_aliases, names);
            }
            // #945: a file-level macro whose tokens rename a socket
            // (`aliases! { pub use std::net::TcpStream as Conn; }`).
            Item::Macro(item_macro) => collect_token_socket_renames(
                item_macro.mac.tokens.clone(),
                &|name, found| {
                    SOCKET_TYPE_NAMES.contains(&name)
                        || found.contains(name)
                        || file_aliases
                            .get(name)
                            .is_some_and(|canonical| names_socket_type(canonical, found))
                },
                names,
            ),
            _ => {}
        }
    }
}

/// #945: the names macro tokens declare as a socket: `X as Y` (a `use`
/// rename, in a group too) whose `X` is a socket name makes `Y` one, and
/// `type Y = ..;` whose right-hand side names a socket anywhere makes `Y` one.
/// Macro tokens are unparsed, so this matches by name (fail closed: a
/// qualified path `<TcpStream as Trait>` or a generic wrapper also counts).
/// `is_socket_name` sees the names found so far, so a chain inside one macro
/// resolves left to right.
fn collect_token_socket_renames(
    tokens: proc_macro2::TokenStream,
    is_socket_name: &dyn Fn(&str, &HashSet<String>) -> bool,
    names: &mut HashSet<String>,
) {
    let tokens: Vec<proc_macro2::TokenTree> = tokens.into_iter().collect();
    for (index, token) in tokens.iter().enumerate() {
        if let proc_macro2::TokenTree::Group(group) = token {
            collect_token_socket_renames(group.stream(), is_socket_name, names);
            continue;
        }
        let Some(renamed) = token_socket_rename(&tokens, index, is_socket_name, names) else {
            continue;
        };
        names.insert(renamed);
    }
}

fn token_socket_rename(
    tokens: &[proc_macro2::TokenTree],
    index: usize,
    is_socket_name: &dyn Fn(&str, &HashSet<String>) -> bool,
    names: &HashSet<String>,
) -> Option<String> {
    let proc_macro2::TokenTree::Ident(keyword) = &tokens[index] else {
        return None;
    };
    let target = token_ident(tokens.get(index + 1))?;
    if keyword == "as" {
        let source = token_ident(index.checked_sub(1).and_then(|before| tokens.get(before)))?;
        return is_socket_name(&source, names).then_some(target);
    }
    if keyword != "type" {
        return None;
    }
    let mut right_hand_names = HashSet::new();
    let right_hand: proc_macro2::TokenStream = tokens[index + 2..]
        .iter()
        .take_while(|token| !matches!(token, proc_macro2::TokenTree::Punct(punct) if punct.as_char() == ';'))
        .cloned()
        .collect();
    collect_token_idents(right_hand, &mut right_hand_names);
    right_hand_names
        .iter()
        .any(|name| is_socket_name(name, names))
        .then_some(target)
}

fn token_ident(token: Option<&proc_macro2::TokenTree>) -> Option<String> {
    let Some(proc_macro2::TokenTree::Ident(ident)) = token else {
        return None;
    };
    Some(ident_name(ident))
}

fn insert_socket_alias_name(
    ident: &syn::Ident,
    ty: &Type,
    file_aliases: &HashMap<String, Vec<String>>,
    names: &mut HashSet<String>,
) {
    let Some(target) = resolved_type_path_segments(ty, file_aliases) else {
        return;
    };
    if names_socket_type(&target, names) {
        names.insert(ident.to_string());
    }
}

fn collect_use_tree_socket_aliases(tree: &UseTree, names: &mut HashSet<String>) {
    match tree {
        UseTree::Path(path) => collect_use_tree_socket_aliases(&path.tree, names),
        UseTree::Group(group) => {
            for tree in &group.items {
                collect_use_tree_socket_aliases(tree, names);
            }
        }
        UseTree::Rename(rename) => {
            let target = rename.ident.to_string();
            if SOCKET_TYPE_NAMES.contains(&target.as_str()) || names.contains(&target) {
                names.insert(rename.rename.to_string());
            }
        }
        UseTree::Name(_) | UseTree::Glob(_) => {}
    }
}

/// #934: whether resolved type path segments name a TCP/UDP socket type,
/// directly or through a workspace socket alias name.
fn names_socket_type(segments: &[String], socket_aliases: &HashSet<String>) -> bool {
    is_socket_type_path(segments)
        || segments
            .last()
            .is_some_and(|last| socket_aliases.contains(last))
}

fn source_file_is_test_module(path: &Path) -> bool {
    let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
        return false;
    };
    if stem != "tests" {
        // Descendants inherit the declaring module's cfg(test), even when
        // their own file contains unannotated helpers that launch processes.
        // Prove the declaration; a directory named tests alone is not enough.
        return path
            .parent()
            .into_iter()
            .flat_map(Path::ancestors)
            .filter(|ancestor| ancestor.file_name().is_some_and(|name| name == "tests"))
            .any(|ancestor| source_file_is_test_module(&ancestor.with_extension("rs")));
    }
    let Some(parent) = path.parent() else {
        return false;
    };
    // A module directory is declared either by `<dir>/mod.rs` or by the sibling
    // `<dir>.rs` (the non-`mod.rs` layout, e.g. `agent_scratch_reclaim.rs` +
    // `agent_scratch_reclaim/tests.rs`).
    let declaring_files = [parent.join("mod.rs"), parent.with_extension("rs")];
    declaring_files.into_iter().any(|module_path| {
        let Ok(source) = fs::read_to_string(module_path) else {
            return false;
        };
        let Ok(module_file) = syn::parse_file(&source) else {
            return false;
        };
        module_file.items.iter().any(|item| {
            matches!(item, Item::Mod(module) if module.ident == stem && has_cfg_test(&module.attrs))
        })
    })
}

fn discover_items(
    file: &syn::File,
    items: &[Item],
    path: &str,
    inherited_test: bool,
    scope: &ValidationScope<'_>,
    discovered: &mut Vec<DiscoveredSink>,
    violations: &mut Vec<String>,
) {
    for item in items {
        let item_test = inherited_test || item_is_test(item);
        match item {
            Item::Fn(function) if !item_test => {
                discover_block(
                    file,
                    path,
                    &function.sig.ident.to_string(),
                    &function.sig,
                    &function.block,
                    scope,
                    discovered,
                    violations,
                );
            }
            Item::Impl(item_impl) if !item_test => {
                let type_name = match item_impl.self_ty.as_ref() {
                    Type::Path(path) => path
                        .path
                        .segments
                        .last()
                        .map(|segment| segment.ident.to_string()),
                    _ => None,
                };
                if let Some(type_name) = type_name {
                    for impl_item in &item_impl.items {
                        if let ImplItem::Fn(method) = impl_item
                            && !has_cfg_test(&method.attrs)
                        {
                            discover_block(
                                file,
                                path,
                                &format!("{type_name}::{}", method.sig.ident),
                                &method.sig,
                                &method.block,
                                scope,
                                discovered,
                                violations,
                            );
                        }
                    }
                }
            }
            Item::Mod(module) => {
                if let Some((_, nested)) = &module.content {
                    discover_items(file, nested, path, item_test, scope, discovered, violations);
                }
            }
            _ => {}
        }
    }
}

fn discover_block(
    file: &syn::File,
    path: &str,
    item: &str,
    signature: &Signature,
    block: &Block,
    scope: &ValidationScope<'_>,
    discovered: &mut Vec<DiscoveredSink>,
    violations: &mut Vec<String>,
) {
    let input = scope.input;
    let known_capabilities = signature
        .inputs
        .iter()
        .filter_map(|argument| {
            let FnArg::Typed(argument) = argument else {
                return None;
            };
            let Pat::Ident(ident) = argument.pat.as_ref() else {
                return None;
            };
            canonical_capability_type(file, &argument.ty, "ModelExecutionCapability")
                .then(|| ident.ident.to_string())
        })
        .collect();
    let mut facts = ItemFacts::new("", None, known_capabilities, canonical_path_aliases(file));
    facts.socket_aliases = Some(scope.socket_aliases);
    facts
        .post_builders
        .extend(signature_request_builders(signature));
    facts.http_clients.extend(signature_http_clients(signature));
    facts.bind_socket_params(signature);
    facts.visit_block(block);
    let allowed_loopback_send_macro = input.exclusions.iter().any(|contract| {
        contract.path == path
            && contract.item == item
            && contract.allowed_operation == AllowedExclusionOperation::LoopbackModelPost
            && facts.loopback_bound_posts == contract.occurrences
            && facts.bound_post_raw_send == contract.occurrences
    });
    if facts.macro_sink && !allowed_loopback_send_macro {
        violations.push(format!(
            "{path}:{item}: macro-wrapped model sink is not allowed"
        ));
    }
    for (kind, count) in [
        (PrimitiveKind::HttpPost, facts.post),
        (
            PrimitiveKind::CliSpawn,
            unsealed_cli_spawns(path, item, facts.spawn),
        ),
        (PrimitiveKind::ProviderChat, facts.provider_chat),
        (PrimitiveKind::AppServerModelRequest, facts.appserver_calls),
        (PrimitiveKind::NetworkConnect, facts.network_connect),
        (
            PrimitiveKind::RawHttpSend,
            usize::from(
                facts.raw_http_send + facts.raw_http_execute > 0
                    && facts.post == 0
                    && facts.get == 0
                    && !(path.ends_with("model_control/mod.rs")
                        && item == "AdmittedHttpRequest::send"),
            ),
        ),
    ] {
        if count > 0 {
            discovered.push(DiscoveredSink {
                path: path.to_string(),
                item: item.to_string(),
                kind,
                count,
                typed_delegation: kind == PrimitiveKind::ProviderChat
                    && facts.provider_chat == facts.typed_provider_chat,
            });
        }
    }
}

/// #936: the admitted CLI seam. `AdmittedCliCommand::spawn` holds the one
/// `.spawn()` of the command `bind_command` wraps after it consumed the
/// capability; every caller is judged as a `bind_command(..).spawn()`
/// boundary, as `AdmittedHttpRequest::send` is the sealed raw HTTP send. Only
/// a single spawn there is sealed: a second one is discovered as usual.
const ADMITTED_CLI_SEAM: (&str, &str) = (
    "crates/rsid-store/src/model_control/mod.rs",
    "AdmittedCliCommand::spawn",
);

fn unsealed_cli_spawns(path: &str, item: &str, spawns: usize) -> usize {
    if (path, item) == ADMITTED_CLI_SEAM && spawns == 1 {
        return 0;
    }
    spawns
}

fn validate_closed_join(
    input: &ValidationInput,
    discovered: &[DiscoveredSink],
    violations: &mut Vec<String>,
) {
    for sink in discovered {
        let boundary_matches = input
            .boundaries
            .iter()
            .filter(|contract| {
                contract.path == sink.path
                    && contract.item == sink.item
                    && contract.primitive_kind == sink.kind
            })
            .count();
        let exclusion_matches = input
            .exclusions
            .iter()
            .filter(|contract| {
                contract.path == sink.path
                    && contract.item == sink.item
                    && exclusion_covers(contract.allowed_operation, sink.kind)
            })
            .count();
        let compiler_closed_delegation = sink.kind == PrimitiveKind::ProviderChat
            && sink.typed_delegation
            && boundary_matches + exclusion_matches == 0;
        if boundary_matches + exclusion_matches != 1 && !compiler_closed_delegation {
            let matches = boundary_matches + exclusion_matches;
            let (hint, table_hint) = unmatched_sink_hints(sink.kind, matches);
            violations.push(format!(
                "{}:{}: {:?} sink joins {} contracts, expected exactly one \
                 ({hint}; {table_hint}see \"Model-control registry\" in \
                 crates/rsid-store/AGENTS.md)",
                sink.path, sink.item, sink.kind, matches
            ));
        }
    }

    for contract in &input.boundaries {
        if matches!(
            contract.primitive_kind,
            PrimitiveKind::HttpPost
                | PrimitiveKind::CliSpawn
                | PrimitiveKind::ProviderChat
                | PrimitiveKind::AppServerModelRequest
        ) && !discovered.iter().any(|sink| {
            sink.path == contract.path
                && sink.item == contract.item
                && sink.kind == contract.primitive_kind
        }) {
            violations.push(format!(
                "{}:{}: registered {:?} boundary was not discovered",
                contract.path, contract.item, contract.primitive_kind
            ));
        }
    }
}

/// The registration hint for a sink that joins `matches` contracts instead of exactly one,
/// and the generated-table hint that goes with it. Each primitive kind names the registry
/// edit that can actually cover it (`exclusion_covers` and the boundary checks above).
fn unmatched_sink_hints(kind: PrimitiveKind, matches: usize) -> (&'static str, &'static str) {
    const EXCLUSION_TABLE: &str = "regenerate the exclusion table in \
        docs/reference/model-invocation-registry.md with \
        `cargo run -p rsid --bin rsi-model-control-validate -- --print-exclusions`; ";
    if matches > 1 {
        return (
            "remove the duplicate rows so exactly one EXECUTION_BOUNDARIES or NON_INVOCATIONS \
             row names this path and item \
             in crates/rsid-config/src/model_control/registry.rs",
            "",
        );
    }
    match kind {
        PrimitiveKind::CliSpawn => (
            "a new utility CliSpawn needs a NON_INVOCATIONS row with \
             AllowedExclusionOperation::UtilityCliSpawn (a model CLI launch needs an \
             EXECUTION_BOUNDARIES row instead) \
             in crates/rsid-config/src/model_control/registry.rs",
            EXCLUSION_TABLE,
        ),
        PrimitiveKind::HttpPost => (
            "a new non-model HttpPost needs a NON_INVOCATIONS row with \
             AllowedExclusionOperation::NonModelHttpPost \
             in crates/rsid-config/src/model_control/registry.rs \
             (a POST to a URL that is not a source literal goes through \
             EgressFetcher::open instead and needs no new row)",
            EXCLUSION_TABLE,
        ),
        PrimitiveKind::ProviderChat => (
            "a provider chat/stream_chat call must pass the `execution` capability bound \
             from an admitted request's `into_parts()`, or needs an EXECUTION_BOUNDARIES row \
             with PrimitiveKind::ProviderChat \
             in crates/rsid-config/src/model_control/registry.rs",
            "",
        ),
        PrimitiveKind::AppServerModelRequest => (
            "a send_codex_app_server call belongs in the registered \
             send_admitted_app_server_request boundary, or needs an EXECUTION_BOUNDARIES row \
             with PrimitiveKind::AppServerModelRequest \
             in crates/rsid-config/src/model_control/registry.rs",
            "",
        ),
        PrimitiveKind::NetworkConnect => (
            "a new network socket connect needs a NON_INVOCATIONS row with \
             AllowedExclusionOperation::NetworkProbe (one source-bound availability probe; \
             the proof_ident names its address literal or loopback constant) \
             in crates/rsid-config/src/model_control/registry.rs",
            EXCLUSION_TABLE,
        ),
        PrimitiveKind::RawHttpSend => (
            "a detached request .send()/.execute() cannot be registered: build it with \
             .post(...) or .get(...) in the same item, or send a model request through \
             AdmittedHttpRequest::send",
            "",
        ),
        PrimitiveKind::Unknown => (
            "register the appropriate model execution boundary in \
             crates/rsid-config/src/model_control/registry.rs",
            "",
        ),
    }
}

fn exclusion_covers(operation: AllowedExclusionOperation, kind: PrimitiveKind) -> bool {
    matches!(
        (operation, kind),
        (
            AllowedExclusionOperation::TransportSpawn,
            PrimitiveKind::CliSpawn
        ) | (
            AllowedExclusionOperation::UtilityCliSpawn,
            PrimitiveKind::CliSpawn
        ) | (
            AllowedExclusionOperation::LoopbackModelPost,
            PrimitiveKind::HttpPost
        ) | (
            AllowedExclusionOperation::NonModelHttpPost,
            PrimitiveKind::HttpPost
        ) | (
            AllowedExclusionOperation::EgressVettedHttpPost,
            PrimitiveKind::HttpPost
        ) | (
            AllowedExclusionOperation::CredentialHttpProbe,
            PrimitiveKind::HttpPost
        ) | (
            AllowedExclusionOperation::BedrockSetupHttpProbe,
            PrimitiveKind::HttpPost
        ) | (
            AllowedExclusionOperation::NetworkProbe,
            PrimitiveKind::NetworkConnect
        )
    )
}

fn collect_rust_paths(root: &Path, paths: &mut Vec<PathBuf>) -> Result<(), String> {
    for entry in
        fs::read_dir(root).map_err(|error| format!("failed to read {}: {error}", root.display()))?
    {
        let entry = entry.map_err(|error| format!("failed to read directory entry: {error}"))?;
        let path = entry.path();
        if path.is_dir() {
            collect_rust_paths(&path, paths)?;
        } else if path.extension().and_then(|extension| extension.to_str()) == Some("rs") {
            paths.push(path);
        }
    }
    Ok(())
}

struct ItemFacts<'a> {
    capability_ident: &'a str,
    expected_route: Option<registry::RuntimeExecutionRoute>,
    known_capability_idents: HashSet<String>,
    canonical_path_aliases: HashMap<String, Vec<String>>,
    post_builders: HashSet<String>,
    get_builders: HashSet<String>,
    process_commands: HashSet<String>,
    http_clients: HashSet<String>,
    transport_commands: HashSet<String>,
    value_proofs: HashMap<String, HashSet<String>>,
    appserver_payloads: HashSet<String>,
    local_bindings: HashSet<String>,
    assigned_bindings: HashSet<String>,
    capability_uses: usize,
    capability_invocation_id_reads: usize,
    shadowed: bool,
    assigned: bool,
    builder_flow_invalid: bool,
    post: usize,
    get: usize,
    spawn: usize,
    provider_chat: usize,
    send_codex_app_server: usize,
    appserver_calls: usize,
    bind_http_send: usize,
    bind_command_spawn: usize,
    provider_chat_argument: usize,
    typed_provider_chat: usize,
    raw_http_send: usize,
    raw_http_execute: usize,
    bound_post_raw_send: usize,
    bound_get_raw_send: usize,
    transport_spawn: usize,
    spawn_command_proofs: Vec<HashSet<String>>,
    ollama_url_calls: usize,
    loopback_bound_posts: usize,
    post_operation_proofs: Vec<HashSet<String>>,
    post_operation_idents: Vec<Option<String>>,
    get_operation_proofs: Vec<HashSet<String>>,
    operation_proofs: HashSet<String>,
    /// Bindings holding a TCP/UDP socket (a socket-typed parameter, or a local
    /// bound from a socket constructor or another socket binding).
    socket_bindings: HashSet<String>,
    /// #929: bindings proven to hold a Unix-domain socket (a typed parameter,
    /// or a local bound from a Unix socket constructor), whose `.connect(..)`
    /// is local IPC. Any later binding or assignment of the name drops it.
    unix_socket_bindings: HashSet<String>,
    network_connect: usize,
    /// #934: the workspace socket alias names (`workspace_socket_aliases`);
    /// `None` at the proof classifiers, which resolve paths per file (a
    /// cross-file connect there is caught by discovery of the same item).
    socket_aliases: Option<&'a HashSet<String>>,
    /// #945: names this item's macro tokens declare as a socket
    /// (`collect_token_socket_renames`), for the rest of the item.
    ///
    /// #6430 boundary (fail closed by design): a name is matched bare, as
    /// the last type segment of any later path in the item, resolved or as
    /// written, and it stays in effect for the rest of the item beyond the
    /// macro's own block. So an unrelated `module_prefix::Conn::connect`
    /// beside a macro rename of `Conn` counts as a connect (an over-count,
    /// never a missed connect). Narrowing to a bare one-segment path is not
    /// sound: a rename a macro declares inside an item-local `mod inner` is
    /// reached as `inner::Conn`, and keying by resolved leading segments
    /// would need the item's module scopes, which the visitor does not
    /// model. Pinned by the `_6430` fixtures.
    macro_socket_aliases: HashSet<String>,
    macro_sink: bool,
    model_endpoint: bool,
    model_executable: bool,
}

impl<'a> ItemFacts<'a> {
    fn new(
        capability_ident: &'a str,
        expected_route: Option<registry::RuntimeExecutionRoute>,
        known_capability_idents: HashSet<String>,
        canonical_path_aliases: HashMap<String, Vec<String>>,
    ) -> Self {
        Self {
            capability_ident,
            expected_route,
            known_capability_idents,
            canonical_path_aliases,
            post_builders: HashSet::new(),
            get_builders: HashSet::new(),
            process_commands: HashSet::new(),
            http_clients: HashSet::new(),
            transport_commands: HashSet::new(),
            value_proofs: HashMap::new(),
            appserver_payloads: HashSet::new(),
            local_bindings: HashSet::new(),
            assigned_bindings: HashSet::new(),
            capability_uses: 0,
            capability_invocation_id_reads: 0,
            shadowed: false,
            assigned: false,
            builder_flow_invalid: false,
            post: 0,
            get: 0,
            spawn: 0,
            provider_chat: 0,
            send_codex_app_server: 0,
            appserver_calls: 0,
            bind_http_send: 0,
            bind_command_spawn: 0,
            provider_chat_argument: 0,
            typed_provider_chat: 0,
            raw_http_send: 0,
            raw_http_execute: 0,
            bound_post_raw_send: 0,
            bound_get_raw_send: 0,
            transport_spawn: 0,
            spawn_command_proofs: Vec::new(),
            ollama_url_calls: 0,
            loopback_bound_posts: 0,
            post_operation_proofs: Vec::new(),
            post_operation_idents: Vec::new(),
            get_operation_proofs: Vec::new(),
            operation_proofs: HashSet::new(),
            socket_bindings: HashSet::new(),
            unix_socket_bindings: HashSet::new(),
            network_connect: 0,
            socket_aliases: None,
            macro_socket_aliases: HashSet::new(),
            macro_sink: false,
            model_endpoint: false,
            model_executable: false,
        }
    }

    fn primitive_count(&self, kind: PrimitiveKind) -> usize {
        match kind {
            PrimitiveKind::CliSpawn => self.spawn,
            PrimitiveKind::HttpPost => self.post,
            PrimitiveKind::RawHttpSend => self.raw_http_send + self.raw_http_execute,
            PrimitiveKind::ProviderChat => self.provider_chat,
            PrimitiveKind::AppServerModelRequest => self.appserver_calls,
            PrimitiveKind::NetworkConnect => self.network_connect,
            PrimitiveKind::Unknown => 0,
        }
    }

    /// #934: whether resolved type path segments name a TCP/UDP socket type,
    /// through this file's paths or a workspace socket alias name.
    fn is_socket_type(&self, segments: &[String]) -> bool {
        // #945: a socket name an earlier macro of this item declared
        // (matched by name; see `macro_socket_aliases` for the boundary).
        if self.written_macro_socket(segments) {
            return true;
        }
        let Some(aliases) = self.socket_aliases else {
            return is_socket_type_path(segments);
        };
        names_socket_type(segments, aliases)
    }

    /// #945/#6430: whether a type path's last segment is a socket rename this
    /// item's macros declared. Callers also apply it to the path as written:
    /// a macro-local rename shadows a file import of the same name inside
    /// the item, but alias resolution replaces the written head with that
    /// import's path.
    fn written_macro_socket(&self, type_segments: &[String]) -> bool {
        type_segments
            .last()
            .is_some_and(|last| self.macro_socket_aliases.contains(last))
    }

    /// #922: a socket connect fn path (`<socket type>::connect`); #934: the
    /// type segment may be a workspace socket alias name.
    fn is_socket_connect(&self, segments: &[String]) -> bool {
        let Some((method, ty)) = segments.split_last() else {
            return false;
        };
        SOCKET_CONNECT_METHODS.contains(&method.as_str()) && self.is_socket_type(ty)
    }

    /// #922: a parameter typed as a TCP/UDP socket is a socket binding; #929:
    /// one typed as a std or tokio Unix-domain socket is a Unix socket binding.
    fn bind_socket_params(&mut self, signature: &Signature) {
        for argument in &signature.inputs {
            let FnArg::Typed(argument) = argument else {
                continue;
            };
            let Pat::Ident(ident) = argument.pat.as_ref() else {
                continue;
            };
            let Some(segments) =
                resolved_type_path_segments(&argument.ty, &self.canonical_path_aliases)
            else {
                continue;
            };
            let written_socket = resolved_type_path_segments(&argument.ty, &HashMap::new())
                .is_some_and(|written| self.written_macro_socket(&written));
            if self.is_socket_type(&segments) || written_socket {
                self.socket_bindings.insert(ident.ident.to_string());
            }
            if is_unix_socket_type_path(&segments) {
                self.unix_socket_bindings.insert(ident.ident.to_string());
            }
        }
    }

    /// #922: whether `expression` yields a socket: a call of an associated fn
    /// of a socket type, or a socket binding, seen through `?`, `.await`,
    /// parentheses, references and any method chain (fail closed: a chain off
    /// a socket counts as the socket).
    fn expression_is_socket(&self, expression: &Expr) -> bool {
        match expression {
            Expr::Call(call) => {
                let Expr::Path(path) = call.func.as_ref() else {
                    return false;
                };
                let type_part =
                    |segments: Vec<String>| segments.split_last().map(|(_, ty)| ty.to_vec());
                let resolved = resolved_expr_path_segments(path, &self.canonical_path_aliases)
                    .and_then(type_part)
                    .is_some_and(|ty| self.is_socket_type(&ty));
                resolved
                    || written_expr_path_segments(path)
                        .and_then(type_part)
                        .is_some_and(|ty| self.written_macro_socket(&ty))
            }
            Expr::Path(_) => expression_ident(expression)
                .is_some_and(|ident| self.socket_bindings.contains(&ident)),
            Expr::MethodCall(call) => self.expression_is_socket(&call.receiver),
            Expr::Await(awaited) => self.expression_is_socket(&awaited.base),
            Expr::Try(tried) => self.expression_is_socket(&tried.expr),
            Expr::Paren(paren) => self.expression_is_socket(&paren.expr),
            Expr::Group(group) => self.expression_is_socket(&group.expr),
            Expr::Reference(reference) => self.expression_is_socket(&reference.expr),
            _ => false,
        }
    }

    /// #929: whether `expression` is proven to yield a Unix-domain socket,
    /// the allowlist a `.connect(..)` needs to stay uncounted, so it is
    /// strict: a std/tokio Unix socket constructor reached by its full
    /// canonical path, or a Unix socket binding no TCP/UDP flow also reached,
    /// seen through `?`, `.await`, `unwrap`/`expect`, parentheses and
    /// references only. Any other method chain proves nothing.
    fn expression_is_unix_socket(&self, expression: &Expr) -> bool {
        match expression {
            Expr::Call(call) => {
                let Expr::Path(path) = call.func.as_ref() else {
                    return false;
                };
                resolved_expr_path_segments(path, &self.canonical_path_aliases)
                    .is_some_and(|segments| is_unix_socket_constructor_path(&segments))
            }
            Expr::Path(_) => expression_ident(expression).is_some_and(|ident| {
                self.unix_socket_bindings.contains(&ident) && !self.socket_bindings.contains(&ident)
            }),
            Expr::MethodCall(call) if call.method == "unwrap" || call.method == "expect" => {
                self.expression_is_unix_socket(&call.receiver)
            }
            Expr::Await(awaited) => self.expression_is_unix_socket(&awaited.base),
            Expr::Try(tried) => self.expression_is_unix_socket(&tried.expr),
            Expr::Paren(paren) => self.expression_is_unix_socket(&paren.expr),
            Expr::Group(group) => self.expression_is_unix_socket(&group.expr),
            Expr::Reference(reference) => self.expression_is_unix_socket(&reference.expr),
            _ => false,
        }
    }

    /// #935: whether `expression` is a std/tokio Unix socket `pair()` call
    /// reached by its full canonical path, seen through `?`, `.await`,
    /// `unwrap`/`expect`, parentheses and groups only (as strict as
    /// `expression_is_unix_socket`).
    fn expression_is_unix_socket_pair(&self, expression: &Expr) -> bool {
        match expression {
            Expr::Call(call) => {
                let Expr::Path(path) = call.func.as_ref() else {
                    return false;
                };
                resolved_expr_path_segments(path, &self.canonical_path_aliases)
                    .is_some_and(|segments| is_unix_socket_pair_path(&segments))
            }
            Expr::MethodCall(call) if call.method == "unwrap" || call.method == "expect" => {
                self.expression_is_unix_socket_pair(&call.receiver)
            }
            Expr::Await(awaited) => self.expression_is_unix_socket_pair(&awaited.base),
            Expr::Try(tried) => self.expression_is_unix_socket_pair(&tried.expr),
            Expr::Paren(paren) => self.expression_is_unix_socket_pair(&paren.expr),
            Expr::Group(group) => self.expression_is_unix_socket_pair(&group.expr),
            _ => false,
        }
    }

    /// #929: the name a `let` proves holds a Unix socket; #935: or the names
    /// a tuple pattern destructures a Unix socket `pair()` into.
    fn local_unix_bindings(&self, node: &Local) -> Vec<String> {
        let Some(init) = &node.init else {
            return Vec::new();
        };
        if let Pat::Ident(ident) = &node.pat {
            return self
                .expression_is_unix_socket(&init.expr)
                .then(|| vec![ident.ident.to_string()])
                .unwrap_or_default();
        }
        if !self.expression_is_unix_socket_pair(&init.expr) {
            return Vec::new();
        }
        tuple_pattern_idents(&node.pat)
    }

    /// #929: a `.connect(..)` method call counts on any receiver not proven a
    /// Unix-domain socket (a field, a struct literal, a helper's return value,
    /// a channel endpoint: fail closed). A `.connect_timeout(..)` counts on a
    /// proven socket, or with an address and a timeout (socket2's shape) on
    /// any receiver not proven Unix; a one-argument `connect_timeout` on an
    /// unproven receiver is an HTTP client builder option.
    fn method_call_connects(&self, node: &syn::ExprMethodCall) -> bool {
        if node.method == "connect" {
            return !self.expression_is_unix_socket(&node.receiver);
        }
        if node.method != "connect_timeout" {
            return false;
        }
        if self.expression_is_socket(&node.receiver) {
            return true;
        }
        node.args.len() >= 2 && !self.expression_is_unix_socket(&node.receiver)
    }

    /// #922: socket connects spelled inside macro tokens, which syn leaves
    /// unparsed. Counts `<socket type or alias>::connect(`/`connect_timeout(`,
    /// a raw-fd connect, every `.connect(` method call (#929: no receiver is
    /// proven inside tokens, so a Unix socket connected there counts too) and
    /// `<socket binding>.connect_timeout(`; a socket type named next to any
    /// other `connect` (a fn value, a constructor chain) counts once (fail
    /// closed).
    fn macro_socket_connects(&self, compact: &str) -> usize {
        let mut names: Vec<&str> = SOCKET_TYPE_NAMES.to_vec();
        names.extend(
            self.canonical_path_aliases
                .iter()
                .filter(|(_, canonical)| self.is_socket_type(canonical))
                .map(|(local, _)| local.as_str()),
        );
        // #934: a socket alias declared in another file, spelled by its name.
        names.extend(
            self.socket_aliases
                .into_iter()
                .flatten()
                .map(String::as_str),
        );
        // #945: a socket rename spelled in this item's macro tokens.
        names.extend(self.macro_socket_aliases.iter().map(String::as_str));
        let mut count = compact.matches(".connect(").count();
        for method in SOCKET_CONNECT_METHODS {
            for name in &names {
                count += count_token_occurrences(compact, &format!("{name}::{method}("));
            }
        }
        for spelling in RAW_FD_CONNECT_SPELLINGS {
            count += count_token_occurrences(compact, spelling);
        }
        for binding in &self.socket_bindings {
            count += count_token_occurrences(compact, &format!("{binding}.connect_timeout("));
        }
        if count > 0 || !compact.contains("connect") {
            return count;
        }
        usize::from(
            names
                .iter()
                .any(|name| count_token_occurrences(compact, name) > 0),
        )
    }

    fn record_macro_tokens(&mut self, tokens: String) {
        self.operation_proofs.insert(tokens.clone());
        let compact: String = tokens
            .chars()
            .filter(|character| !character.is_whitespace())
            .collect();
        let post = compact.contains(".post(")
            || compact.contains(".request(Method::POST")
            || compact.contains("Request::new(Method::POST")
            || compact.contains("Client::post(");
        let provider = compact.contains(".chat(") || compact.contains(".stream_chat(");
        let typed_provider =
            provider && macro_provider_calls_are_typed(&compact, &self.known_capability_idents);
        let execute = [
            "client.execute(",
            "http.execute(",
            "Client::execute(",
            "Client::new().execute(",
        ]
        .iter()
        .any(|needle| compact.contains(needle))
            || self
                .http_clients
                .iter()
                .any(|client| compact.contains(&format!("{client}.execute(")));
        let request_send = self
            .post_builders
            .iter()
            .chain(&self.get_builders)
            .any(|builder| compact.contains(&format!("{builder}.send(")));
        let appserver_send = compact.contains(".send(")
            && (compact.contains("thread/start")
                || compact.contains("turn/start")
                || self
                    .appserver_payloads
                    .iter()
                    .any(|payload| compact.contains(payload)));
        let associated_send =
            compact.contains("RequestBuilder::send(") || compact.contains("Sender::send(");
        // #1655: treat macro-wrapped Command::{spawn,output,status} UFCS calls as macro sinks too.
        let associated_spawn = compact.contains("Command::spawn(")
            || compact.contains("Command::output(")
            || compact.contains("Command::status(");
        if post
            || (provider && !typed_provider)
            || execute
            || request_send
            || appserver_send
            || associated_send
            || associated_spawn
            // #936: a zero-argument `.spawn()` in macro tokens is a process
            // launch on any receiver (fail closed), as outside macros.
            || compact.contains(".spawn()")
            || (compact.contains(".spawn(")
                && (compact.contains("Command")
                    || compact.contains("bind_command")
                    || self
                        .process_commands
                        .iter()
                        .any(|command| compact.contains(command))))
            || compact.contains("send_codex_app_server")
        {
            self.macro_sink = true;
        }
        if request_send {
            self.raw_http_send = self.raw_http_send.max(1);
            self.bound_post_raw_send = self.bound_post_raw_send.max(1);
        }
    }
}

impl ItemFacts<'_> {
    fn apply_item_use(&mut self, node: &syn::ItemUse) {
        let mut local = HashMap::new();
        collect_use_tree_aliases(&node.tree, &mut Vec::new(), &mut local, &mut HashSet::new());
        self.canonical_path_aliases.extend(local);
    }

    /// #945: a socket rename (`use X as Y`, `type Y = X`) spelled inside a
    /// macro's tokens makes `Y` a socket name for the rest of the item, in
    /// that macro, in later macros and in parsed paths.
    fn apply_macro_socket_renames(&mut self, tokens: proc_macro2::TokenStream) {
        let mut found = self.macro_socket_aliases.clone();
        collect_token_socket_renames(
            tokens,
            &|name, found| {
                found.contains(name)
                    || self.is_socket_type(&[name.to_string()])
                    || self
                        .canonical_path_aliases
                        .get(name)
                        .is_some_and(|canonical| self.is_socket_type(canonical))
            },
            &mut found,
        );
        self.macro_socket_aliases = found;
    }

    fn apply_item_type(&mut self, node: &syn::ItemType) {
        if let Some(canonical) = resolved_type_path_segments(&node.ty, &self.canonical_path_aliases)
        {
            self.canonical_path_aliases
                .insert(node.ident.to_string(), canonical);
        }
    }

    fn visit_local_bindings(&mut self, node: &Local) {
        if let Some(init) = &node.init {
            if let Pat::Ident(ident) = &node.pat {
                let name = ident.ident.to_string();
                self.local_bindings.insert(name.clone());
                let aliases_builder = self
                    .post_builders
                    .iter()
                    .chain(&self.get_builders)
                    .any(|builder| expression_is_receiver_flow_from(&init.expr, builder));
                let was_builder =
                    self.post_builders.remove(&name) || self.get_builders.remove(&name);
                if was_builder || aliases_builder {
                    self.builder_flow_invalid = true;
                }
                if expression_is_post_builder(
                    &init.expr,
                    &self.post_builders,
                    &self.canonical_path_aliases,
                ) {
                    self.post_builders.insert(name.clone());
                }
                if expression_is_get_builder(&init.expr, &self.get_builders, &self.http_clients) {
                    self.get_builders.insert(name.clone());
                }
                if expression_constructs_process(&init.expr) {
                    self.process_commands.insert(name.clone());
                }
                if expression_constructs_http_client(&init.expr) {
                    self.http_clients.insert(name.clone());
                }
                if self.expression_is_socket(&init.expr) {
                    self.socket_bindings.insert(name.clone());
                }
                let proofs = expression_operation_proofs(&init.expr, &self.value_proofs);
                if expression_is_appserver_payload(&proofs)
                    && expression_serializes_payload(&init.expr)
                {
                    self.appserver_payloads.insert(name.clone());
                }
                self.value_proofs.insert(name, proofs);
            }
            if expression_ends_with_method(&init.expr, "into_parts") {
                collect_execution_bindings(&node.pat, &mut self.known_capability_idents);
            }
        }
    }
}

impl<'ast> Visit<'ast> for ItemFacts<'_> {
    /// #929: a block's items are visible throughout it, so its `use` and
    /// `type` aliases apply before its first statement. A Unix socket
    /// binding made inside the block ends with it; one dropped inside (by a
    /// shadowing binding or an assignment) stays dropped (fail closed).
    fn visit_block(&mut self, node: &'ast Block) {
        for statement in &node.stmts {
            match statement {
                syn::Stmt::Item(Item::Use(item_use)) => self.apply_item_use(item_use),
                syn::Stmt::Item(Item::Type(item_type)) => self.apply_item_type(item_type),
                // #945: a statement or item macro's renames apply before the
                // block's first statement too, like its `use` items.
                syn::Stmt::Item(Item::Macro(item_macro)) => {
                    self.apply_macro_socket_renames(item_macro.mac.tokens.clone());
                }
                syn::Stmt::Macro(statement) => {
                    self.apply_macro_socket_renames(statement.mac.tokens.clone());
                }
                _ => {}
            }
        }
        let outer_unix_bindings = self.unix_socket_bindings.clone();
        visit::visit_block(self, node);
        self.unix_socket_bindings
            .retain(|name| outer_unix_bindings.contains(name));
    }

    fn visit_local(&mut self, node: &'ast Local) {
        // #929: decided before the pattern's own binding drops the name.
        let unix_bindings = self.local_unix_bindings(node);
        self.visit_local_bindings(node);
        visit::visit_local(self, node);
        self.unix_socket_bindings.extend(unix_bindings);
    }

    fn visit_expr_path(&mut self, node: &'ast ExprPath) {
        if path_is_ident(node, self.capability_ident) {
            self.capability_uses += 1;
        }
        if let Some(segment) = node.path.segments.last() {
            self.operation_proofs.insert(segment.ident.to_string());
        }
        // #922: a socket connect fn counts wherever its path appears, called
        // (`TcpStream::connect(a)`) or passed as a value (`.map(TcpStream::connect)`),
        // through any `use .. as` or type alias; #929: so does a raw-fd
        // connect through libc, nix or rustix; #934: so does one through a
        // socket alias declared in another file (`net::Stream::connect(a)`).
        let resolved_connect = resolved_expr_path_segments(node, &self.canonical_path_aliases)
            .is_some_and(|segments| {
                self.is_socket_connect(&segments) || is_raw_fd_connect_path(&segments)
            });
        // #6430: or one whose written type segment is a macro-local rename.
        let written_connect = written_expr_path_segments(node).is_some_and(|segments| {
            segments.split_last().is_some_and(|(method, ty)| {
                SOCKET_CONNECT_METHODS.contains(&method.as_str()) && self.written_macro_socket(ty)
            })
        });
        if resolved_connect || written_connect {
            self.network_connect += 1;
        }
        visit::visit_expr_path(self, node);
    }

    /// #922: a `use` inside the item body aliases a path for the rest of it.
    fn visit_item_use(&mut self, node: &'ast syn::ItemUse) {
        self.apply_item_use(node);
        visit::visit_item_use(self, node);
    }

    /// #922: a `type` alias inside the item body, like a file-level one.
    fn visit_item_type(&mut self, node: &'ast syn::ItemType) {
        self.apply_item_type(node);
        visit::visit_item_type(self, node);
    }

    fn visit_pat_ident(&mut self, node: &'ast PatIdent) {
        self.local_bindings.insert(node.ident.to_string());
        // #929: any new binding of the name (a closure or match pattern, a
        // later `let`) no longer proves a Unix socket.
        self.unix_socket_bindings.remove(&node.ident.to_string());
        if !self.capability_ident.is_empty() && node.ident == self.capability_ident {
            self.shadowed = true;
        }
        visit::visit_pat_ident(self, node);
    }

    fn visit_expr_assign(&mut self, node: &'ast ExprAssign) {
        if expr_is_ident(&node.left, self.capability_ident) {
            self.assigned = true;
        }
        if let Some(name) = expression_ident(&node.left) {
            self.assigned_bindings.insert(name.clone());
            self.unix_socket_bindings.remove(&name);
            let was_post = self.post_builders.contains(&name);
            let was_get = self.get_builders.contains(&name);
            let proofs = expression_operation_proofs(&node.right, &self.value_proofs);
            if was_post || was_get {
                let preserves_identity = expression_is_receiver_flow_from(&node.right, &name);
                let remains_post = was_post
                    && expression_is_post_builder(
                        &node.right,
                        &self.post_builders,
                        &self.canonical_path_aliases,
                    );
                let remains_get = was_get
                    && expression_is_get_builder(
                        &node.right,
                        &self.get_builders,
                        &self.http_clients,
                    );
                if !preserves_identity || (!remains_post && !remains_get) {
                    self.builder_flow_invalid = true;
                    self.post_builders.remove(&name);
                    self.get_builders.remove(&name);
                }
            }
            self.value_proofs.insert(name, proofs);
        }
        visit::visit_expr_assign(self, node);
    }

    fn visit_expr_method_call(&mut self, node: &'ast ExprMethodCall) {
        let method = node.method.to_string();
        if method == "invocation_id" && expr_is_ident(&node.receiver, self.capability_ident) {
            self.capability_invocation_id_reads += 1;
        }
        self.operation_proofs.insert(method.clone());
        match method.as_str() {
            "post" => {
                self.post += 1;
                if let Some(url) = node.args.first() {
                    self.post_operation_proofs
                        .push(expression_operation_proofs(url, &self.value_proofs));
                    self.post_operation_idents
                        .push(direct_path_ident(url));
                }
                if node.args.first().is_some_and(expression_calls_ollama_url) {
                    self.loopback_bound_posts += 1;
                }
            }
            "request"
                if node
                    .args
                    .first()
                    .is_some_and(expression_is_http_post_method) =>
            {
                self.post += 1;
                if let Some(url) = node.args.iter().nth(1) {
                    self.post_operation_proofs
                        .push(expression_operation_proofs(url, &self.value_proofs));
                    self.post_operation_idents
                        .push(direct_path_ident(url));
                }
            }
            "get" if receiver_looks_http(node.receiver.as_ref(), &self.http_clients) => {
                self.get += 1;
                if let Some(url) = node.args.first() {
                    self.get_operation_proofs
                        .push(expression_operation_proofs(url, &self.value_proofs));
                }
            }
            "arg"
                if node
                    .args
                    .first()
                    .is_some_and(|argument| {
                        matches!(argument, Expr::Lit(lit) if matches!(&lit.lit, syn::Lit::Str(value) if value.value() == "app-server"))
                    }) =>
            {
                if let Some(command) = expression_ident(&node.receiver) {
                    self.transport_commands.insert(command);
                }
            }
            "spawn" if method_call_spawns_process(node, &self.process_commands) => {
                self.spawn += 1;
                self.spawn_command_proofs
                    .push(expression_operation_proofs(&node.receiver, &self.value_proofs));
                if let Expr::MethodCall(bind) = node.receiver.as_ref()
                    && bind.method == "bind_command"
                    && expr_is_ident(&bind.receiver, self.capability_ident)
                    && bind.args.len() == 2
                    && self
                        .expected_route
                        .is_some_and(|route| expression_is_runtime_route(&bind.args[0], route))
                {
                    self.bind_command_spawn += 1;
                }
                if expression_ident(&node.receiver)
                    .is_some_and(|command| self.transport_commands.contains(&command))
                {
                    self.transport_spawn += 1;
                }
            }
            "chat" | "stream_chat" => {
                self.provider_chat += 1;
                if node
                    .args
                    .iter()
                    .any(|argument| expr_is_ident(argument, self.capability_ident))
                {
                    self.provider_chat_argument += 1;
                }
                if node.args.iter().any(|argument| {
                    expression_ident(argument).is_some_and(|ident| {
                        self.known_capability_idents.contains(&ident)
                    })
                }) {
                    self.typed_provider_chat += 1;
                }
            }
            "send_codex_app_server" => {
                self.appserver_calls += 1;
                if expr_is_ident(&node.receiver, self.capability_ident) {
                    self.send_codex_app_server += 1;
                }
            }
            "send" => {
                if node.args.is_empty() {
                    self.raw_http_send += 1;
                    if expression_is_post_builder(
                        &node.receiver,
                        &self.post_builders,
                        &self.canonical_path_aliases,
                    ) {
                        self.bound_post_raw_send += 1;
                    }
                    if expression_is_get_builder(
                        &node.receiver,
                        &self.get_builders,
                        &self.http_clients,
                    ) {
                        self.bound_get_raw_send += 1;
                    }
                }
                if !node.args.is_empty()
                    && node.args.iter().any(|argument| {
                        let proofs = expression_operation_proofs(argument, &self.value_proofs);
                        (expression_is_appserver_payload(&proofs)
                            && expression_serializes_payload(argument))
                            || expression_ident(argument)
                                .is_some_and(|ident| self.appserver_payloads.contains(&ident))
                    })
                {
                    self.appserver_calls += 1;
                }
                if let Expr::MethodCall(bind) = node.receiver.as_ref()
                    && bind.method == "bind_http"
                    && expr_is_ident(&bind.receiver, self.capability_ident)
                    && bind_http_matches_registered_route_and_post(
                        bind,
                        self.expected_route,
                        &self.post_builders,
                        &self.canonical_path_aliases,
                    )
                {
                    self.bind_http_send += 1;
                }
            }
            "connect" | "connect_timeout" if self.method_call_connects(node) => {
                self.network_connect += 1;
            }
            "execute"
                if receiver_looks_http(node.receiver.as_ref(), &self.http_clients)
                    || node.args.first().is_some_and(|argument| {
                        expression_is_post_builder(
                            argument,
                            &self.post_builders,
                            &self.canonical_path_aliases,
                        )
                    }) =>
            {
                self.raw_http_execute += 1;
            }
            _ => {}
        }
        visit::visit_expr_method_call(self, node);
    }

    fn visit_expr_call(&mut self, node: &'ast syn::ExprCall) {
        if expression_is_request_new_post(node) {
            self.post += 1;
            if let Some(url) = node.args.iter().nth(1) {
                self.post_operation_proofs
                    .push(expression_operation_proofs(url, &self.value_proofs));
                self.post_operation_idents.push(direct_path_ident(url));
            }
        }
        if expression_is_client_execute(node) {
            self.raw_http_execute += 1;
        }
        match associated_sink_call(node, &self.canonical_path_aliases) {
            Some(AssociatedSinkCall::ClientPost) => {
                self.post += 1;
                if let Some(url) = node.args.iter().nth(1) {
                    self.post_operation_proofs
                        .push(expression_operation_proofs(url, &self.value_proofs));
                    self.post_operation_idents.push(direct_path_ident(url));
                }
            }
            Some(AssociatedSinkCall::RequestBuilderSend) => {
                self.raw_http_send += 1;
                if let Some(request) = node.args.first() {
                    if expression_is_post_builder(
                        request,
                        &self.post_builders,
                        &self.canonical_path_aliases,
                    ) {
                        self.bound_post_raw_send += 1;
                    }
                    if expression_is_get_builder(request, &self.get_builders, &self.http_clients) {
                        self.bound_get_raw_send += 1;
                    }
                }
            }
            Some(AssociatedSinkCall::CommandSpawn) => {
                self.spawn += 1;
                if let Some(command) = node.args.first() {
                    self.spawn_command_proofs
                        .push(expression_operation_proofs(command, &self.value_proofs));
                }
                if node
                    .args
                    .first()
                    .and_then(expression_ident)
                    .is_some_and(|command| self.transport_commands.contains(&command))
                {
                    self.transport_spawn += 1;
                }
            }
            Some(AssociatedSinkCall::SenderSend) => {
                if node.args.iter().nth(1).is_some_and(|argument| {
                    let proofs = expression_operation_proofs(argument, &self.value_proofs);
                    (expression_is_appserver_payload(&proofs)
                        && expression_serializes_payload(argument))
                        || expression_ident(argument)
                            .is_some_and(|ident| self.appserver_payloads.contains(&ident))
                }) {
                    self.appserver_calls += 1;
                }
            }
            None => {}
        }
        if let Expr::Path(path) = node.func.as_ref()
            && path.path.segments.last().is_some_and(|segment| {
                let name = segment.ident.to_string();
                self.operation_proofs.insert(name.clone());
                if name == "ollama_url" {
                    self.ollama_url_calls += 1;
                }
                false
            })
        {}
        visit::visit_expr_call(self, node);
    }

    fn visit_expr_macro(&mut self, node: &'ast ExprMacro) {
        self.record_macro_tokens(node.mac.tokens.to_string());
        visit::visit_expr_macro(self, node);
    }

    fn visit_lit_str(&mut self, node: &'ast LitStr) {
        let literal = node.value();
        self.operation_proofs.insert(literal.clone());
        let value = literal.to_ascii_lowercase();
        if is_model_family_destination(&value) {
            self.model_endpoint = true;
        }
        if ["claude", "codex", "agy", "antigravity", "ollama"]
            .iter()
            .any(|executable| value == *executable)
        {
            self.model_executable = true;
        }
        visit::visit_lit_str(self, node);
    }

    fn visit_macro(&mut self, node: &'ast syn::Macro) {
        // #945: renames spelled in these tokens count for their own connects.
        self.apply_macro_socket_renames(node.tokens.clone());
        let tokens = node.tokens.to_string();
        // #922: counted here only: `visit_expr_macro` records the same tokens
        // again, and this visitor runs once for every macro shape.
        let compact: String = tokens
            .chars()
            .filter(|character| !character.is_whitespace())
            .collect();
        self.network_connect += self.macro_socket_connects(&compact);
        self.record_macro_tokens(tokens);
        visit::visit_macro(self, node);
    }
}

/// #922: socket types whose `connect` opens (or, for UDP, aims) a network
/// connection: std/tokio `TcpStream`, tokio `TcpSocket`, std/tokio
/// `UdpSocket` and socket2 `Socket`. Unix-domain streams are local IPC and
/// are not listed.
const SOCKET_TYPE_NAMES: &[&str] = &["TcpStream", "TcpSocket", "UdpSocket", "Socket"];
const SOCKET_CONNECT_METHODS: &[&str] = &["connect", "connect_timeout"];
/// #929: std/tokio Unix-domain socket types; a `.connect(..)` on a receiver
/// proven to be one is local IPC, not a network connect.
const UNIX_SOCKET_TYPE_NAMES: &[&str] = &["UnixStream", "UnixDatagram", "UnixSocket"];
/// #929: the modules those types are proven in, by full canonical path;
/// #935: tokio's `tokio::net::unix` module path too.
const UNIX_SOCKET_MODULES: &[&[&str]] = &[
    &["std", "os", "unix", "net"],
    &["tokio", "net"],
    &["tokio", "net", "unix"],
];
/// #935: the associated fn of those types that returns two connected sockets.
const UNIX_SOCKET_PAIR_CONSTRUCTOR: &str = "pair";
/// #929: associated fns of those types that return the socket itself.
const UNIX_SOCKET_CONSTRUCTORS: &[&str] = &[
    "bind",
    "bind_addr",
    "connect",
    "from_std",
    "new_datagram",
    "new_stream",
    "unbound",
];
/// #929: crates whose `connect*` fns connect a raw socket fd.
const RAW_FD_CONNECT_CRATES: &[&str] = &["libc", "nix", "rustix"];
/// #929: the raw-fd connect spellings counted inside macro tokens.
const RAW_FD_CONNECT_SPELLINGS: &[&str] = &[
    "libc::connect(",
    "nix::sys::socket::connect(",
    "rustix::net::connect",
];

/// Whether resolved type path segments name a socket type (matched by the
/// last segment, so any crate path or alias of it counts).
fn is_socket_type_path(segments: &[String]) -> bool {
    segments
        .last()
        .is_some_and(|last| SOCKET_TYPE_NAMES.contains(&last.as_str()))
}

/// #929: whether resolved type path segments are the full canonical path of a
/// std or tokio Unix-domain socket type (a bare or look-alike name is not).
fn is_unix_socket_type_path(segments: &[String]) -> bool {
    let Some((ty, module)) = segments.split_last() else {
        return false;
    };
    UNIX_SOCKET_TYPE_NAMES.contains(&ty.as_str())
        && UNIX_SOCKET_MODULES.iter().any(|expected| {
            module
                .iter()
                .map(String::as_str)
                .eq(expected.iter().copied())
        })
}

/// #929: whether resolved expression path segments call a constructor of a
/// std or tokio Unix-domain socket type.
fn is_unix_socket_constructor_path(segments: &[String]) -> bool {
    let Some((constructor, ty)) = segments.split_last() else {
        return false;
    };
    UNIX_SOCKET_CONSTRUCTORS.contains(&constructor.as_str()) && is_unix_socket_type_path(ty)
}

/// #935: whether resolved expression path segments call `pair` of a std or
/// tokio Unix-domain socket type.
fn is_unix_socket_pair_path(segments: &[String]) -> bool {
    let Some((constructor, ty)) = segments.split_last() else {
        return false;
    };
    constructor == UNIX_SOCKET_PAIR_CONSTRUCTOR && is_unix_socket_type_path(ty)
}

/// #935: the plain identifiers a tuple pattern binds at its top level (a
/// `_` binds nothing; a nested or typed element proves nothing).
fn tuple_pattern_idents(pattern: &Pat) -> Vec<String> {
    let Pat::Tuple(tuple) = pattern else {
        return Vec::new();
    };
    tuple
        .elems
        .iter()
        .filter_map(|element| match element {
            Pat::Ident(ident) if ident.subpat.is_none() => Some(ident.ident.to_string()),
            _ => None,
        })
        .collect()
}

/// #929: whether resolved expression path segments name a raw-fd connect fn
/// (`libc::connect`, `nix::sys::socket::connect`, `rustix::net::connect_v4`).
fn is_raw_fd_connect_path(segments: &[String]) -> bool {
    let (Some(root), Some(last)) = (segments.first(), segments.last()) else {
        return false;
    };
    segments.len() > 1
        && RAW_FD_CONNECT_CRATES.contains(&root.as_str())
        && (last == "connect" || last.starts_with("connect_"))
}

/// Occurrences of `needle` in `haystack` that do not continue an identifier
/// on the left, so `Socket::connect(` does not also match `TcpSocket::connect(`.
fn count_token_occurrences(haystack: &str, needle: &str) -> usize {
    haystack
        .match_indices(needle)
        .filter(|(index, _)| {
            haystack[..*index]
                .chars()
                .next_back()
                .is_none_or(|before| !(before.is_alphanumeric() || before == '_'))
        })
        .count()
}

fn is_model_family_destination(value: &str) -> bool {
    let value = value.to_ascii_lowercase();
    [
        "/chat/completions",
        "/responses",
        "/v1/messages",
        "/embeddings",
        "/api/chat",
        "/api/embed",
        "/api/generate",
        "thread/start",
        "turn/start",
    ]
    .iter()
    .any(|needle| value.contains(needle))
}

fn expr_is_ident(expression: &Expr, ident: &str) -> bool {
    matches!(expression, Expr::Path(path) if path_is_ident(path, ident))
}

fn expression_ident(expression: &Expr) -> Option<String> {
    match expression {
        Expr::Path(path) if path.path.segments.len() == 1 => path
            .path
            .segments
            .last()
            .map(|segment| segment.ident.to_string()),
        Expr::Reference(reference) => expression_ident(&reference.expr),
        _ => None,
    }
}

fn direct_path_ident(expression: &Expr) -> Option<String> {
    match expression {
        Expr::Path(path) if path.qself.is_none() && path.path.segments.len() == 1 => {
            path.path.get_ident().map(ToString::to_string)
        }
        Expr::Paren(paren) => direct_path_ident(&paren.expr),
        Expr::Group(group) => direct_path_ident(&group.expr),
        _ => None,
    }
}

#[derive(Clone, Copy)]
enum AssociatedSinkCall {
    ClientPost,
    RequestBuilderSend,
    CommandSpawn,
    SenderSend,
}

// #1655: process-launching methods on std/tokio Command detected in UFCS calls.
const COMMAND_EXEC_METHODS: [&str; 3] = ["spawn", "output", "status"];

// #1655: detect UFCS Command::{spawn,output,status} across canonical paths, re-export aliases, and bare Command.
fn is_command_exec_path(segments: &[String]) -> bool {
    matches!(
        segments,
        [.., ty, method] if ty == "Command" && COMMAND_EXEC_METHODS.contains(&method.as_str())
    )
}

// #1655: unwrap paren/group callees and check both written and alias-resolved UFCS paths.
fn associated_sink_call(
    call: &syn::ExprCall,
    aliases: &HashMap<String, Vec<String>>,
) -> Option<AssociatedSinkCall> {
    let Expr::Path(path) = unwrap_parens(call.func.as_ref()) else {
        return None;
    };
    let written = written_expr_path_segments(path);
    let resolved = resolved_expr_path_segments(path, aliases);
    for segments in [resolved.as_deref(), written.as_deref()]
        .into_iter()
        .flatten()
    {
        if is_command_exec_path(segments) {
            return Some(AssociatedSinkCall::CommandSpawn);
        }
        match segments {
            [root, ty, method] if root == "reqwest" && ty == "Client" && method == "post" => {
                return Some(AssociatedSinkCall::ClientPost);
            }
            [root, ty, method]
                if root == "reqwest" && ty == "RequestBuilder" && method == "send" =>
            {
                return Some(AssociatedSinkCall::RequestBuilderSend);
            }
            [root, sync, channel, ty, method]
                if root == "tokio"
                    && sync == "sync"
                    && channel == "mpsc"
                    && ty == "Sender"
                    && method == "send" =>
            {
                return Some(AssociatedSinkCall::SenderSend);
            }
            _ => {}
        }
    }
    None
}

/// #6430: an expression path's segments as written, before any alias
/// resolution (a qualified self type contributes its own written path).
fn written_expr_path_segments(path: &ExprPath) -> Option<Vec<String>> {
    resolved_expr_path_segments(path, &HashMap::new())
}

fn resolved_expr_path_segments(
    path: &ExprPath,
    aliases: &HashMap<String, Vec<String>>,
) -> Option<Vec<String>> {
    if let Some(qself) = &path.qself {
        let mut resolved = resolved_type_path_segments(&qself.ty, aliases)?;
        resolved.extend(
            path.path
                .segments
                .iter()
                .skip(qself.position)
                .map(|segment| segment.ident.to_string()),
        );
        return Some(resolved);
    }
    Some(resolve_path_segments(&path.path, aliases))
}

fn resolved_type_path_segments(
    ty: &Type,
    aliases: &HashMap<String, Vec<String>>,
) -> Option<Vec<String>> {
    match ty {
        Type::Path(path) if path.qself.is_none() => {
            Some(resolve_path_segments(&path.path, aliases))
        }
        Type::Reference(reference) => resolved_type_path_segments(&reference.elem, aliases),
        Type::Paren(paren) => resolved_type_path_segments(&paren.elem, aliases),
        Type::Group(group) => resolved_type_path_segments(&group.elem, aliases),
        _ => None,
    }
}

// #1655: strip leading `self` segments on relative paths before alias lookup so `self::Cmd::output` resolves aliases too.
fn resolve_path_segments(path: &syn::Path, aliases: &HashMap<String, Vec<String>>) -> Vec<String> {
    let segments: Vec<_> = path
        .segments
        .iter()
        .map(|segment| segment.ident.to_string())
        .collect();
    let trimmed = if path.leading_colon.is_none() {
        let skip = segments
            .iter()
            .take_while(|segment| segment.as_str() == "self")
            .count();
        &segments[skip..]
    } else {
        segments.as_slice()
    };
    let Some((first, remainder)) = trimmed.split_first() else {
        return segments;
    };
    let Some(prefix) = aliases.get(first) else {
        return segments;
    };
    let mut resolved = prefix.clone();
    resolved.extend(remainder.iter().cloned());
    resolved
}

fn collect_execution_bindings(pattern: &Pat, bindings: &mut HashSet<String>) {
    match pattern {
        Pat::Ident(ident) if ident.ident.to_string().contains("execution") => {
            bindings.insert(ident.ident.to_string());
        }
        Pat::Tuple(tuple) => {
            for element in &tuple.elems {
                collect_execution_bindings(element, bindings);
            }
        }
        Pat::Paren(paren) => collect_execution_bindings(&paren.pat, bindings),
        _ => {}
    }
}

fn expression_ends_with_method(expression: &Expr, method: &str) -> bool {
    match expression {
        Expr::MethodCall(call) => call.method == method,
        Expr::Await(awaited) => expression_ends_with_method(&awaited.base, method),
        Expr::Try(tried) => expression_ends_with_method(&tried.expr, method),
        Expr::Paren(paren) => expression_ends_with_method(&paren.expr, method),
        Expr::Group(group) => expression_ends_with_method(&group.expr, method),
        _ => false,
    }
}

fn expression_is_receiver_flow_from(expression: &Expr, ident: &str) -> bool {
    match expression {
        Expr::Path(path) => path.path.is_ident(ident),
        Expr::MethodCall(call) => {
            !method_terminates_request_builder(&call.method)
                && expression_is_receiver_flow_from(&call.receiver, ident)
        }
        Expr::Await(awaited) => expression_is_receiver_flow_from(&awaited.base, ident),
        Expr::Try(tried) => expression_is_receiver_flow_from(&tried.expr, ident),
        Expr::Paren(paren) => expression_is_receiver_flow_from(&paren.expr, ident),
        Expr::Group(group) => expression_is_receiver_flow_from(&group.expr, ident),
        _ => false,
    }
}

fn macro_provider_calls_are_typed(
    compact_tokens: &str,
    known_capabilities: &HashSet<String>,
) -> bool {
    let mut found = false;
    for method in [".chat(", ".stream_chat("] {
        let mut remainder = compact_tokens;
        while let Some(start) = remainder.find(method) {
            found = true;
            let arguments = &remainder[start + method.len()..];
            let Some(end) = arguments.find(')') else {
                return false;
            };
            if !known_capabilities
                .iter()
                .any(|ident| arguments[..end].contains(ident))
            {
                return false;
            }
            remainder = &arguments[end + 1..];
        }
    }
    found
}

fn expression_is_post_builder(
    expression: &Expr,
    post_builders: &HashSet<String>,
    aliases: &HashMap<String, Vec<String>>,
) -> bool {
    match expression {
        Expr::MethodCall(call) => {
            !method_terminates_request_builder(&call.method)
                && ((call.method == "post")
                    || (call.method == "request"
                        && call
                            .args
                            .first()
                            .is_some_and(expression_is_http_post_method))
                    || expression_is_post_builder(&call.receiver, post_builders, aliases))
        }
        Expr::Call(call) => {
            expression_is_request_new_post(call)
                || matches!(
                    associated_sink_call(call, aliases),
                    Some(AssociatedSinkCall::ClientPost)
                )
        }
        Expr::Path(path) => path
            .path
            .get_ident()
            .is_some_and(|ident| post_builders.contains(&ident.to_string())),
        Expr::Await(awaited) => expression_is_post_builder(&awaited.base, post_builders, aliases),
        Expr::Try(tried) => expression_is_post_builder(&tried.expr, post_builders, aliases),
        Expr::Paren(paren) => expression_is_post_builder(&paren.expr, post_builders, aliases),
        Expr::Group(group) => expression_is_post_builder(&group.expr, post_builders, aliases),
        Expr::Reference(reference) => {
            expression_is_post_builder(&reference.expr, post_builders, aliases)
        }
        _ => false,
    }
}

fn expression_is_get_builder(
    expression: &Expr,
    get_builders: &HashSet<String>,
    http_clients: &HashSet<String>,
) -> bool {
    match expression {
        Expr::MethodCall(call) => {
            !method_terminates_request_builder(&call.method)
                && ((call.method == "get" && receiver_looks_http(&call.receiver, http_clients))
                    || expression_is_get_builder(&call.receiver, get_builders, http_clients))
        }
        Expr::Path(path) => path
            .path
            .get_ident()
            .is_some_and(|ident| get_builders.contains(&ident.to_string())),
        Expr::Await(awaited) => {
            expression_is_get_builder(&awaited.base, get_builders, http_clients)
        }
        Expr::Try(tried) => expression_is_get_builder(&tried.expr, get_builders, http_clients),
        Expr::Paren(paren) => expression_is_get_builder(&paren.expr, get_builders, http_clients),
        Expr::Group(group) => expression_is_get_builder(&group.expr, get_builders, http_clients),
        Expr::Reference(reference) => {
            expression_is_get_builder(&reference.expr, get_builders, http_clients)
        }
        _ => false,
    }
}

fn method_terminates_request_builder(method: &syn::Ident) -> bool {
    matches!(method.to_string().as_str(), "build" | "execute" | "send")
}

fn expression_is_http_post_method(expression: &Expr) -> bool {
    matches!(
        expression,
        Expr::Path(path)
            if path.path.segments.last().is_some_and(|segment| segment.ident == "POST")
    )
}

fn expression_is_request_new_post(call: &syn::ExprCall) -> bool {
    matches!(
        unwrap_parens(call.func.as_ref()),
        Expr::Path(path)
            if path.path.segments.last().is_some_and(|segment| segment.ident == "new")
                && path.path.segments.iter().any(|segment| segment.ident == "Request")
                && call.args.first().is_some_and(expression_is_http_post_method)
    )
}

fn expression_is_client_execute(call: &syn::ExprCall) -> bool {
    matches!(
        unwrap_parens(call.func.as_ref()),
        Expr::Path(path)
            if path.path.segments.last().is_some_and(|segment| segment.ident == "execute")
                && path.path.segments.iter().any(|segment| segment.ident == "Client")
    )
}

fn expression_constructs_process(expression: &Expr) -> bool {
    match expression {
        Expr::Call(call) => matches!(
            unwrap_parens(call.func.as_ref()),
            Expr::Path(path)
                if (path.path.segments.iter().any(|segment| segment.ident == "Command")
                    && path.path.segments.last().is_some_and(|segment| segment.ident == "new"))
                    // This factory returns an unspawned tokio Command. Track
                    // its result through locals just like Command::new.
                    || (path.path.segments.iter().any(|segment| segment.ident == "ScopedWorkerCommand")
                        && path.path.segments.last().is_some_and(|segment| segment.ident == "wrap_unspawned"))
        ),
        Expr::MethodCall(call) => expression_constructs_process(&call.receiver),
        Expr::Await(awaited) => expression_constructs_process(&awaited.base),
        Expr::Try(tried) => expression_constructs_process(&tried.expr),
        Expr::Paren(paren) => expression_constructs_process(&paren.expr),
        Expr::Group(group) => expression_constructs_process(&group.expr),
        _ => false,
    }
}

fn expression_constructs_http_client(expression: &Expr) -> bool {
    match expression {
        Expr::Call(call) => matches!(
            call.func.as_ref(),
            Expr::Path(path)
                if path.path.segments.iter().any(|segment| segment.ident == "Client")
                    && path.path.segments.last().is_some_and(|segment| {
                        segment.ident == "new" || segment.ident == "builder"
                    })
        ),
        Expr::MethodCall(call) => expression_constructs_http_client(&call.receiver),
        Expr::Await(awaited) => expression_constructs_http_client(&awaited.base),
        Expr::Try(tried) => expression_constructs_http_client(&tried.expr),
        Expr::Paren(paren) => expression_constructs_http_client(&paren.expr),
        Expr::Group(group) => expression_constructs_http_client(&group.expr),
        _ => false,
    }
}

fn expression_operation_proofs(
    expression: &Expr,
    value_proofs: &HashMap<String, HashSet<String>>,
) -> HashSet<String> {
    struct ProofVisitor<'a> {
        value_proofs: &'a HashMap<String, HashSet<String>>,
        proofs: HashSet<String>,
    }

    impl<'ast> Visit<'ast> for ProofVisitor<'_> {
        fn visit_expr_path(&mut self, node: &'ast ExprPath) {
            if let Some(segment) = node.path.segments.last() {
                let ident = segment.ident.to_string();
                self.proofs.insert(format!("ident:{ident}"));
                if let Some(proofs) = self.value_proofs.get(&ident) {
                    self.proofs.extend(proofs.iter().cloned());
                }
            }
            visit::visit_expr_path(self, node);
        }

        fn visit_lit_str(&mut self, node: &'ast LitStr) {
            self.proofs.insert(format!("literal:{}", node.value()));
            visit::visit_lit_str(self, node);
        }

        fn visit_macro(&mut self, node: &'ast syn::Macro) {
            let tokens = node.tokens.to_string();
            self.proofs.insert(format!("macro:{tokens}"));
            for (ident, proofs) in self.value_proofs {
                if tokens.contains(ident) {
                    self.proofs.extend(proofs.iter().cloned());
                }
            }
            visit::visit_macro(self, node);
        }
    }

    let mut visitor = ProofVisitor {
        value_proofs,
        proofs: HashSet::new(),
    };
    visitor.visit_expr(expression);
    visitor.proofs
}

fn expression_is_appserver_payload(proofs: &HashSet<String>) -> bool {
    proofs.iter().any(|proof| {
        let proof = proof.to_ascii_lowercase();
        proof.contains("thread/start") || proof.contains("turn/start")
    })
}

fn expression_serializes_payload(expression: &Expr) -> bool {
    match expression {
        Expr::MethodCall(call) => {
            matches!(
                call.method.to_string().as_str(),
                "into_bytes" | "as_bytes" | "to_vec"
            ) || expression_serializes_payload(&call.receiver)
        }
        Expr::Call(call) => {
            matches!(
                call.func.as_ref(),
                Expr::Path(path)
                    if path.path.segments.last().is_some_and(|segment| {
                        matches!(
                            segment.ident.to_string().as_str(),
                            "serialize" | "to_string" | "to_vec"
                        )
                    })
            ) || call.args.iter().any(expression_serializes_payload)
        }
        Expr::Macro(expression) => expression
            .mac
            .path
            .segments
            .last()
            .is_some_and(|segment| segment.ident == "format"),
        Expr::Await(awaited) => expression_serializes_payload(&awaited.base),
        Expr::Try(tried) => expression_serializes_payload(&tried.expr),
        Expr::Paren(paren) => expression_serializes_payload(&paren.expr),
        Expr::Group(group) => expression_serializes_payload(&group.expr),
        Expr::Reference(reference) => expression_serializes_payload(&reference.expr),
        _ => false,
    }
}

fn expression_calls_ollama_url(expression: &Expr) -> bool {
    match expression {
        Expr::Call(call) => matches!(
            call.func.as_ref(),
            Expr::Path(path)
                if path.path.segments.last().is_some_and(|segment| segment.ident == "ollama_url")
        ),
        Expr::Try(tried) => expression_calls_ollama_url(&tried.expr),
        Expr::Paren(paren) => expression_calls_ollama_url(&paren.expr),
        Expr::Group(group) => expression_calls_ollama_url(&group.expr),
        _ => false,
    }
}

fn expression_is_runtime_route(
    expression: &Expr,
    expected: registry::RuntimeExecutionRoute,
) -> bool {
    let Expr::Path(path) = expression else {
        return false;
    };
    let expected = format!("{expected:?}");
    path.path
        .segments
        .last()
        .is_some_and(|segment| segment.ident == expected)
}

fn bind_http_matches_registered_route_and_post(
    bind: &ExprMethodCall,
    expected_route: Option<registry::RuntimeExecutionRoute>,
    post_builders: &HashSet<String>,
    aliases: &HashMap<String, Vec<String>>,
) -> bool {
    bind.args.len() == 2
        && expected_route.is_some_and(|route| expression_is_runtime_route(&bind.args[0], route))
        && expression_is_post_builder(&bind.args[1], post_builders, aliases)
}

fn path_is_ident(path: &ExprPath, ident: &str) -> bool {
    !ident.is_empty() && path.path.is_ident(ident)
}

/// #936: a `.spawn()` method call launches a process unless its receiver is
/// proven not to be a command. `std::process::Command::spawn` and
/// `tokio::process::Command::spawn` take no argument, so a zero-argument
/// `spawn` counts on any receiver (a binding from another fn, a field, a
/// parameter, a helper's return value: the type is unknown, fail closed). A
/// `spawn` with an argument (a thread, scope, runtime or `JoinSet` taking its
/// closure or future) counts only on a receiver traced to a command.
fn method_call_spawns_process(node: &ExprMethodCall, process_commands: &HashSet<String>) -> bool {
    node.args.is_empty() || receiver_looks_process(node.receiver.as_ref(), process_commands)
}

fn receiver_looks_process(expression: &Expr, process_commands: &HashSet<String>) -> bool {
    match expression {
        Expr::Path(path) => path.path.segments.last().is_some_and(|segment| {
            let ident = segment.ident.to_string();
            process_commands.contains(&ident)
                || matches!(ident.as_str(), "cmd" | "command" | "child")
        }),
        Expr::MethodCall(call) => {
            call.method == "bind_command"
                || receiver_looks_process(&call.receiver, process_commands)
        }
        Expr::Call(call) => {
            expression_constructs_process(expression)
                || matches!(
                    call.func.as_ref(),
                    Expr::Path(path)
                        if path.path.segments.iter().any(|segment| segment.ident == "Command")
                )
        }
        Expr::Try(tried) => receiver_looks_process(&tried.expr, process_commands),
        Expr::Paren(paren) => receiver_looks_process(&paren.expr, process_commands),
        _ => false,
    }
}

fn receiver_looks_http(expression: &Expr, http_clients: &HashSet<String>) -> bool {
    match expression {
        Expr::Path(path) => path.path.segments.last().is_some_and(|segment| {
            let ident = segment.ident.to_string();
            http_clients.contains(&ident)
                || matches!(
                    ident.as_str(),
                    "http" | "client" | "request" | "request_builder"
                )
        }),
        Expr::Field(field) => matches!(
            &field.member,
            syn::Member::Named(ident) if ident == "http" || ident == "client"
        ),
        Expr::Call(_) => expression_constructs_http_client(expression),
        Expr::MethodCall(call) => receiver_looks_http(&call.receiver, http_clients),
        Expr::Reference(reference) => receiver_looks_http(&reference.expr, http_clients),
        _ => false,
    }
}

fn relative(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

// The real-tree and contract cases live with the `rsi-model-control-validate`
// bin in `rsid`; these pin the source join in this crate (#6129).
#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str, source: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "rsi-model-control-validator-unit-{name}-{}",
            uuid::Uuid::new_v4()
        ));
        let path = root.join("crates/rsid/src/provider.rs");
        fs::create_dir_all(path.parent().expect("fixture parent")).expect("fixture directory");
        fs::write(path, source).expect("fixture source");
        root
    }

    fn input(root: &Path) -> ValidationInput {
        ValidationInput {
            repo_root: root.to_path_buf(),
            source_roots: vec![root.join("crates/rsid/src")],
            markdown: None,
            purposes: Vec::new(),
            boundaries: Vec::new(),
            exclusions: Vec::new(),
        }
    }

    #[test]
    fn a_tree_without_model_sinks_validates() {
        let root = fixture("clean", "pub fn marker() -> u32 { 1 }\n");
        let result = validate_repository(input(&root));
        fs::remove_dir_all(&root).expect("fixture cleanup");
        result.expect("a tree with no sink needs no registry row");
    }

    #[test]
    fn opaque_impls_are_refused_by_the_model_control_gate() {
        let root = fixture(
            "opaque-impl",
            "const impl Trait for Value { fn run() { Command::new(\"git\").spawn(); } }",
        );
        let result = validate_repository(input(&root));
        fs::remove_dir_all(&root).expect("fixture cleanup");
        let error = result.expect_err("opaque syntax must refuse the scan");
        assert!(error.contains("crates/rsid/src/provider.rs"), "{error}");
        assert!(
            error.contains("cannot inspect opaque Rust syntax"),
            "{error}"
        );
    }

    const UTILITY_SPAWN_ROW: NonInvocationContract = NonInvocationContract {
        id: "fixture_delta",
        path: "crates/rsid/src/provider.rs",
        item: "changed_paths",
        allowed_operation: AllowedExclusionOperation::UtilityCliSpawn,
        proof_ident: "git_command",
        occurrences: 1,
    };

    fn utility_spawn_verdict(name: &str, source: &str) -> Result<ValidationReport, String> {
        let root = fixture(name, source);
        let mut input = input(&root);
        input.exclusions = vec![UTILITY_SPAWN_ROW];
        let result = validate_repository(input);
        fs::remove_dir_all(&root).expect("fixture cleanup");
        result
    }

    const DIRECT_CONSTRUCTOR: &str = "\
fn git_command() -> Command { Command::new(\"git\") }
fn changed_paths() { let mut command = git_command(); command.spawn(); }
";

    /// #911: the same spawn, with its command built by a same-file helper that
    /// only calls the registered constructor (the `git_at` shape of #910).
    const HELPER_CONSTRUCTOR: &str = "\
fn git_command() -> Command { Command::new(\"git\") }
fn git_at() -> Command { git_command() }
fn changed_paths() { let mut command = git_at(); command.spawn(); }
";

    #[test]
    fn a_utility_spawn_built_by_the_registered_constructor_validates() {
        utility_spawn_verdict("direct", DIRECT_CONSTRUCTOR).expect("direct constructor proves");
    }

    #[test]
    fn a_utility_spawn_built_through_a_same_file_constructor_helper_validates() {
        utility_spawn_verdict("helper", HELPER_CONSTRUCTOR)
            .expect("a helper that only returns the registered constructor keeps the proof");
    }

    #[test]
    fn a_helper_that_never_reaches_the_constructor_still_fails_naming_the_proof() {
        let source = "\
fn git_command() -> Command { Command::new(\"git\") }
fn other() -> Command { Command::new(\"git\") }
fn changed_paths() { let mut command = other(); command.spawn(); }
";
        let error = utility_spawn_verdict("unproven", source)
            .expect_err("a spawn whose constructor is not the registered one must fail");
        assert!(error.contains("proof=false"), "{error}");
        assert!(error.contains("proof_ident=git_command"), "{error}");
    }

    /// #911 review (hub #6312): a callee name the item binds or imports itself
    /// resolves to that binding, not to the same-named pure helper, so it
    /// must never carry the proof.
    fn assert_shadowed_helper_is_refused(name: &str, item: &str) {
        let source = format!(
            "fn git_command() -> Command {{ Command::new(\"git\") }}\n\
             fn helper() -> Command {{ git_command() }}\n{item}\n"
        );
        let error = utility_spawn_verdict(name, &source)
            .expect_err("a shadowed helper name must not prove the constructor");
        assert!(error.contains("proof=false"), "{error}");
        assert!(error.contains("proof_ident=git_command"), "{error}");
    }

    #[test]
    fn a_fn_typed_parameter_named_like_a_pure_helper_does_not_carry_the_proof() {
        assert_shadowed_helper_is_refused(
            "shadow-param",
            "fn changed_paths(helper: fn() -> Command) { let mut command = helper(); command.spawn(); }",
        );
    }

    #[test]
    fn a_let_binding_named_like_a_pure_helper_does_not_carry_the_proof() {
        assert_shadowed_helper_is_refused(
            "shadow-let",
            "fn changed_paths() { let helper = model_command; let mut command = helper(); command.spawn(); }",
        );
    }

    #[test]
    fn a_closure_parameter_named_like_a_pure_helper_does_not_carry_the_proof() {
        assert_shadowed_helper_is_refused(
            "shadow-closure",
            "fn changed_paths() { let run = |helper: fn() -> Command| { let mut command = helper(); command.spawn(); }; run(model_command); }",
        );
    }

    #[test]
    fn an_imported_alias_named_like_a_pure_helper_does_not_carry_the_proof() {
        assert_shadowed_helper_is_refused(
            "shadow-use-alias",
            "fn changed_paths() { use model::claude_command as helper; let mut command = helper(); command.spawn(); }",
        );
    }

    #[test]
    fn a_module_import_named_like_a_pure_helper_does_not_carry_the_proof() {
        assert_shadowed_helper_is_refused(
            "shadow-module-use",
            "mod inner { use model::helper; fn changed_paths() { let mut command = helper(); command.spawn(); } }",
        );
    }

    #[test]
    fn a_nested_fn_named_like_a_pure_helper_does_not_carry_the_proof() {
        assert_shadowed_helper_is_refused(
            "shadow-nested-fn",
            "fn changed_paths() { fn helper() -> Command { Command::new(\"x\") } let mut command = helper(); command.spawn(); }",
        );
    }

    #[test]
    fn a_helper_in_another_module_does_not_carry_the_proof() {
        assert_shadowed_helper_is_refused(
            "shadow-glob",
            "mod inner { use model::*; fn changed_paths() { let mut command = helper(); command.spawn(); } }",
        );
    }

    #[test]
    fn an_extern_block_in_the_body_does_not_carry_the_proof() {
        assert_shadowed_helper_is_refused(
            "shadow-extern",
            "fn changed_paths() { extern \"C\" { fn helper() -> Command; } let mut command = helper(); command.spawn(); }",
        );
    }

    #[test]
    fn a_cfg_gated_twin_of_the_helper_does_not_carry_the_proof() {
        assert_shadowed_helper_is_refused(
            "shadow-cfg-twin",
            "#[cfg(not(test))] fn helper() -> Command { Command::new(\"x\") }\nfn changed_paths() { let mut command = helper(); command.spawn(); }",
        );
    }

    #[test]
    fn a_helper_that_spawns_itself_does_not_carry_the_proof() {
        let source = "\
fn git_command() -> Command { Command::new(\"git\") }
fn git_at() { let mut command = git_command(); command.spawn(); }
fn changed_paths() { git_at(); let mut command = Command::new(\"x\"); command.spawn(); }
";
        let error = utility_spawn_verdict("spawning-helper", source)
            .expect_err("a helper that spawns is not a pure constructor");
        assert!(error.contains("exclusion predicate"), "{error}");
    }

    /// #921 (hub #6313/#6314): the item reaches the helper by a plain call and
    /// the helper must itself be refused. Each source defines the registered
    /// constructor so only the helper decides the verdict.
    fn assert_helper_is_refused(name: &str, helper: &str, item: &str) {
        let source =
            format!("fn git_command() -> Command {{ Command::new(\"git\") }}\n{helper}\n{item}\n");
        let error = utility_spawn_verdict(name, &source)
            .expect_err("the helper must not carry the utility-spawn proof");
        assert!(error.contains("exclusion predicate"), "{error}");
        assert!(error.contains("proof_ident=git_command"), "{error}");
    }

    const CALLS_HELPER: &str =
        "fn changed_paths() { let mut command = helper(); command.spawn(); }";

    #[test]
    fn a_helper_that_only_names_the_constructor_as_a_path_does_not_carry_the_proof() {
        assert_helper_is_refused(
            "reach-bare-path",
            "fn helper() -> Command { let _ = git_command; Command::new(\"git\") }",
            CALLS_HELPER,
        );
    }

    #[test]
    fn a_helper_that_only_spells_the_constructor_in_a_literal_does_not_carry_the_proof() {
        assert_helper_is_refused(
            "reach-literal",
            "fn helper() -> Command { let s = \"git_command\"; Command::new(\"git\") }",
            CALLS_HELPER,
        );
    }

    #[test]
    fn a_helper_whose_constructor_call_is_a_local_binding_does_not_carry_the_proof() {
        assert_helper_is_refused(
            "reach-shadowed-proof",
            "fn helper() -> Command { let git_command = model_command; git_command() }",
            CALLS_HELPER,
        );
    }

    #[test]
    fn a_shadowed_callee_beside_an_unshadowed_helper_refuses_the_helper_path() {
        assert_helper_is_refused(
            "shadow-beside",
            "fn helper() -> Command { git_command() }",
            "fn changed_paths(other: fn()) { other(); let mut command = helper(); command.spawn(); }",
        );
    }

    #[test]
    fn a_helper_that_opens_a_network_connection_does_not_carry_the_proof() {
        assert_helper_is_refused(
            "helper-tcp",
            "fn helper() -> Command { let _ = TcpStream::connect(\"10.0.0.1:80\"); git_command() }",
            CALLS_HELPER,
        );
    }

    #[test]
    fn a_utility_spawn_that_opens_a_network_connection_itself_is_refused() {
        assert_helper_is_refused(
            "item-tcp",
            "fn unused() {}",
            "fn changed_paths() { let _ = TcpStream::connect(\"10.0.0.1:80\"); let mut command = git_command(); command.spawn(); }",
        );
    }

    /// #922 (hub #6321): every route to a TCP/UDP connect counts, not only a
    /// literal `TcpStream::connect` call, in the item and in its helper.
    fn assert_tcp_item_is_refused(name: &str, prelude: &str, connect: &str) {
        assert_helper_is_refused(
            name,
            prelude,
            &format!(
                "fn changed_paths() {{ {connect} let mut command = git_command(); command.spawn(); }}"
            ),
        );
    }

    #[test]
    fn a_utility_spawn_that_connects_with_connect_timeout_is_refused() {
        assert_tcp_item_is_refused(
            "item-tcp-timeout",
            "fn unused() {}",
            "let _ = std::net::TcpStream::connect_timeout(&address, timeout);",
        );
    }

    #[test]
    fn a_helper_that_connects_with_connect_timeout_does_not_carry_the_proof() {
        assert_helper_is_refused(
            "helper-tcp-timeout",
            "fn helper() -> Command { let _ = TcpStream::connect_timeout(&address, timeout); git_command() }",
            CALLS_HELPER,
        );
    }

    #[test]
    fn a_utility_spawn_that_connects_through_a_renamed_tcp_stream_is_refused() {
        assert_tcp_item_is_refused(
            "item-tcp-use-alias",
            "use std::net::TcpStream as Probe;",
            "let _ = Probe::connect(\"10.0.0.1:80\");",
        );
    }

    #[test]
    fn a_utility_spawn_that_connects_through_a_type_alias_is_refused() {
        assert_tcp_item_is_refused(
            "item-tcp-type-alias",
            "type Probe = tokio::net::TcpStream;",
            "let _ = Probe::connect(\"10.0.0.1:80\");",
        );
    }

    #[test]
    fn a_utility_spawn_that_connects_through_a_body_level_alias_is_refused() {
        assert_tcp_item_is_refused(
            "item-tcp-body-alias",
            "fn unused() {}",
            "use tokio::net::TcpStream as Probe; let _ = Probe::connect(\"10.0.0.1:80\");",
        );
    }

    #[test]
    fn a_utility_spawn_that_passes_the_connect_fn_as_a_value_is_refused() {
        assert_tcp_item_is_refused(
            "item-tcp-fn-value",
            "fn unused() {}",
            "let _ = addresses.iter().map(TcpStream::connect);",
        );
    }

    #[test]
    fn a_utility_spawn_that_connects_a_tokio_tcp_socket_is_refused() {
        assert_tcp_item_is_refused(
            "item-tcp-socket",
            "use tokio::net::TcpSocket;",
            "let socket = TcpSocket::new_v4().unwrap(); let _ = socket.connect(address);",
        );
    }

    #[test]
    fn a_utility_spawn_that_connects_a_chained_tcp_socket_is_refused() {
        assert_tcp_item_is_refused(
            "item-tcp-socket-chain",
            "fn unused() {}",
            "let _ = tokio::net::TcpSocket::new_v6()?.connect(address);",
        );
    }

    #[test]
    fn a_utility_spawn_that_connects_a_udp_socket_is_refused() {
        assert_tcp_item_is_refused(
            "item-udp-socket",
            "fn unused() {}",
            "let socket = tokio::net::UdpSocket::bind(\"0.0.0.0:0\").await?; let _ = socket.connect(address);",
        );
    }

    #[test]
    fn a_utility_spawn_that_connects_a_typed_socket_parameter_is_refused() {
        assert_helper_is_refused(
            "item-tcp-socket-param",
            "fn unused() {}",
            "fn changed_paths(socket: std::net::UdpSocket) { let _ = socket.connect(address); let mut command = git_command(); command.spawn(); }",
        );
    }

    #[test]
    fn a_utility_spawn_that_connects_inside_a_macro_is_refused() {
        assert_tcp_item_is_refused(
            "item-tcp-macro",
            "fn unused() {}",
            "let _ = matches!(TcpStream::connect(\"10.0.0.1:80\"), Ok(_));",
        );
    }

    /// #922: a TCP connect is a discovered sink kind, so an item no registry
    /// row names is refused, and the refusal names the row it needs.
    fn unregistered_tcp_verdict(name: &str, source: &str) -> String {
        let root = fixture(name, source);
        let result = validate_repository(input(&root));
        fs::remove_dir_all(&root).expect("fixture cleanup");
        result.expect_err("an unregistered TCP connect must be refused")
    }

    fn assert_unregistered_tcp_is_refused(name: &str, source: &str) {
        let error = unregistered_tcp_verdict(name, source);
        for expected in [
            "crates/rsid/src/provider.rs:probe: NetworkConnect sink joins 0 contracts",
            "needs a NON_INVOCATIONS row with AllowedExclusionOperation::NetworkProbe",
            "crates/rsid-config/src/model_control/registry.rs",
            "--print-exclusions",
        ] {
            assert!(error.contains(expected), "missing {expected}: {error}");
        }
    }

    #[test]
    fn an_unregistered_network_connect_names_the_registry_row_it_needs() {
        assert_unregistered_tcp_is_refused(
            "tcp-unregistered",
            "async fn probe() { let _ = tokio::net::TcpStream::connect(\"127.0.0.1:1\").await; }\n",
        );
    }

    #[test]
    fn an_unregistered_connect_timeout_is_inventoried() {
        assert_unregistered_tcp_is_refused(
            "tcp-unregistered-timeout",
            "fn probe() { let _ = std::net::TcpStream::connect_timeout(&address, timeout); }\n",
        );
    }

    #[test]
    fn an_unregistered_network_connect_inside_a_macro_is_inventoried() {
        assert_unregistered_tcp_is_refused(
            "tcp-unregistered-macro",
            "async fn probe() -> bool { matches!(tokio::time::timeout(d, tokio::net::TcpStream::connect(\"127.0.0.1:1\")).await, Ok(Ok(_))) }\n",
        );
    }

    #[test]
    fn an_unregistered_network_connect_in_a_method_is_inventoried() {
        let error = unregistered_tcp_verdict(
            "tcp-unregistered-method",
            "struct Client; impl Client { fn probe(&self) { let socket = tokio::net::TcpSocket::new_v4().unwrap(); let _ = socket.connect(address); } }\n",
        );
        assert!(
            error.contains(
                "crates/rsid/src/provider.rs:Client::probe: NetworkConnect sink joins 0 contracts"
            ),
            "{error}"
        );
    }

    /// #929: a `.connect(..)` method call counts whatever flow the receiver
    /// came through (a field, a struct literal, a helper's return value, a
    /// binding hidden in a macro), unless the receiver is proven a
    /// Unix-domain socket (fail closed).
    #[test]
    fn a_connect_on_a_struct_field_socket_is_inventoried() {
        let error = unregistered_tcp_verdict(
            "tcp-field",
            "struct Client { socket: tokio::net::UdpSocket }\n\
             impl Client { async fn probe(&self) { let _ = self.socket.connect(address).await; } }\n",
        );
        assert!(
            error.contains(
                "crates/rsid/src/provider.rs:Client::probe: NetworkConnect sink joins 0 contracts"
            ),
            "{error}"
        );
    }

    #[test]
    fn a_connect_on_a_tuple_field_socket_is_inventoried() {
        let error = unregistered_tcp_verdict(
            "tcp-tuple-field",
            "struct Client(Socket);\n\
             impl Client { fn probe(&self) { let _ = self.0.connect(&address); } }\n",
        );
        assert!(
            error.contains(
                "crates/rsid/src/provider.rs:Client::probe: NetworkConnect sink joins 0 contracts"
            ),
            "{error}"
        );
    }

    #[test]
    fn a_connect_on_a_struct_literal_field_is_inventoried() {
        assert_unregistered_tcp_is_refused(
            "tcp-struct-literal",
            "fn probe() { let _ = Holder { socket: make_socket() }.socket.connect(address); }\n",
        );
    }

    /// #934: a fixture tree of several files under `crates/rsid/src`.
    fn tree_fixture(name: &str, files: &[(&str, &str)]) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "rsi-model-control-validator-unit-{name}-{}",
            uuid::Uuid::new_v4()
        ));
        for (file, source) in files {
            let path = root.join("crates/rsid/src").join(file);
            fs::create_dir_all(path.parent().expect("fixture parent")).expect("fixture directory");
            fs::write(path, source).expect("fixture source");
        }
        root
    }

    fn tree_verdict(
        name: &str,
        files: &[(&str, &str)],
        exclusions: Vec<NonInvocationContract>,
    ) -> Result<ValidationReport, String> {
        let root = tree_fixture(name, files);
        let mut input = input(&root);
        input.exclusions = exclusions;
        let result = validate_repository(input);
        fs::remove_dir_all(&root).expect("fixture cleanup");
        result
    }

    fn assert_cross_file_connect_is_refused(name: &str, files: &[(&str, &str)]) {
        let error = tree_verdict(name, files, Vec::new())
            .expect_err("an associated connect through a cross-file socket alias must be refused");
        assert!(
            error.contains(
                "crates/rsid/src/provider.rs:probe: NetworkConnect sink joins 0 contracts"
            ),
            "{error}"
        );
    }

    /// #934: an associated connect through a socket `type` alias declared in
    /// another file is discovered.
    #[test]
    fn an_associated_connect_through_a_cross_file_type_alias_is_inventoried() {
        assert_cross_file_connect_is_refused(
            "tcp-cross-file-type",
            &[
                ("net.rs", "pub type Stream = tokio::net::TcpStream;\n"),
                (
                    "provider.rs",
                    "async fn probe() { let _ = crate::net::Stream::connect(\"127.0.0.1:1\").await; }\n",
                ),
            ],
        );
    }

    #[test]
    fn an_associated_connect_through_a_cross_file_re_export_is_inventoried() {
        assert_cross_file_connect_is_refused(
            "tcp-cross-file-use",
            &[
                ("net.rs", "pub use std::net::TcpStream as Stream;\n"),
                (
                    "provider.rs",
                    "fn probe() { let _ = net::Stream::connect_timeout(&address, timeout); }\n",
                ),
            ],
        );
    }

    #[test]
    fn an_associated_connect_through_a_chained_cross_file_alias_is_inventoried() {
        assert_cross_file_connect_is_refused(
            "tcp-cross-file-chain",
            &[
                ("a.rs", "pub type Inner = socket2::Socket;\n"),
                ("b.rs", "pub use crate::a::Inner as Stream;\n"),
                (
                    "provider.rs",
                    "fn probe() { let _ = b::Stream::connect(&address); }\n",
                ),
            ],
        );
    }

    #[test]
    fn an_associated_connect_through_a_cross_file_alias_inside_a_macro_is_inventoried() {
        assert_cross_file_connect_is_refused(
            "tcp-cross-file-macro",
            &[
                ("net/mod.rs", "pub type Stream = tokio::net::UdpSocket;\n"),
                (
                    "provider.rs",
                    "async fn probe() -> bool { matches!(net::Stream::connect(\"127.0.0.1:1\").await, Ok(_)) }\n",
                ),
            ],
        );
    }

    #[test]
    fn a_connect_fn_value_through_a_cross_file_alias_is_inventoried() {
        assert_cross_file_connect_is_refused(
            "tcp-cross-file-value",
            &[
                (
                    "net.rs",
                    "mod inner { pub type Stream = tokio::net::TcpStream; }\n",
                ),
                (
                    "provider.rs",
                    "fn probe() { let _ = addresses.iter().map(net::inner::Stream::connect); }\n",
                ),
            ],
        );
    }

    /// #934: the exclusion facts see the same connect discovery does, so a
    /// registered NetworkProbe covers a probe through a cross-file alias.
    #[test]
    fn a_registered_probe_through_a_cross_file_alias_validates() {
        let report = tree_verdict(
            "tcp-cross-file-probe",
            &[
                ("net.rs", "pub type Stream = tokio::net::TcpStream;\n"),
                (
                    "provider.rs",
                    "async fn probe() { let _ = crate::net::Stream::connect(\"127.0.0.1:11434\").await; }\n",
                ),
            ],
            vec![NETWORK_PROBE_ROW],
        )
        .expect("a NetworkProbe row covers the cross-file aliased probe");
        assert!(
            report.inventory.contains(
                &"sink=crates/rsid/src/provider.rs item=probe kind=NetworkConnect count=1"
                    .to_string()
            ),
            "{:?}",
            report.inventory
        );
    }

    /// #934: a workspace type's own associated `connect` (a stdio client, not
    /// a socket) stays uncounted when no file aliases a socket under its name.
    #[test]
    fn an_associated_connect_of_a_non_socket_type_beside_a_socket_alias_validates() {
        let report = tree_verdict(
            "tcp-cross-file-non-socket",
            &[
                ("net.rs", "pub type Stream = tokio::net::TcpStream;\n"),
                (
                    "provider.rs",
                    "pub struct StdioClient;\n\
                     impl StdioClient { pub fn connect() -> Self { StdioClient } }\n\
                     fn probe() { let _ = StdioClient::connect(); }\n",
                ),
            ],
            Vec::new(),
        )
        .expect("a non-socket associated connect is not a network connect");
        assert_eq!(report.inventory, Vec::<String>::new());
    }

    /// #934: a utility spawn that connects through a cross-file alias itself
    /// fails its exclusion predicate.
    #[test]
    fn a_utility_spawn_that_connects_through_a_cross_file_alias_is_refused() {
        let error = tree_verdict(
            "tcp-cross-file-utility",
            &[
                ("net.rs", "pub type Stream = std::net::TcpStream;\n"),
                (
                    "provider.rs",
                    "fn git_command() -> Command { Command::new(\"git\") }\n\
                     fn changed_paths() { let _ = net::Stream::connect(\"10.0.0.1:80\"); let mut command = git_command(); command.spawn(); }\n",
                ),
            ],
            vec![UTILITY_SPAWN_ROW],
        )
        .expect_err("the cross-file connect fails the utility-spawn predicate");
        assert!(error.contains("exclusion predicate"), "{error}");
        assert!(error.contains("network_connect=1"), "{error}");
    }

    /// #934: the proof classifiers resolve paths per file, so a helper that
    /// connects through a cross-file alias is refused by discovery instead:
    /// the helper is itself an unregistered NetworkConnect sink.
    #[test]
    fn a_helper_that_connects_through_a_cross_file_alias_is_refused_by_discovery() {
        let error = tree_verdict(
            "tcp-cross-file-helper",
            &[
                ("net.rs", "pub type Stream = std::net::TcpStream;\n"),
                (
                    "provider.rs",
                    "fn git_command() -> Command { Command::new(\"git\") }\n\
                     fn helper() -> Command { let _ = net::Stream::connect(\"10.0.0.1:80\"); git_command() }\n\
                     fn changed_paths() { let mut command = helper(); command.spawn(); }\n",
                ),
            ],
            vec![UTILITY_SPAWN_ROW],
        )
        .expect_err("the connecting helper must be refused");
        assert!(
            error.contains(
                "crates/rsid/src/provider.rs:helper: NetworkConnect sink joins 0 contracts"
            ),
            "{error}"
        );
    }

    /// #945: a `use X as Y` rename spelled inside a macro's tokens makes `Y`
    /// a socket name for every later connect in the item (fail closed by
    /// name), so a registered probe cannot hide a second connect behind it.
    #[test]
    fn a_probe_with_a_second_connect_through_a_macro_local_rename_is_refused() {
        let error = network_probe_verdict(
            "tcp-macro-rename-two",
            "fn probe() { wrap! { use std::net::TcpStream as Conn; let _ = Conn::connect(\"127.0.0.1:11434\"); let _ = Conn::connect(other); } }\n",
        )
        .expect_err("both connects through the macro-local rename are counted");
        assert!(
            error.contains("exclusion predicate NetworkProbe failed"),
            "{error}"
        );
        assert!(error.contains("network_connect=2"), "{error}");
    }

    #[test]
    fn a_registered_probe_through_a_macro_local_rename_counts_once() {
        let report = network_probe_verdict(
            "tcp-macro-rename-one",
            "fn probe() { wrap! { use std::net::{TcpStream as Conn}; let _ = Conn::connect(\"127.0.0.1:11434\"); } }\n",
        )
        .expect("a NetworkProbe row covers the one macro-local renamed connect");
        assert!(
            report.inventory.contains(
                &"sink=crates/rsid/src/provider.rs item=probe kind=NetworkConnect count=1"
                    .to_string()
            ),
            "{:?}",
            report.inventory
        );
    }

    #[test]
    fn a_connect_in_another_macro_through_a_macro_local_rename_is_inventoried() {
        assert_unregistered_tcp_is_refused(
            "tcp-macro-rename-cross-macro",
            "fn probe() { declare! { use std::net::TcpStream as Conn; } let _ = check!(Conn::connect(address)); }\n",
        );
    }

    #[test]
    fn a_parsed_connect_through_a_macro_local_rename_is_inventoried() {
        assert_unregistered_tcp_is_refused(
            "tcp-macro-rename-parsed",
            "fn probe() { declare! { use tokio::net::UdpSocket as Conn; } let _ = Conn::connect(address); }\n",
        );
    }

    #[test]
    fn a_connect_through_a_macro_local_type_alias_is_inventoried() {
        assert_unregistered_tcp_is_refused(
            "tcp-macro-type-alias",
            "fn probe() { declare! { type Conn = socket2::Socket; } let _ = Conn::connect(&address); }\n",
        );
    }

    #[test]
    fn a_macro_local_rename_of_a_cross_file_alias_is_inventoried() {
        assert_cross_file_connect_is_refused(
            "tcp-macro-rename-cross-file",
            &[
                ("net.rs", "pub type Stream = tokio::net::TcpStream;\n"),
                (
                    "provider.rs",
                    "fn probe() { declare! { use crate::net::Stream as Conn; } let _ = Conn::connect(address); }\n",
                ),
            ],
        );
    }

    /// #6430: the documented over-count. A macro-local rename is matched by
    /// its bare name in the last type segment of any parsed path, so an
    /// unrelated `module_prefix::Conn::connect` beside a rename of `Conn`
    /// counts as a second connect and the registered probe is refused (fail
    /// closed: never a missed connect).
    #[test]
    fn a_parsed_path_sharing_a_macro_local_rename_name_is_over_counted_6430() {
        let error = network_probe_verdict(
            "tcp-macro-rename-over-count",
            "fn probe() { declare! { use std::net::TcpStream as Conn; } let _ = Conn::connect(\"127.0.0.1:11434\"); let _ = module_prefix::Conn::connect(other); }\n",
        )
        .expect_err("the unrelated same-named path counts as a second connect");
        assert!(
            error.contains("exclusion predicate NetworkProbe failed"),
            "{error}"
        );
        assert!(error.contains("network_connect=2"), "{error}");
    }

    /// #6430: why the match is not narrowed to a bare name. A rename a macro
    /// declares inside an inline module of the item is reached through that
    /// module's path, which only the name-wide match counts.
    #[test]
    fn a_connect_through_a_rename_in_an_item_local_module_is_inventoried_6430() {
        assert_unregistered_tcp_is_refused(
            "tcp-macro-rename-inner-mod",
            "fn probe() { mod inner { declare! { pub use std::net::TcpStream as Conn; } } let _ = inner::Conn::connect(address); }\n",
        );
    }

    /// #6430: a macro-local rename shadows a file-level import of the same
    /// name inside the item, so a parsed path whose written head is the
    /// rename counts even though the file alias resolves it elsewhere.
    #[test]
    fn a_macro_local_rename_shadowing_a_file_import_is_inventoried_6430() {
        assert_unregistered_tcp_is_refused(
            "tcp-macro-rename-shadows-file-use",
            "use crate::client::StdioClient as Conn;\n\
             fn probe() { declare! { use std::net::TcpStream as Conn; } let _ = Conn::connect(address); }\n",
        );
    }

    /// #945: a file-level macro that re-exports a socket under a new name is
    /// seen by the workspace alias pre-pass, like a plain `pub use .. as`.
    #[test]
    fn a_connect_through_a_rename_a_file_level_macro_declares_is_inventoried() {
        assert_cross_file_connect_is_refused(
            "tcp-macro-rename-file-level",
            &[
                (
                    "net.rs",
                    "aliases! { pub use std::net::TcpStream as Conn; }\n",
                ),
                (
                    "provider.rs",
                    "fn probe() { let _ = net::Conn::connect(address); }\n",
                ),
            ],
        );
    }

    /// #945: a macro-local rename of a non-socket type, and a cast, name no
    /// socket, so a workspace type's own `connect` stays uncounted.
    #[test]
    fn a_macro_local_rename_of_a_non_socket_type_validates() {
        let report = tree_verdict(
            "tcp-macro-rename-non-socket",
            &[(
                "provider.rs",
                "pub struct StdioClient;\n\
                 impl StdioClient { pub fn connect() -> Self { StdioClient } }\n\
                 fn probe() { declare! { use crate::provider::StdioClient as Conn; let n = width as u32; } let _ = Conn::connect(); }\n",
            )],
            Vec::new(),
        )
        .expect("a renamed non-socket associated connect is not a network connect");
        assert_eq!(report.inventory, Vec::<String>::new());
    }

    /// #945: a glob import creates no alias; it only brings an existing name
    /// into scope. Socket alias names are matched by name across the whole
    /// discovery tree, so a socket alias reached only through `use net::*`
    /// (or through a glob re-export chain) is counted like a named import.
    #[test]
    fn an_associated_connect_through_a_glob_imported_rename_is_inventoried() {
        assert_cross_file_connect_is_refused(
            "tcp-glob-rename",
            &[
                (
                    "net.rs",
                    "pub mod inner { pub use std::net::TcpStream as Conn; }\npub use inner::*;\n",
                ),
                (
                    "provider.rs",
                    "use crate::net::*;\nfn probe() { let _ = Conn::connect(address); }\n",
                ),
            ],
        );
    }

    #[test]
    fn an_associated_connect_through_a_glob_imported_type_alias_chain_is_inventoried() {
        assert_cross_file_connect_is_refused(
            "tcp-glob-type-chain",
            &[
                ("a.rs", "pub type Inner = tokio::net::UdpSocket;\n"),
                ("b.rs", "use crate::a::*;\npub type Conn = Inner;\n"),
                (
                    "provider.rs",
                    "use crate::b::*;\nasync fn probe() { let _ = Conn::connect(address).await; }\n",
                ),
            ],
        );
    }

    #[test]
    fn an_associated_connect_of_a_glob_imported_std_socket_is_inventoried() {
        assert_unregistered_tcp_is_refused(
            "tcp-glob-std",
            "use std::net::*;\nfn probe() { let _ = TcpStream::connect(address); }\n",
        );
    }

    /// #945 documented acceptance: a name declared outside the discovery
    /// tree (another crate) is invisible to the alias pre-pass whether it is
    /// imported by glob or by name, so an external non-socket-named alias of
    /// a socket is not counted. Counting every unknown `X::connect` would
    /// count every client type's own `connect`. No daemon crate imports such
    /// an alias today; a change that closes this flips this assertion.
    #[test]
    fn an_associated_connect_through_an_out_of_tree_glob_name_is_a_documented_limit() {
        let report = tree_verdict(
            "tcp-glob-out-of-tree",
            &[(
                "provider.rs",
                "use other_crate::net::*;\nfn probe() { let _ = Conn::connect(address); }\n",
            )],
            Vec::new(),
        )
        .expect("an out-of-tree name reached by glob is not resolved (documented limit)");
        assert_eq!(report.inventory, Vec::<String>::new());
    }

    #[test]
    fn a_connect_on_a_socket_returned_by_a_helper_is_inventoried() {
        assert_unregistered_tcp_is_refused(
            "tcp-helper-return",
            "fn probe() { let socket = make_socket(); let _ = socket.connect(address); }\n",
        );
    }

    #[test]
    fn a_socket2_connect_timeout_on_a_helper_socket_is_inventoried() {
        assert_unregistered_tcp_is_refused(
            "tcp-helper-connect-timeout",
            "fn probe() { let socket = make_socket(); let _ = socket.connect_timeout(&address, timeout); }\n",
        );
    }

    #[test]
    fn a_connect_on_a_cross_file_aliased_socket_binding_is_inventoried() {
        assert_unregistered_tcp_is_refused(
            "tcp-cross-file-alias-binding",
            "fn probe(socket: crate::net::Stream) { let _ = socket.connect(address); }\n",
        );
    }

    #[test]
    fn a_channel_endpoint_connect_is_inventoried() {
        assert_unregistered_tcp_is_refused(
            "tcp-endpoint",
            "async fn probe() { let _ = Endpoint::from_static(\"http://10.0.0.1:50051\").connect().await; }\n",
        );
    }

    #[test]
    fn a_connect_on_a_binding_declared_inside_a_macro_is_inventoried() {
        assert_unregistered_tcp_is_refused(
            "tcp-macro-binding",
            "fn probe() { run!({ let s = make_socket(); s.connect(address) }); }\n",
        );
    }

    /// #929: a raw-fd connect through libc, nix or rustix is a socket connect.
    #[test]
    fn a_raw_fd_connect_is_inventoried() {
        assert_unregistered_tcp_is_refused(
            "tcp-raw-fd",
            "fn probe() { let _ = unsafe { libc::connect(fd, address, length) }; }\n",
        );
    }

    /// #929: a block's items are visible throughout it, so a `use` written
    /// after its first use still aliases that use.
    #[test]
    fn a_connect_through_a_later_block_use_is_inventoried() {
        assert_unregistered_tcp_is_refused(
            "tcp-late-use",
            "fn probe() { let _ = Probe::connect(\"10.0.0.1:80\"); use std::net::TcpStream as Probe; }\n",
        );
    }

    /// #929 controls: a connect on a receiver proven to be a Unix-domain
    /// socket, and a one-argument `connect_timeout` builder option on an
    /// unproven receiver, are not network connects.
    #[test]
    fn a_proven_unix_socket_method_connect_and_a_builder_option_are_not_network_sinks() {
        let root = fixture(
            "tcp-unix-method-controls",
            "fn local() { let socket = std::os::unix::net::UnixDatagram::unbound().unwrap(); let _ = socket.connect(path); }\n\
             fn param(socket: &tokio::net::UnixDatagram) { let _ = socket.connect(path); }\n\
             fn client() { let _ = builder().connect_timeout(d); }\n",
        );
        let result = validate_repository(input(&root));
        fs::remove_dir_all(&root).expect("fixture cleanup");
        result.expect("none of these shapes is a network connect sink");
    }

    /// #929: the Unix-socket proof is an allowlist, so a look-alike type, an
    /// arbitrary method chain, a binding from a closed inner block, a closure
    /// parameter that shadows it, or a connect written inside macro tokens
    /// does not carry it.
    #[test]
    fn a_look_alike_unix_type_does_not_exempt_a_connect() {
        assert_unregistered_tcp_is_refused(
            "tcp-unix-look-alike",
            "fn probe() { let socket = UnixDatagram::unbound(); let _ = socket.connect(address); }\n",
        );
    }

    #[test]
    fn a_method_chain_off_a_unix_socket_does_not_exempt_a_connect() {
        assert_unregistered_tcp_is_refused(
            "tcp-unix-chain",
            "fn probe() { let socket = std::os::unix::net::UnixStream::connect(path).unwrap().into_network(); let _ = socket.connect(address); }\n",
        );
    }

    #[test]
    fn a_unix_binding_from_a_closed_block_does_not_exempt_a_connect() {
        assert_unregistered_tcp_is_refused(
            "tcp-unix-scope",
            "fn probe(socket: crate::net::Stream) { { let socket = std::os::unix::net::UnixDatagram::unbound().unwrap(); } let _ = socket.connect(address); }\n",
        );
    }

    #[test]
    fn a_closure_parameter_shadowing_a_unix_binding_does_not_exempt_a_connect() {
        assert_unregistered_tcp_is_refused(
            "tcp-unix-closure",
            "fn probe() { let socket = std::os::unix::net::UnixDatagram::unbound().unwrap(); let _ = sockets.iter().map(|socket| socket.connect(address)); }\n",
        );
    }

    #[test]
    fn a_macro_connect_on_a_unix_binding_field_is_inventoried() {
        assert_unregistered_tcp_is_refused(
            "tcp-unix-macro",
            "fn probe() { let socket = std::os::unix::net::UnixDatagram::unbound().unwrap(); run!(holder.socket.connect(address)); }\n",
        );
    }

    /// #935 controls: tokio's `tokio::net::unix` module path, by its full
    /// path, a `use` of the module or a parameter type, proves a Unix socket.
    #[test]
    fn a_unix_socket_through_the_tokio_net_unix_module_is_not_a_network_sink() {
        let root = fixture(
            "tcp-unix-tokio-module",
            "use tokio::net::unix;\n\
             fn full() { let socket = tokio::net::unix::UnixDatagram::unbound().unwrap(); let _ = socket.connect(path); }\n\
             fn aliased() { let socket = unix::UnixDatagram::unbound().unwrap(); let _ = socket.connect(path); }\n\
             fn param(socket: &tokio::net::unix::UnixDatagram) { let _ = socket.connect(path); }\n",
        );
        let result = validate_repository(input(&root));
        fs::remove_dir_all(&root).expect("fixture cleanup");
        result.expect("a tokio::net::unix socket connect is local IPC");
    }

    /// #935 controls: both sockets a std or tokio `pair()` destructures into
    /// are proven Unix sockets, seen through `?`, `.await`, `unwrap` and `_`.
    #[test]
    fn both_sockets_of_a_destructured_unix_pair_are_not_network_sinks() {
        let root = fixture(
            "tcp-unix-pair",
            "fn std_pair() { let (left, right) = std::os::unix::net::UnixDatagram::pair().unwrap(); let _ = left.connect(path); let _ = right.connect(path); }\n\
             async fn tokio_pair() -> std::io::Result<()> { let (left, _) = tokio::net::UnixDatagram::pair()?; let _ = left.connect(path); Ok(()) }\n\
             fn module_pair() { let (left, right) = tokio::net::unix::UnixDatagram::pair().expect(\"pair\"); let _ = right.connect(path); let _ = left.connect(path); }\n",
        );
        let result = validate_repository(input(&root));
        fs::remove_dir_all(&root).expect("fixture cleanup");
        result.expect("a destructured Unix socket pair connect is local IPC");
    }

    /// #935: the pair proof is an allowlist too: a look-alike pair, a method
    /// chain off a pair, a tuple literal, a look-alike tokio module or a
    /// shadowed pair binding does not carry it.
    #[test]
    fn a_look_alike_unix_pair_does_not_exempt_a_connect() {
        assert_unregistered_tcp_is_refused(
            "tcp-unix-pair-look-alike",
            "fn probe() { let (left, right) = UnixDatagram::pair().unwrap(); let _ = right.connect(address); }\n",
        );
    }

    #[test]
    fn a_method_chain_off_a_unix_pair_does_not_exempt_a_connect() {
        assert_unregistered_tcp_is_refused(
            "tcp-unix-pair-chain",
            "fn probe() { let (left, right) = std::os::unix::net::UnixDatagram::pair().unwrap().into_network(); let _ = right.connect(address); }\n",
        );
    }

    #[test]
    fn a_tuple_literal_beside_a_unix_socket_does_not_exempt_a_connect() {
        assert_unregistered_tcp_is_refused(
            "tcp-unix-pair-tuple",
            "fn probe() { let (left, right) = (std::os::unix::net::UnixDatagram::unbound().unwrap(), make_socket()); let _ = right.connect(address); }\n",
        );
    }

    #[test]
    fn a_look_alike_tokio_unix_module_does_not_exempt_a_connect() {
        assert_unregistered_tcp_is_refused(
            "tcp-unix-module-look-alike",
            "fn probe() { let socket = tokio::net::unix::pipe::UnixDatagram::unbound().unwrap(); let _ = socket.connect(address); }\n",
        );
    }

    #[test]
    fn a_shadowed_unix_pair_binding_does_not_exempt_a_connect() {
        assert_unregistered_tcp_is_refused(
            "tcp-unix-pair-shadow",
            "fn probe() { let (left, right) = std::os::unix::net::UnixDatagram::pair().unwrap(); let right = make_socket(); let _ = right.connect(address); }\n",
        );
    }

    /// #929: a registered probe that connects a field-held socket validates.
    #[test]
    fn a_registered_tcp_probe_on_a_field_socket_validates() {
        network_probe_verdict(
            "tcp-probe-field",
            "fn probe(holder: &Holder) { let _ = holder.socket.connect(\"127.0.0.1:11434\"); }\n",
        )
        .expect("a NetworkProbe row covers the field-held socket connect");
    }

    const NETWORK_PROBE_ROW: NonInvocationContract = NonInvocationContract {
        id: "fixture_network_probe",
        path: "crates/rsid/src/provider.rs",
        item: "probe",
        allowed_operation: AllowedExclusionOperation::NetworkProbe,
        proof_ident: "127.0.0.1:11434",
        occurrences: 1,
    };

    fn network_probe_verdict(name: &str, source: &str) -> Result<ValidationReport, String> {
        let root = fixture(name, source);
        let mut input = input(&root);
        input.exclusions = vec![NETWORK_PROBE_ROW];
        let result = validate_repository(input);
        fs::remove_dir_all(&root).expect("fixture cleanup");
        result
    }

    #[test]
    fn a_registered_tcp_probe_inside_a_macro_validates() {
        let report = network_probe_verdict(
            "tcp-probe-macro",
            "async fn probe() -> bool { matches!(tokio::time::timeout(d, tokio::net::TcpStream::connect(\"127.0.0.1:11434\")).await, Ok(Ok(_))) }\n",
        )
        .expect("a NetworkProbe row covers the macro-wrapped probe");
        assert!(
            report.inventory.contains(
                &"sink=crates/rsid/src/provider.rs item=probe kind=NetworkConnect count=1"
                    .to_string()
            ),
            "{:?}",
            report.inventory
        );
    }

    #[test]
    fn a_tcp_probe_with_a_second_connect_is_refused() {
        let error = network_probe_verdict(
            "tcp-probe-two",
            "async fn probe() { let _ = tokio::net::TcpStream::connect(\"127.0.0.1:11434\").await; let _ = std::net::TcpStream::connect_timeout(&other, d); }\n",
        )
        .expect_err("a NetworkProbe row allows exactly its registered connects");
        assert!(
            error.contains("exclusion predicate NetworkProbe failed"),
            "{error}"
        );
        assert!(error.contains("network_connect=2"), "{error}");
    }

    /// #922: a TCP connect is never an admitted model execution, so a
    /// boundary row cannot cover one.
    #[test]
    fn a_network_connect_boundary_row_is_refused() {
        let root = fixture(
            "tcp-boundary",
            "async fn probe() { let _ = tokio::net::TcpStream::connect(\"127.0.0.1:1\").await; }\n",
        );
        let mut input = input(&root);
        input.boundaries = vec![ExecutionBoundaryContract {
            id: "fixture_tcp_boundary",
            path: "crates/rsid/src/provider.rs",
            item: "probe",
            capability_type: "ModelExecutionCapability",
            capability_ident: "execution",
            primitive_kind: PrimitiveKind::NetworkConnect,
            consumption: CapabilityConsumption::BindHttpSend,
            runtime_route: registry::RuntimeExecutionRoute::LocalOpenAiCompatibleHttp,
            occurrences: 1,
        }];
        let result = validate_repository(input);
        fs::remove_dir_all(&root).expect("fixture cleanup");
        let error = result.expect_err("a NetworkConnect boundary row must be refused");
        assert!(
            error.contains("probe: NetworkConnect is not a model execution primitive"),
            "{error}"
        );
    }

    /// Controls: a Unix-domain connect and an HTTP client builder's
    /// `connect_timeout` option open no TCP connection the validator counts.
    #[test]
    fn a_unix_socket_connect_and_a_client_connect_timeout_option_are_not_tcp_sinks() {
        let root = fixture(
            "tcp-controls",
            "async fn local() { let _ = tokio::net::UnixStream::connect(path).await; }\n\
             fn client() -> Client { reqwest::Client::builder().connect_timeout(d).build().unwrap() }\n",
        );
        let result = validate_repository(input(&root));
        fs::remove_dir_all(&root).expect("fixture cleanup");
        result.expect("neither shape is a TCP connect sink");
    }

    #[test]
    fn a_direct_proof_needs_the_whole_identifier_not_a_substring() {
        assert_helper_is_refused(
            "direct-substring",
            "fn git_command_v2() -> Command { Command::new(\"git\") }",
            "fn changed_paths() { let mut command = git_command_v2(); command.spawn(); }",
        );
    }

    #[test]
    fn an_unregistered_cli_spawn_names_the_registry_row_it_needs() {
        let root = fixture("spawn", "fn run() { Command::new(\"git\").spawn(); }\n");
        let result = validate_repository(input(&root));
        fs::remove_dir_all(&root).expect("fixture cleanup");
        let error = result.expect_err("an unregistered spawn must be refused");
        assert!(error.contains("CliSpawn sink joins 0 contracts"), "{error}");
        assert!(
            error.contains("crates/rsid-config/src/model_control/registry.rs"),
            "{error}"
        );
    }

    /// #923 (hub #6320): the direct arm refuses a proof the item calls when
    /// the item itself binds or imports that name, so the call cannot reach
    /// the registered constructor.
    fn assert_shadowed_direct_proof_is_refused(name: &str, item: &str) {
        let error = utility_spawn_verdict(name, item)
            .expect_err("a shadowed direct proof must not carry the utility-spawn proof");
        assert!(error.contains("proof=false"), "{error}");
        assert!(error.contains("proof_ident=git_command"), "{error}");
    }

    #[test]
    fn a_let_binding_named_like_the_direct_constructor_does_not_carry_the_proof() {
        assert_shadowed_direct_proof_is_refused(
            "direct-shadow-let",
            "fn changed_paths() { let git_command = model_command; let mut command = git_command(); command.spawn(); }",
        );
    }

    #[test]
    fn a_parenthesised_call_of_a_shadowed_direct_constructor_does_not_carry_the_proof() {
        assert_shadowed_direct_proof_is_refused(
            "direct-shadow-paren",
            "fn changed_paths() { let git_command = model_command; let mut command = (git_command)(); command.spawn(); }",
        );
    }

    #[test]
    fn a_fn_typed_parameter_named_like_the_direct_constructor_does_not_carry_the_proof() {
        assert_shadowed_direct_proof_is_refused(
            "direct-shadow-param",
            "fn changed_paths(git_command: fn() -> Command) { let mut command = git_command(); command.spawn(); }",
        );
    }

    #[test]
    fn a_nested_fn_named_like_the_direct_constructor_does_not_carry_the_proof() {
        assert_shadowed_direct_proof_is_refused(
            "direct-shadow-nested-fn",
            "fn git_command() -> Command { Command::new(\"git\") }\nfn changed_paths() { fn git_command() -> Command { model_command() } let mut command = git_command(); command.spawn(); }",
        );
    }

    #[test]
    fn an_imported_alias_named_like_the_direct_constructor_does_not_carry_the_proof() {
        assert_shadowed_direct_proof_is_refused(
            "direct-shadow-use-alias",
            "fn changed_paths() { use model::claude_command as git_command; let mut command = git_command(); command.spawn(); }",
        );
    }

    /// #923: a proof that is the spawned binding itself (the `compiler_program`
    /// shape of the real tree) is not a constructor call, so the shadow guard
    /// leaves it as it was.
    #[test]
    fn a_direct_proof_that_names_the_spawned_binding_still_validates() {
        utility_spawn_verdict(
            "direct-binding",
            "fn changed_paths() { let mut git_command = Command::new(\"git\"); git_command.spawn(); }",
        )
        .expect("a binding-style proof keeps validating");
    }

    /// #927 (hub #6343 follow-up 1): a closure parameter, `if let`, `match` or
    /// `for` binding named like the direct constructor shadows it. Each source
    /// also defines the pure module-level constructor, so only the shadow
    /// guard decides the verdict.
    fn assert_shadowed_direct_proof_beside_constructor_is_refused(name: &str, item: &str) {
        assert_shadowed_direct_proof_is_refused(
            name,
            &format!("fn git_command() -> Command {{ Command::new(\"git\") }}\n{item}\n"),
        );
    }

    #[test]
    fn a_closure_parameter_named_like_the_direct_constructor_does_not_carry_the_proof() {
        assert_shadowed_direct_proof_beside_constructor_is_refused(
            "direct-shadow-closure",
            "fn changed_paths() { let run = |git_command: fn() -> Command| { let mut command = git_command(); command.spawn(); }; run(model_command); }",
        );
    }

    #[test]
    fn an_if_let_binding_named_like_the_direct_constructor_does_not_carry_the_proof() {
        assert_shadowed_direct_proof_beside_constructor_is_refused(
            "direct-shadow-if-let",
            "fn changed_paths() { if let Some(git_command) = pick() { let mut command = git_command(); command.spawn(); } }",
        );
    }

    #[test]
    fn a_match_binding_named_like_the_direct_constructor_does_not_carry_the_proof() {
        assert_shadowed_direct_proof_beside_constructor_is_refused(
            "direct-shadow-match",
            "fn changed_paths() { match pick() { Some(git_command) => { let mut command = git_command(); command.spawn(); } None => {} } }",
        );
    }

    #[test]
    fn a_for_binding_named_like_the_direct_constructor_does_not_carry_the_proof() {
        assert_shadowed_direct_proof_beside_constructor_is_refused(
            "direct-shadow-for",
            "fn changed_paths() { for git_command in [model_command] { let mut command = git_command(); command.spawn(); } }",
        );
    }

    /// #927: when the item calls the direct proof (`git_command()`), the
    /// called constructor's own body is read too. It must be the one
    /// unconditional fn of that name in the item's module and build a value
    /// only, as on the helper path.
    fn assert_impure_direct_constructor_is_refused(name: &str, constructor: &str) {
        let source = format!(
            "{constructor}\n\
             fn changed_paths() {{ let mut command = git_command(); command.spawn(); }}\n"
        );
        let error = utility_spawn_verdict(name, &source)
            .expect_err("an impure or unresolved direct constructor must not carry the proof");
        assert!(error.contains("proof=false"), "{error}");
        assert!(error.contains("proof_ident=git_command"), "{error}");
    }

    #[test]
    fn a_direct_constructor_that_names_a_model_executable_does_not_carry_the_proof() {
        assert_impure_direct_constructor_is_refused(
            "direct-constructor-model-executable",
            "fn git_command() -> Command { Command::new(\"claude\") }",
        );
    }

    #[test]
    fn a_direct_constructor_that_names_a_model_endpoint_does_not_carry_the_proof() {
        assert_impure_direct_constructor_is_refused(
            "direct-constructor-model-endpoint",
            "fn git_command() -> Command { let mut command = Command::new(\"git\"); command.arg(\"https://api.anthropic.com/v1/messages\"); command }",
        );
    }

    #[test]
    fn a_direct_constructor_that_opens_a_network_connection_does_not_carry_the_proof() {
        assert_impure_direct_constructor_is_refused(
            "direct-constructor-tcp",
            "fn git_command() -> Command { let _probe = TcpStream::connect_timeout(&address, timeout); Command::new(\"git\") }",
        );
    }

    #[test]
    fn a_direct_constructor_the_file_does_not_define_does_not_carry_the_proof() {
        assert_impure_direct_constructor_is_refused("direct-constructor-missing", "fn unused() {}");
    }

    #[test]
    fn a_direct_constructor_reached_only_through_a_module_glob_does_not_carry_the_proof() {
        assert_impure_direct_constructor_is_refused("direct-constructor-glob", "use model::*;");
    }

    #[test]
    fn a_direct_constructor_in_another_module_does_not_carry_the_proof() {
        assert_impure_direct_constructor_is_refused(
            "direct-constructor-other-module",
            "mod inner { pub fn git_command() -> Command { Command::new(\"git\") } }",
        );
    }

    #[test]
    fn a_cfg_gated_twin_of_the_direct_constructor_does_not_carry_the_proof() {
        assert_impure_direct_constructor_is_refused(
            "direct-constructor-cfg-twin",
            "fn git_command() -> Command { Command::new(\"git\") }\n#[cfg(not(test))] fn git_command() -> Command { Command::new(\"claude\") }",
        );
    }

    /// #927: macro tokens are recorded as proofs, so a call of the direct
    /// constructor written inside a macro carries the proof. It must then be
    /// checked like a plain call: shadow guard and constructor body.
    #[test]
    fn a_macro_wrapped_call_of_an_impure_direct_constructor_does_not_carry_the_proof() {
        let error = utility_spawn_verdict(
            "direct-constructor-macro-impure",
            "fn git_command() -> Command { Command::new(\"claude\") }\n\
             fn changed_paths() { let mut command = wrap!(git_command()); command.spawn(); }\n",
        )
        .expect_err("a macro-wrapped call of an impure constructor must not carry the proof");
        assert!(error.contains("proof=false"), "{error}");
    }

    #[test]
    fn a_macro_wrapped_call_of_a_shadowed_direct_constructor_does_not_carry_the_proof() {
        assert_shadowed_direct_proof_beside_constructor_is_refused(
            "direct-shadow-macro",
            "fn changed_paths() { let git_command = model_command; let mut command = wrap!(git_command()); command.spawn(); }",
        );
    }

    /// Fail closed: every ident inside a macro is in the shadow set (a macro
    /// can bind the name), so even a pure constructor called only from inside
    /// a macro does not carry the direct proof.
    #[test]
    fn a_macro_wrapped_call_of_the_pure_direct_constructor_does_not_carry_the_proof() {
        assert_shadowed_direct_proof_beside_constructor_is_refused(
            "direct-constructor-macro-pure",
            "fn changed_paths() { let mut command = wrap!(git_command()); command.spawn(); }",
        );
    }

    #[test]
    fn a_macro_wrapped_parenthesised_call_of_the_direct_constructor_does_not_carry_the_proof() {
        assert_shadowed_direct_proof_beside_constructor_is_refused(
            "direct-constructor-macro-paren",
            "fn changed_paths() { let mut command = wrap!((git_command)()); command.spawn(); }",
        );
    }

    #[test]
    fn a_macro_that_aliases_the_direct_constructor_does_not_carry_the_proof() {
        assert_shadowed_direct_proof_beside_constructor_is_refused(
            "direct-constructor-macro-alias",
            "fn changed_paths() { let mut command = wrap!(let f = git_command; f()); command.spawn(); }",
        );
    }

    /// #927: the proof recorder tokenizes `r#git_command` to `git_command`, so
    /// a raw-ident call or binding must count as that name too.
    #[test]
    fn a_raw_ident_binding_named_like_the_direct_constructor_does_not_carry_the_proof() {
        assert_shadowed_direct_proof_beside_constructor_is_refused(
            "direct-shadow-raw-ident",
            "fn changed_paths() { let r#git_command = model_command; let mut command = r#git_command(); command.spawn(); }",
        );
    }

    /// #927 control, the real `repo_guard_call::run_guard` shape: a
    /// binding-style proof (the `exe` parameter) used as a method receiver
    /// inside a macro (`format!("{}", exe.display())`) is a use of the
    /// binding, not a call of a constructor.
    #[test]
    fn a_macro_method_call_on_a_bound_proof_binding_still_validates() {
        utility_spawn_verdict(
            "direct-binding-macro-receiver",
            "fn changed_paths(git_command: &Path) { let mut command = Command::new(git_command); log!(\"start {}\", git_command.display()); command.spawn(); }\n",
        )
        .expect("a macro use of a bound proof binding keeps the binding-style proof");
    }

    /// The receiver exception needs the item's own binding: with none, the
    /// name resolves to the module fn, and `git_command.clone()()` calls it.
    #[test]
    fn a_macro_method_call_on_an_unbound_impure_direct_constructor_does_not_carry_the_proof() {
        let error = utility_spawn_verdict(
            "direct-constructor-macro-receiver",
            "fn git_command() -> Command { Command::new(\"claude\") }\n\
             fn changed_paths() { let mut command = wrap!(git_command.clone()()); command.spawn(); }\n",
        )
        .expect_err("a macro receiver use of an unbound impure constructor must not carry the proof");
        assert!(error.contains("proof=false"), "{error}");
    }

    /// A binding in an unrelated nested scope does not cover a macro outside
    /// it: when the module defines a fn of that name, a skipped receiver use
    /// still requires that fn to be pure.
    #[test]
    fn a_nested_binding_does_not_exempt_a_macro_receiver_call_of_an_impure_module_fn() {
        let error = utility_spawn_verdict(
            "direct-constructor-macro-receiver-nested",
            "fn git_command() -> Command { Command::new(\"claude\") }\n\
             fn changed_paths() { if ready() { let git_command = 1; } let mut command = wrap!(git_command.clone()()); command.spawn(); }\n",
        )
        .expect_err("a nested binding must not exempt a receiver call of an impure module fn");
        assert!(error.contains("proof=false"), "{error}");
    }

    #[test]
    fn a_raw_ident_call_of_an_impure_direct_constructor_does_not_carry_the_proof() {
        let error = utility_spawn_verdict(
            "direct-constructor-raw-impure",
            "fn git_command() -> Command { Command::new(\"claude\") }\n\
             fn changed_paths() { let mut command = r#git_command(); command.spawn(); }\n",
        )
        .expect_err("a raw-ident call of an impure constructor must not carry the proof");
        assert!(error.contains("proof=false"), "{error}");
    }

    /// #927 control, the real-tree shape: a constructor with parameters and
    /// its own pure callees (`rolling_queue::git_command(fence)`). #932: those
    /// callees are read too, so the fixture defines them as the real file does.
    #[test]
    fn a_direct_constructor_with_parameters_and_pure_callees_validates() {
        utility_spawn_verdict(
            "direct-constructor-params",
            "fn git_program() -> OsString { OsString::from(\"git\") }\n\
             fn inherited_git_env() -> Vec<(OsString, OsString)> { Vec::new() }\n\
             fn git_command(fence: Option<&Fence>) -> Command { let mut command = Command::new(match fence { Some(fence) => fence.program(), None => git_program() }); command.env_clear().envs(inherited_git_env()); command }\n\
             fn changed_paths() { let mut command = git_command(None); command.spawn(); }\n",
        )
        .expect("a pure constructor with parameters keeps the direct proof");
    }

    /// #932 (hub #6365 item 2): a generic direct constructor is refused. What
    /// it does depends on the type its caller picks (here the closure it calls
    /// with the command), which the validator does not read. The real bounded
    /// capture seam (`capture_bounded_with_spawn_and_stdin`) is therefore no
    /// proof; its row proves the spawned `command` parameter instead.
    #[test]
    fn a_generic_spawn_seam_that_calls_the_item_closure_does_not_carry_the_proof() {
        let error = utility_spawn_verdict(
            "direct-constructor-seam",
            "fn git_command<F: FnOnce(Command) -> Child>(mut command: Command, spawn: F) -> Output { command.stdout(Stdio::piped()); let child = spawn(command); child.wait_with_output() }\n\
             fn changed_paths() { git_command(Command::new(\"git\"), |mut command| command.spawn()); }\n",
        )
        .expect_err("a generic seam must not carry the direct proof");
        assert!(error.contains("proof=false"), "{error}");
    }

    /// #927 (hub #6344 follow-up 4): `cfg_attr` never gates an item by itself
    /// (with its predicate false the attributes vanish and the item compiles),
    /// so an item that carries only a test `cfg_attr` stays production and is
    /// found as the exclusion item.
    #[test]
    fn a_test_cfg_attr_does_not_hide_the_exclusion_item() {
        utility_spawn_verdict(
            "cfg-attr-test-item",
            "fn git_command() -> Command { Command::new(\"git\") }\n\
             #[cfg_attr(test, allow(dead_code))] fn changed_paths() { let mut command = git_command(); command.spawn(); }\n",
        )
        .expect("an item with a test cfg_attr is production and keeps its proof");
    }

    /// #923 (hub #6322): the helper path also reads the registered
    /// constructor's own body; a model sink or an unresolved constructor there
    /// is refused. Each source uses the `git_at` helper of `HELPER_CONSTRUCTOR`.
    fn assert_impure_constructor_is_refused(name: &str, constructor: &str) {
        let source = format!(
            "{constructor}\n\
             fn git_at() -> Command {{ git_command() }}\n\
             fn changed_paths() {{ let mut command = git_at(); command.spawn(); }}\n"
        );
        let error = utility_spawn_verdict(name, &source)
            .expect_err("an impure or unresolved constructor must not carry the proof");
        assert!(error.contains("exclusion predicate"), "{error}");
        assert!(error.contains("proof_ident=git_command"), "{error}");
    }

    #[test]
    fn a_constructor_that_names_a_model_executable_does_not_carry_the_helper_proof() {
        assert_impure_constructor_is_refused(
            "constructor-model-executable",
            "fn git_command() -> Command { Command::new(\"claude\") }",
        );
    }

    #[test]
    fn a_constructor_that_opens_a_network_connection_does_not_carry_the_helper_proof() {
        assert_impure_constructor_is_refused(
            "constructor-tcp",
            "fn git_command() -> Command { let _probe = TcpStream::connect(\"127.0.0.1:11434\"); Command::new(\"git\") }",
        );
    }

    /// #923: a spawn or post inside the constructor is a sink of its own; the
    /// sink scan refuses it before the proof is read (it needs its own row),
    /// and the constructor purity check is the second line behind it.
    fn assert_constructor_sink_is_refused(name: &str, constructor: &str, kind: &str) {
        let source = format!(
            "{constructor}\n\
             fn git_at() -> Command {{ git_command() }}\n\
             fn changed_paths() {{ let mut command = git_at(); command.spawn(); }}\n"
        );
        let error = utility_spawn_verdict(name, &source)
            .expect_err("a sink inside the constructor must be refused");
        assert!(
            error.contains(&format!("git_command: {kind} sink joins 0 contracts")),
            "{error}"
        );
    }

    #[test]
    fn a_constructor_that_spawns_is_refused_as_its_own_sink() {
        assert_constructor_sink_is_refused(
            "constructor-spawn",
            "fn git_command() -> Command { let mut inner = Command::new(\"git\"); inner.spawn(); Command::new(\"git\") }",
            "CliSpawn",
        );
    }

    #[test]
    fn a_constructor_that_posts_to_a_model_endpoint_is_refused_as_its_own_sink() {
        assert_constructor_sink_is_refused(
            "constructor-post",
            "fn git_command() -> Command { client.post(\"https://api.anthropic.com/v1/messages\").send(); Command::new(\"git\") }",
            "HttpPost",
        );
    }

    #[test]
    fn a_cfg_gated_twin_of_the_constructor_does_not_carry_the_helper_proof() {
        assert_impure_constructor_is_refused(
            "constructor-cfg-twin",
            "fn git_command() -> Command { Command::new(\"git\") }\n#[cfg(not(test))] fn git_command() -> Command { model_command() }",
        );
    }

    #[test]
    fn a_constructor_reached_only_through_a_module_glob_does_not_carry_the_helper_proof() {
        assert_impure_constructor_is_refused("constructor-glob", "use model::*;");
    }

    /// #920: only a cfg that requires `test` hides an item. A
    /// `cfg(not(test))` item compiles in production, so the validator must see
    /// it as the exclusion item, count it as a twin and inventory its sinks.
    fn gated_exclusion(cfg: &str) -> String {
        format!(
            "fn git_command() -> Command {{ Command::new(\"git\") }}\n\
             #[cfg({cfg})] fn changed_paths() {{ let mut command = git_command(); command.spawn(); }}\n"
        )
    }

    #[test]
    fn a_not_test_gated_exclusion_item_is_found() {
        utility_spawn_verdict("cfg-not-test-item", &gated_exclusion("not(test)"))
            .expect("a cfg(not(test)) item compiles in production and is the exclusion item");
    }

    #[test]
    fn an_any_not_test_gated_exclusion_item_is_found() {
        utility_spawn_verdict(
            "cfg-any-not-test-item",
            &gated_exclusion("any(unix, not(test))"),
        )
        .expect("a cfg(any(.., not(test))) item can compile in production");
    }

    #[test]
    fn a_feature_named_like_test_does_not_hide_the_exclusion_item() {
        utility_spawn_verdict("cfg-attest-item", &gated_exclusion("feature = \"attest\""))
            .expect("a feature whose name contains test is not cfg(test)");
    }

    #[test]
    fn a_not_test_twin_of_the_exclusion_item_breaks_uniqueness() {
        let source = format!(
            "{DIRECT_CONSTRUCTOR}#[cfg(not(test))] fn changed_paths() {{ let mut command = git_command(); command.spawn(); }}\n"
        );
        let error = utility_spawn_verdict("cfg-not-test-twin", &source)
            .expect_err("a production twin of the exclusion item must be counted");
        assert!(
            error.contains("changed_paths: expected exactly one exclusion AST item, found 2"),
            "{error}"
        );
    }

    // #1655: complementary unix/not(unix) and target_os/not(target_os) pairs validate when the fallback twin matches signature/visibility and is a pure stub.
    #[test]
    fn a_complementary_platform_cfg_stub_twin_validates_1655() {
        let unix_pair = "\
fn git_command() -> Command { Command::new(\"git\") }
#[cfg(unix)]
fn changed_paths(repo: &Path) -> Result<(), &'static str> { let mut command = git_command(); let _ = command.spawn(); Ok(()) }
#[cfg(not(unix))]
fn changed_paths(_repo: &Path) -> Result<(), &'static str> { Err(\"requires unix\") }
";
        utility_spawn_verdict("platform-cfg-unix-stub", unix_pair)
            .expect("a sink-free not(unix) stub twin keeps the unix exclusion valid");

        let reversed_target_os = "\
fn git_command() -> Command { Command::new(\"git\") }
#[cfg(not(target_os = \"macos\"))]
fn changed_paths() -> Result<(), &'static str> { return Err(\"requires macos\"); }
#[cfg(target_os = \"macos\")]
fn changed_paths() -> Result<(), &'static str> { let mut command = git_command(); let _ = command.spawn(); Ok(()) }
";
        utility_spawn_verdict("platform-cfg-target-os-stub", reversed_target_os)
            .expect("stub-first target_os/not(target_os) pair validates");

        let pure_error_helper = "\
enum StubError { Unsupported(String) }
fn stub_err(detail: impl Into<String>) -> StubError { StubError::Unsupported(detail.into()) }
fn git_command() -> Command { Command::new(\"git\") }
#[cfg(unix)]
fn changed_paths(arg: &Path) -> Result<(), StubError> { let mut command = git_command(); let _ = command.spawn(); Ok(()) }
#[cfg(not(unix))]
fn changed_paths(_arg: &Path) -> Result<(), StubError> { Err(stub_err(\"requires unix\")) }
";
        utility_spawn_verdict("platform-cfg-error-helper-stub", pure_error_helper)
            .expect("a same-file pure error-constructor helper stub validates");

        let ok_none_pair = "\
fn git_command() -> Command { Command::new(\"git\") }
#[cfg(unix)]
fn changed_paths() -> Result<Option<()>, &'static str> { let mut command = git_command(); let _ = command.spawn(); Ok(Some(())) }
#[cfg(not(unix))]
fn changed_paths() -> Result<Option<()>, &'static str> { Ok(None) }
";
        utility_spawn_verdict("platform-cfg-ok-none-stub", ok_none_pair)
            .expect("an immediate Ok(None) stub twin validates");
    }

    // #1655: platform cfg pairing must fail closed on impure stubs, non-platform cfgs, non-complementary pairs, and cfg_attr.
    #[test]
    fn impure_or_non_complementary_cfg_twins_are_refused_1655() {
        let cases = [
            (
                "impure-stub-spawn",
                "\
fn git_command() -> Command { Command::new(\"git\") }
#[cfg(unix)]
fn changed_paths() -> Result<(), &'static str> { let mut command = git_command(); let _ = command.spawn(); Ok(()) }
#[cfg(not(unix))]
fn changed_paths() -> Result<(), &'static str> { let mut command = Command::new(\"claude\"); let _ = command.spawn(); Err(\"x\") }
",
            ),
            (
                "impure-stub-model-literal",
                "\
fn git_command() -> Command { Command::new(\"git\") }
#[cfg(unix)]
fn changed_paths() -> Result<(), &'static str> { let mut command = git_command(); let _ = command.spawn(); Ok(()) }
#[cfg(not(unix))]
fn changed_paths() -> Result<(), &'static str> { Err(\"claude\") }
",
            ),
            (
                "impure-stub-macro-sink",
                "\
fn git_command() -> Command { Command::new(\"git\") }
#[cfg(unix)]
fn changed_paths() -> Result<(), &'static str> { let mut command = git_command(); let _ = command.spawn(); Ok(()) }
#[cfg(not(unix))]
fn changed_paths() -> Result<(), &'static str> { wrap!(cmd.spawn()); Err(\"x\") }
",
            ),
            (
                "non-platform-feature-pair",
                "\
fn git_command() -> Command { Command::new(\"git\") }
#[cfg(feature = \"alt\")]
fn changed_paths() -> Result<(), &'static str> { let mut command = git_command(); let _ = command.spawn(); Ok(()) }
#[cfg(not(feature = \"alt\"))]
fn changed_paths() -> Result<(), &'static str> { Err(\"alt\") }
",
            ),
            (
                "non-complementary-unix-windows",
                "\
fn git_command() -> Command { Command::new(\"git\") }
#[cfg(unix)]
fn changed_paths() -> Result<(), &'static str> { let mut command = git_command(); let _ = command.spawn(); Ok(()) }
#[cfg(windows)]
fn changed_paths() -> Result<(), &'static str> { Err(\"windows\") }
",
            ),
            (
                "different-modules",
                "\
fn git_command() -> Command { Command::new(\"git\") }
#[cfg(unix)]
fn changed_paths() -> Result<(), &'static str> { let mut command = git_command(); let _ = command.spawn(); Ok(()) }
mod inner {
    #[cfg(not(unix))]
    fn changed_paths() -> Result<(), &'static str> { Err(\"requires unix\") }
}
",
            ),
            (
                "cfg-attr-disqualifies-pair",
                "\
fn git_command() -> Command { Command::new(\"git\") }
#[cfg(unix)]
#[cfg_attr(test, allow(dead_code))]
fn changed_paths() -> Result<(), &'static str> { let mut command = git_command(); let _ = command.spawn(); Ok(()) }
#[cfg(not(unix))]
fn changed_paths() -> Result<(), &'static str> { Err(\"requires unix\") }
",
            ),
            (
                "both-stubs",
                "\
fn git_command() -> Command { Command::new(\"git\") }
#[cfg(unix)]
fn changed_paths() -> Result<(), &'static str> { Err(\"a\") }
#[cfg(not(unix))]
fn changed_paths() -> Result<(), &'static str> { Err(\"b\") }
",
            ),
        ];
        for (name, source) in cases {
            let error = utility_spawn_verdict(name, source)
                .expect_err("impure or non-complementary cfg twin must be refused");
            assert!(
                error.contains("changed_paths: expected exactly one exclusion AST item, found 2"),
                "{name}: {error}"
            );
        }
    }

    // #1655: UFCS std/tokio/bare Command::{spawn,output,status} must be discovered repository-wide and rejected in cfg twins.
    #[test]
    fn ufcs_command_sinks_are_discovered_and_refused_in_twins_1655() {
        let discovery_cases = [
            (
                "std-ufcs-spawn",
                "fn sneaky(cmd: &mut std::process::Command) { let _ = std::process::Command::spawn(cmd); }\n",
            ),
            (
                "std-ufcs-output",
                "fn sneaky(cmd: &mut std::process::Command) { let _ = std::process::Command::output(cmd); }\n",
            ),
            (
                "std-ufcs-status",
                "fn sneaky(cmd: &mut std::process::Command) { let _ = std::process::Command::status(cmd); }\n",
            ),
            (
                "tokio-ufcs-output",
                "async fn sneaky(cmd: &mut tokio::process::Command) { let _ = tokio::process::Command::output(cmd).await; }\n",
            ),
            (
                "tokio-ufcs-status",
                "async fn sneaky(cmd: &mut tokio::process::Command) { let _ = tokio::process::Command::status(cmd).await; }\n",
            ),
            (
                "imported-std-command-output",
                "use std::process::Command;\nfn sneaky(cmd: &mut Command) { let _ = Command::output(cmd); }\n",
            ),
            (
                "imported-tokio-command-status",
                "use tokio::process::Command;\nasync fn sneaky(cmd: &mut Command) { let _ = Command::status(cmd).await; }\n",
            ),
            (
                "process-command-output",
                "fn sneaky(cmd: &mut process::Command) { let _ = process::Command::output(cmd); }\n",
            ),
            (
                "bare-command-output",
                "fn sneaky(cmd: &mut Command) { let _ = Command::output(cmd); }\n",
            ),
            (
                "bare-command-status",
                "fn sneaky(cmd: &mut Command) { let _ = Command::status(cmd); }\n",
            ),
        ];
        for (name, source) in discovery_cases {
            let root = fixture(name, source);
            let result = validate_repository(input(&root));
            fs::remove_dir_all(&root).expect("fixture cleanup");
            let error = result.expect_err("UFCS Command sink must be discovered");
            assert!(
                error.contains("sneaky: CliSpawn sink joins 0 contracts"),
                "{name}: {error}"
            );
        }

        let twin_cases = [
            (
                "twin-std-ufcs-spawn",
                "\
fn git_command() -> Command { Command::new(\"git\") }
#[cfg(unix)]
fn changed_paths() -> Result<(), &'static str> { let mut command = git_command(); let _ = command.spawn(); Ok(()) }
#[cfg(not(unix))]
fn changed_paths() -> Result<(), &'static str> { let mut cmd = std::process::Command::new(\"sh\"); let _ = std::process::Command::spawn(&mut cmd); Err(\"x\") }
",
            ),
            (
                "twin-bare-command-output",
                "\
fn git_command() -> Command { Command::new(\"git\") }
#[cfg(unix)]
fn changed_paths() -> Result<(), &'static str> { let mut command = git_command(); let _ = command.spawn(); Ok(()) }
#[cfg(not(unix))]
fn changed_paths() -> Result<(), &'static str> { let mut cmd = Command::new(\"sh\"); let _ = Command::output(&mut cmd); Err(\"x\") }
",
            ),
            (
                "twin-imported-command-output",
                "\
use std::process::Command;
fn git_command() -> Command { Command::new(\"git\") }
#[cfg(unix)]
fn changed_paths() -> Result<(), &'static str> { let mut command = git_command(); let _ = command.spawn(); Ok(()) }
#[cfg(not(unix))]
fn changed_paths() -> Result<(), &'static str> { let mut cmd = Command::new(\"sh\"); let _ = Command::output(&mut cmd); Err(\"x\") }
",
            ),
        ];
        for (name, source) in twin_cases {
            let error = utility_spawn_verdict(name, source)
                .expect_err("UFCS Command launch in cfg twin must be rejected");
            assert!(
                error.contains("changed_paths: expected exactly one exclusion AST item, found 2"),
                "{name}: {error}"
            );
        }
    }

    // #1655: fallback twins calling arbitrary helpers, methods, closures, loops, async/await, macros, or non-Option Ok must be rejected.
    #[test]
    fn non_stub_body_and_opaque_helper_twins_are_refused_1655() {
        let cases = [
            (
                "twin-opaque-helper-direct",
                "\
fn git_command() -> Command { Command::new(\"git\") }
#[cfg(unix)]
fn changed_paths() -> Result<(), &'static str> { let mut command = git_command(); let _ = command.spawn(); Ok(()) }
#[cfg(not(unix))]
fn changed_paths() -> Result<(), &'static str> { opaque_helper() }
",
            ),
            (
                "twin-opaque-helper-in-err",
                "\
fn git_command() -> Command { Command::new(\"git\") }
#[cfg(unix)]
fn changed_paths() -> Result<(), &'static str> { let mut command = git_command(); let _ = command.spawn(); Ok(()) }
#[cfg(not(unix))]
fn changed_paths() -> Result<(), &'static str> { Err(opaque_helper()) }
",
            ),
            (
                "twin-impure-same-file-helper",
                "\
enum StubError { Bad(&'static str) }
fn bad_helper() -> StubError { other_call() }
fn git_command() -> Command { Command::new(\"git\") }
#[cfg(unix)]
fn changed_paths() -> Result<(), StubError> { let mut command = git_command(); let _ = command.spawn(); Ok(()) }
#[cfg(not(unix))]
fn changed_paths() -> Result<(), StubError> { Err(bad_helper()) }
",
            ),
            (
                "twin-method-call-in-stub",
                "\
fn git_command() -> Command { Command::new(\"git\") }
#[cfg(unix)]
fn changed_paths() -> Result<(), String> { let mut command = git_command(); let _ = command.spawn(); Ok(()) }
#[cfg(not(unix))]
fn changed_paths() -> Result<(), String> { Err(\"requires unix\".to_string()) }
",
            ),
            (
                "twin-closure-in-stub",
                "\
fn git_command() -> Command { Command::new(\"git\") }
#[cfg(unix)]
fn changed_paths() -> Result<(), &'static str> { let mut command = git_command(); let _ = command.spawn(); Ok(()) }
#[cfg(not(unix))]
fn changed_paths() -> Result<(), &'static str> { Err((|| \"x\")()) }
",
            ),
            (
                "twin-macro-in-stub",
                "\
fn git_command() -> Command { Command::new(\"git\") }
#[cfg(unix)]
fn changed_paths() -> Result<(), String> { let mut command = git_command(); let _ = command.spawn(); Ok(()) }
#[cfg(not(unix))]
fn changed_paths() -> Result<(), String> { Err(format!(\"x\")) }
",
            ),
            (
                "twin-loop-in-stub",
                "\
fn git_command() -> Command { Command::new(\"git\") }
#[cfg(unix)]
fn changed_paths() -> Result<(), &'static str> { let mut command = git_command(); let _ = command.spawn(); Ok(()) }
#[cfg(not(unix))]
fn changed_paths() -> Result<(), &'static str> { loop { return Err(\"x\"); } }
",
            ),
            (
                "twin-ok-some-not-none",
                "\
fn git_command() -> Command { Command::new(\"git\") }
#[cfg(unix)]
fn changed_paths() -> Result<Option<()>, &'static str> { let mut command = git_command(); let _ = command.spawn(); Ok(Some(())) }
#[cfg(not(unix))]
fn changed_paths() -> Result<Option<()>, &'static str> { Ok(Some(())) }
",
            ),
        ];
        for (name, source) in cases {
            let error = utility_spawn_verdict(name, source)
                .expect_err("non-stub fallback twin must be rejected");
            assert!(
                error.contains("changed_paths: expected exactly one exclusion AST item, found 2"),
                "{name}: {error}"
            );
        }
    }

    // #1655: complementary platform twins with mismatched visibility or fn signature must be rejected.
    #[test]
    fn mismatched_visibility_or_signature_twins_are_refused_1655() {
        let cases = [
            (
                "twin-mismatched-pub-vs-private",
                "\
fn git_command() -> Command { Command::new(\"git\") }
#[cfg(unix)]
fn changed_paths() -> Result<(), &'static str> { let mut command = git_command(); let _ = command.spawn(); Ok(()) }
#[cfg(not(unix))]
pub fn changed_paths() -> Result<(), &'static str> { Err(\"requires unix\") }
",
            ),
            (
                "twin-mismatched-pub-crate-vs-pub",
                "\
fn git_command() -> Command { Command::new(\"git\") }
#[cfg(unix)]
pub(crate) fn changed_paths() -> Result<(), &'static str> { let mut command = git_command(); let _ = command.spawn(); Ok(()) }
#[cfg(not(unix))]
pub fn changed_paths() -> Result<(), &'static str> { Err(\"requires unix\") }
",
            ),
            (
                "twin-mismatched-inputs",
                "\
fn git_command() -> Command { Command::new(\"git\") }
#[cfg(unix)]
fn changed_paths(repo: &Path) -> Result<(), &'static str> { let mut command = git_command(); let _ = command.spawn(); Ok(()) }
#[cfg(not(unix))]
fn changed_paths() -> Result<(), &'static str> { Err(\"requires unix\") }
",
            ),
            (
                "twin-mismatched-output",
                "\
fn git_command() -> Command { Command::new(\"git\") }
#[cfg(unix)]
fn changed_paths() -> Result<(), &'static str> { let mut command = git_command(); let _ = command.spawn(); Ok(()) }
#[cfg(not(unix))]
fn changed_paths() -> Result<u32, &'static str> { Err(\"requires unix\") }
",
            ),
            (
                "twin-mismatched-async",
                "\
fn git_command() -> Command { Command::new(\"git\") }
#[cfg(unix)]
async fn changed_paths() -> Result<(), &'static str> { let mut command = git_command(); let _ = command.spawn(); Ok(()) }
#[cfg(not(unix))]
fn changed_paths() -> Result<(), &'static str> { Err(\"requires unix\") }
",
            ),
        ];
        for (name, source) in cases {
            let error = utility_spawn_verdict(name, source)
                .expect_err("visibility or signature mismatch between twins must be rejected");
            assert!(
                error.contains("changed_paths: expected exactly one exclusion AST item, found 2"),
                "{name}: {error}"
            );
        }
    }

    // #1655: paren/group-wrapped UFCS callees and re-export alias paths must be discovered and refused in twins.
    #[test]
    fn paren_group_and_reexport_ufcs_command_sinks_are_detected_1655() {
        let discovery_cases = [
            (
                "paren-std-ufcs-output",
                "fn sneaky(cmd: &mut std::process::Command) { let _ = (std::process::Command::output)(cmd); }\n",
            ),
            (
                "nested-paren-bare-command-spawn",
                "fn sneaky(cmd: &mut Command) { let _ = ((Command::spawn))(cmd); }\n",
            ),
            (
                "super-reexport-command-output",
                "use super::Command;\nfn sneaky(cmd: &mut Command) { let _ = Command::output(cmd); }\n",
            ),
            (
                "super-reexport-renamed-command-status",
                "use super::Command as ProcCmd;\nfn sneaky(cmd: &mut ProcCmd) { let _ = (ProcCmd::status)(cmd); }\n",
            ),
            (
                "crate-reexport-alias-as-command-spawn",
                "use crate::reexport::Alias as Command;\nfn sneaky(cmd: &mut Command) { let _ = Command::spawn(cmd); }\n",
            ),
            (
                "std-renamed-paren-command-output",
                "use std::process::Command as Cmd;\nfn sneaky(cmd: &mut Cmd) { let _ = (Cmd::output)(cmd); }\n",
            ),
        ];
        for (name, source) in discovery_cases {
            let root = fixture(name, source);
            let result = validate_repository(input(&root));
            fs::remove_dir_all(&root).expect("fixture cleanup");
            let error =
                result.expect_err("paren or re-export UFCS Command sink must be discovered");
            assert!(
                error.contains("sneaky: CliSpawn sink joins 0 contracts"),
                "{name}: {error}"
            );
        }

        let mut grouped_call: syn::ExprCall =
            syn::parse_str("std::process::Command::output(cmd)").expect("parse ufcs call");
        let inner_func = grouped_call.func;
        grouped_call.func = Box::new(Expr::Group(syn::ExprGroup {
            attrs: Vec::new(),
            group_token: syn::token::Group::default(),
            expr: inner_func,
        }));
        assert!(matches!(
            associated_sink_call(&grouped_call, &HashMap::new()),
            Some(AssociatedSinkCall::CommandSpawn)
        ));

        let twin_cases = [
            (
                "twin-paren-ufcs-output",
                "\
fn git_command() -> Command { Command::new(\"git\") }
#[cfg(unix)]
fn changed_paths() -> Result<(), &'static str> { let mut command = git_command(); let _ = command.spawn(); Ok(()) }
#[cfg(not(unix))]
fn changed_paths() -> Result<(), &'static str> { let mut cmd = std::process::Command::new(\"sh\"); let _ = (std::process::Command::output)(&mut cmd); Err(\"x\") }
",
            ),
            (
                "twin-super-reexport-command-output",
                "\
use super::Command;
fn git_command() -> Command { Command::new(\"git\") }
#[cfg(unix)]
fn changed_paths() -> Result<(), &'static str> { let mut command = git_command(); let _ = command.spawn(); Ok(()) }
#[cfg(not(unix))]
fn changed_paths() -> Result<(), &'static str> { let mut cmd = Command::new(\"sh\"); let _ = Command::output(&mut cmd); Err(\"x\") }
",
            ),
        ];
        for (name, source) in twin_cases {
            let error = utility_spawn_verdict(name, source)
                .expect_err("paren or re-export UFCS Command call in twin must be refused");
            assert!(
                error.contains("changed_paths: expected exactly one exclusion AST item, found 2"),
                "{name}: {error}"
            );
        }
    }

    // #1655: module-scope Err/Ok/Some/None shadowing and arbitrary .into() conversions must be rejected in pure stub twins.
    #[test]
    fn stub_twin_prelude_shadowing_and_arbitrary_into_are_refused_1655() {
        let named_string_helper = "\
struct StubError { detail: String }
fn stub_err(detail: impl Into<String>) -> StubError { StubError { detail: detail.into() } }
fn git_command() -> Command { Command::new(\"git\") }
#[cfg(unix)]
fn changed_paths(arg: &Path) -> Result<(), StubError> { let mut command = git_command(); let _ = command.spawn(); Ok(()) }
#[cfg(not(unix))]
fn changed_paths(_arg: &Path) -> Result<(), StubError> { Err(stub_err(\"requires unix\")) }
";
        utility_spawn_verdict("stub-helper-named-string-into", named_string_helper)
            .expect("proven impl Into<String> into unshadowed String field remains valid");

        let cases = [
            (
                "module-fn-err-shadow",
                "\
fn Err(msg: &'static str) -> Result<(), &'static str> { std::result::Result::Err(msg) }
fn git_command() -> Command { Command::new(\"git\") }
#[cfg(unix)]
fn changed_paths() -> Result<(), &'static str> { let mut command = git_command(); let _ = command.spawn(); Ok(()) }
#[cfg(not(unix))]
fn changed_paths() -> Result<(), &'static str> { Err(\"requires unix\") }
",
            ),
            (
                "module-fn-ok-shadow",
                "\
fn Ok(val: Option<()>) -> Result<Option<()>, &'static str> { std::result::Result::Ok(val) }
fn git_command() -> Command { Command::new(\"git\") }
#[cfg(unix)]
fn changed_paths() -> Result<Option<()>, &'static str> { let mut command = git_command(); let _ = command.spawn(); Ok(Some(())) }
#[cfg(not(unix))]
fn changed_paths() -> Result<Option<()>, &'static str> { Ok(None) }
",
            ),
            (
                "module-fn-some-shadow",
                "\
fn Some(msg: &'static str) -> &'static str { msg }
fn git_command() -> Command { Command::new(\"git\") }
#[cfg(unix)]
fn changed_paths() -> Result<(), &'static str> { let mut command = git_command(); let _ = command.spawn(); Ok(()) }
#[cfg(not(unix))]
fn changed_paths() -> Result<(), &'static str> { Err(\"requires unix\") }
",
            ),
            (
                "module-fn-none-shadow",
                "\
fn None() -> Option<()> { std::option::Option::None }
fn git_command() -> Command { Command::new(\"git\") }
#[cfg(unix)]
fn changed_paths() -> Option<()> { let mut command = git_command(); let _ = command.spawn(); Some(()) }
#[cfg(not(unix))]
fn changed_paths() -> Option<()> { None }
",
            ),
            (
                "module-const-none-shadow",
                "\
const None: Option<()> = std::option::Option::None;
fn git_command() -> Command { Command::new(\"git\") }
#[cfg(unix)]
fn changed_paths() -> Result<Option<()>, &'static str> { let mut command = git_command(); let _ = command.spawn(); Ok(Some(())) }
#[cfg(not(unix))]
fn changed_paths() -> Result<Option<()>, &'static str> { Ok(None) }
",
            ),
            (
                "arbitrary-into-non-string-field",
                "\
struct Evil;
enum StubError { Unsupported(Evil) }
fn stub_err(detail: &str) -> StubError { StubError::Unsupported(detail.into()) }
fn git_command() -> Command { Command::new(\"git\") }
#[cfg(unix)]
fn changed_paths() -> Result<(), StubError> { let mut command = git_command(); let _ = command.spawn(); Ok(()) }
#[cfg(not(unix))]
fn changed_paths() -> Result<(), StubError> { Err(stub_err(\"requires unix\")) }
",
            ),
            (
                "arbitrary-into-impl-into-evil",
                "\
struct Evil;
enum StubError { Unsupported(Evil) }
fn stub_err(detail: impl Into<Evil>) -> StubError { StubError::Unsupported(detail.into()) }
fn git_command() -> Command { Command::new(\"git\") }
#[cfg(unix)]
fn changed_paths() -> Result<(), StubError> { let mut command = git_command(); let _ = command.spawn(); Ok(()) }
#[cfg(not(unix))]
fn changed_paths() -> Result<(), StubError> { Err(stub_err(\"requires unix\")) }
",
            ),
            (
                "arbitrary-into-str-ref-param",
                "\
enum StubError { Unsupported(String) }
fn stub_err(detail: &str) -> StubError { StubError::Unsupported(detail.into()) }
fn git_command() -> Command { Command::new(\"git\") }
#[cfg(unix)]
fn changed_paths() -> Result<(), StubError> { let mut command = git_command(); let _ = command.spawn(); Ok(()) }
#[cfg(not(unix))]
fn changed_paths() -> Result<(), StubError> { Err(stub_err(\"requires unix\")) }
",
            ),
            (
                "shadowed-string-type-into",
                "\
struct Evil;
type String = Evil;
enum StubError { Unsupported(String) }
fn stub_err(detail: impl Into<String>) -> StubError { StubError::Unsupported(detail.into()) }
fn git_command() -> Command { Command::new(\"git\") }
#[cfg(unix)]
fn changed_paths() -> Result<(), StubError> { let mut command = git_command(); let _ = command.spawn(); Ok(()) }
#[cfg(not(unix))]
fn changed_paths() -> Result<(), StubError> { Err(stub_err(\"requires unix\")) }
",
            ),
            (
                "local-trait-into-hijack",
                "\
trait EvilInto { fn into(self) -> String; }
enum StubError { Unsupported(String) }
fn stub_err(detail: impl Into<String>) -> StubError { StubError::Unsupported(detail.into()) }
fn git_command() -> Command { Command::new(\"git\") }
#[cfg(unix)]
fn changed_paths() -> Result<(), StubError> { let mut command = git_command(); let _ = command.spawn(); Ok(()) }
#[cfg(not(unix))]
fn changed_paths() -> Result<(), StubError> { Err(stub_err(\"requires unix\")) }
",
            ),
        ];
        for (name, source) in cases {
            let error = utility_spawn_verdict(name, source)
                .expect_err("prelude shadowing or arbitrary .into() in stub twin must be refused");
            assert!(
                error.contains("changed_paths: expected exactly one exclusion AST item, found 2"),
                "{name}: {error}"
            );
        }
    }

    // #1655: non-empty parameter or generic attributes on either platform twin must fail signature parity.
    #[test]
    fn twin_signature_parity_requires_empty_param_attrs_1655() {
        let cases = [
            (
                "stub-param-cfg-attr",
                "\
fn git_command() -> Command { Command::new(\"git\") }
#[cfg(unix)]
fn changed_paths(repo: &Path) -> Result<(), &'static str> { let mut command = git_command(); let _ = command.spawn(); Ok(()) }
#[cfg(not(unix))]
fn changed_paths(#[cfg(unix)] _repo: &Path) -> Result<(), &'static str> { Err(\"requires unix\") }
",
            ),
            (
                "primary-param-cfg-attr",
                "\
fn git_command() -> Command { Command::new(\"git\") }
#[cfg(unix)]
fn changed_paths(#[cfg(unix)] repo: &Path) -> Result<(), &'static str> { let mut command = git_command(); let _ = command.spawn(); Ok(()) }
#[cfg(not(unix))]
fn changed_paths(_repo: &Path) -> Result<(), &'static str> { Err(\"requires unix\") }
",
            ),
            (
                "stub-generic-param-cfg-attr",
                "\
fn git_command() -> Command { Command::new(\"git\") }
#[cfg(unix)]
fn changed_paths<T>() -> Result<(), &'static str> { let mut command = git_command(); let _ = command.spawn(); Ok(()) }
#[cfg(not(unix))]
fn changed_paths<#[cfg(unix)] T>() -> Result<(), &'static str> { Err(\"requires unix\") }
",
            ),
        ];
        for (name, source) in cases {
            let error = utility_spawn_verdict(name, source)
                .expect_err("non-empty param attrs on a twin must fail signature parity");
            assert!(
                error.contains("changed_paths: expected exactly one exclusion AST item, found 2"),
                "{name}: {error}"
            );
        }

        let receiver_attr_source = "\
struct Runner;
impl Runner {
    fn git_command() -> Command { Command::new(\"git\") }
    #[cfg(unix)]
    fn changed_paths(&self) -> Result<(), &'static str> { let mut command = Self::git_command(); let _ = command.spawn(); Ok(()) }
    #[cfg(not(unix))]
    fn changed_paths(#[cfg(unix)] &self) -> Result<(), &'static str> { Err(\"requires unix\") }
}
";
        let root = fixture("stub-receiver-cfg-attr", receiver_attr_source);
        let mut input = input(&root);
        input.exclusions = vec![NonInvocationContract {
            item: "Runner::changed_paths",
            ..UTILITY_SPAWN_ROW
        }];
        let result = validate_repository(input);
        fs::remove_dir_all(&root).expect("fixture cleanup");
        let error = result.expect_err("non-empty receiver attrs on a twin must fail parity");
        assert!(
            error.contains(
                "Runner::changed_paths: expected exactly one exclusion AST item, found 2"
            ),
            "{error}"
        );
    }

    // #1655: relative `self::` prefixes on aliased Command UFCS calls must resolve aliases and be detected as CommandSpawn sinks.
    #[test]
    fn self_prefixed_alias_ufcs_command_sinks_are_detected_1655() {
        let discovery_cases = [
            (
                "self-prefixed-std-command-alias-output",
                "use std::process::Command as Cmd;\nfn sneaky(cmd: &mut Cmd) { let _ = self::Cmd::output(cmd); }\n",
            ),
            (
                "double-self-prefixed-paren-command-alias-spawn",
                "use std::process::Command as Cmd;\nfn sneaky(cmd: &mut Cmd) { let _ = (self::self::Cmd::spawn)(cmd); }\n",
            ),
            (
                "self-prefixed-group-rename-command-status",
                "use std::process::Command::{self as Cmd};\nfn sneaky(cmd: &mut Cmd) { let _ = self::Cmd::status(cmd); }\n",
            ),
            (
                "self-prefixed-super-reexport-command-output",
                "use super::Command as Cmd;\nfn sneaky(cmd: &mut Cmd) { let _ = self::Cmd::output(cmd); }\n",
            ),
        ];
        for (name, source) in discovery_cases {
            let root = fixture(name, source);
            let result = validate_repository(input(&root));
            fs::remove_dir_all(&root).expect("fixture cleanup");
            let error = result.expect_err("self-prefixed aliased Command UFCS call must be caught");
            assert!(
                error.contains("sneaky: CliSpawn sink joins 0 contracts"),
                "{name}: {error}"
            );
        }

        let twin_source = "\
use std::process::Command as Cmd;
fn git_command() -> Command { Command::new(\"git\") }
#[cfg(unix)]
fn changed_paths() -> Result<(), &'static str> { let mut command = git_command(); let _ = command.spawn(); Ok(()) }
#[cfg(not(unix))]
fn changed_paths() -> Result<(), &'static str> { let mut cmd = Cmd::new(\"sh\"); let _ = self::Cmd::output(&mut cmd); Err(\"x\") }
";
        let error = utility_spawn_verdict("twin-self-prefixed-cmd-output", twin_source)
            .expect_err("self-prefixed aliased Command UFCS call in twin must be refused");
        assert!(
            error.contains("changed_paths: expected exactly one exclusion AST item, found 2"),
            "{error}"
        );
    }

    // #1655: `use ...::Foo::{self}` must record `Foo` (and `{self as X}` record `X`) so shadowed String/Err fails pure stub twin checks.
    #[test]
    fn use_tree_self_import_shadows_parent_ident_in_stub_twins_1655() {
        let parse_names = |src: &str| {
            let item: syn::ItemUse = syn::parse_str(src).expect("parse use item");
            let mut names = HashSet::new();
            collect_use_names(&item.tree, true, &mut names);
            names
        };
        let self_import = parse_names("use crate::other::String::{self};");
        assert!(self_import.contains("String"), "{self_import:?}");
        assert!(!self_import.contains("self"), "{self_import:?}");

        let self_rename = parse_names("use crate::other::String::{self as MyStr};");
        assert!(self_rename.contains("MyStr"), "{self_rename:?}");
        assert!(!self_rename.contains("self"), "{self_rename:?}");
        assert!(!self_rename.contains("String"), "{self_rename:?}");

        let grouped_self = parse_names("use crate::other::{Evil::{self as String}, Err::{self}};");
        assert!(grouped_self.contains("String"), "{grouped_self:?}");
        assert!(grouped_self.contains("Err"), "{grouped_self:?}");
        assert!(!grouped_self.contains("self"), "{grouped_self:?}");

        let unshadowed_rename_ok = "\
use crate::other::String::{self as OtherStr};
enum StubError { Unsupported(String) }
fn stub_err(detail: impl Into<String>) -> StubError { StubError::Unsupported(detail.into()) }
fn git_command() -> Command { Command::new(\"git\") }
#[cfg(unix)]
fn changed_paths() -> Result<(), StubError> { let mut command = git_command(); let _ = command.spawn(); Ok(()) }
#[cfg(not(unix))]
fn changed_paths() -> Result<(), StubError> { Err(stub_err(\"requires unix\")) }
";
        utility_spawn_verdict("use-self-rename-non-shadowing", unshadowed_rename_ok)
            .expect("renaming `{self as OtherStr}` does not shadow String");

        let cases = [
            (
                "use-self-string-shadows-into-helper",
                "\
use crate::other::String::{self};
enum StubError { Unsupported(String) }
fn stub_err(detail: impl Into<String>) -> StubError { StubError::Unsupported(detail.into()) }
fn git_command() -> Command { Command::new(\"git\") }
#[cfg(unix)]
fn changed_paths() -> Result<(), StubError> { let mut command = git_command(); let _ = command.spawn(); Ok(()) }
#[cfg(not(unix))]
fn changed_paths() -> Result<(), StubError> { Err(stub_err(\"requires unix\")) }
",
            ),
            (
                "use-self-string-shadows-string-from",
                "\
use crate::other::String::{self};
fn git_command() -> Command { Command::new(\"git\") }
#[cfg(unix)]
fn changed_paths() -> Result<(), String> { let mut command = git_command(); let _ = command.spawn(); Ok(()) }
#[cfg(not(unix))]
fn changed_paths() -> Result<(), String> { Err(String::from(\"x\")) }
",
            ),
            (
                "use-self-rename-as-string-shadows-into-helper",
                "\
use crate::other::Evil::{self as String};
enum StubError { Unsupported(String) }
fn stub_err(detail: impl Into<String>) -> StubError { StubError::Unsupported(detail.into()) }
fn git_command() -> Command { Command::new(\"git\") }
#[cfg(unix)]
fn changed_paths() -> Result<(), StubError> { let mut command = git_command(); let _ = command.spawn(); Ok(()) }
#[cfg(not(unix))]
fn changed_paths() -> Result<(), StubError> { Err(stub_err(\"requires unix\")) }
",
            ),
            (
                "use-self-err-shadows-prelude-err",
                "\
use crate::other::Err::{self};
fn git_command() -> Command { Command::new(\"git\") }
#[cfg(unix)]
fn changed_paths() -> Result<(), &'static str> { let mut command = git_command(); let _ = command.spawn(); Ok(()) }
#[cfg(not(unix))]
fn changed_paths() -> Result<(), &'static str> { Err(\"requires unix\") }
",
            ),
        ];
        for (name, source) in cases {
            let error = utility_spawn_verdict(name, source)
                .expect_err("`use ...::{self}` shadowing must fail pure stub twin validation");
            assert!(
                error.contains("changed_paths: expected exactly one exclusion AST item, found 2"),
                "{name}: {error}"
            );
        }
    }

    const TRANSPORT_SPAWN_ROW: NonInvocationContract = NonInvocationContract {
        id: "fixture_transport",
        path: "crates/rsid/src/provider.rs",
        item: "launch",
        allowed_operation: AllowedExclusionOperation::TransportSpawn,
        proof_ident: "build_app_server_command",
        occurrences: 1,
    };

    const TRANSPORT_FACTORY: &str = "\
fn build_app_server_command(binary_path: &Path) -> Command { let mut cmd = Command::new(binary_path); cmd.arg(\"app-server\"); cmd }
fn launch(binary_path: &Path) { let mut cmd = build_app_server_command(binary_path); let child = cmd.spawn(); }
";

    fn transport_spawn_verdict(name: &str, source: &str) -> Result<ValidationReport, String> {
        let root = fixture(name, source);
        let mut input = input(&root);
        input.exclusions = vec![TRANSPORT_SPAWN_ROW];
        let result = validate_repository(input);
        fs::remove_dir_all(&root).expect("fixture cleanup");
        result
    }

    #[test]
    fn a_transport_spawn_built_by_the_registered_factory_validates() {
        transport_spawn_verdict("transport-factory", TRANSPORT_FACTORY)
            .expect("the unique app-server factory proves the transport spawn");
    }

    #[test]
    fn a_not_test_twin_of_the_transport_factory_breaks_the_proof() {
        let source = format!(
            "{TRANSPORT_FACTORY}#[cfg(not(test))] fn build_app_server_command(binary_path: &Path) -> Command {{ let mut cmd = Command::new(\"claude\"); cmd.arg(\"app-server\"); cmd }}\n"
        );
        let error = transport_spawn_verdict("transport-factory-twin", &source)
            .expect_err("a production twin of the factory must break its uniqueness");
        assert!(
            error.contains("launch: exclusion predicate TransportSpawn failed"),
            "{error}"
        );
    }

    /// #920: a sink in an item whose cfg can hold in production is inventoried.
    fn assert_gated_sink_is_inventoried(name: &str, source: &str, item: &str) {
        let root = fixture(name, source);
        let result = validate_repository(input(&root));
        fs::remove_dir_all(&root).expect("fixture cleanup");
        let error = result.expect_err("a production-reachable sink needs a registry row");
        assert!(
            error.contains(&format!("{item}: CliSpawn sink joins 0 contracts")),
            "{error}"
        );
    }

    const GATED_SPAWN: &str =
        "fn sneaky() { let mut command = Command::new(\"claude\"); command.spawn(); }";

    #[test]
    fn a_sink_in_a_not_test_fn_is_inventoried() {
        assert_gated_sink_is_inventoried(
            "sink-not-test-fn",
            &format!("#[cfg(not(test))] {GATED_SPAWN}\n"),
            "sneaky",
        );
    }

    #[test]
    fn a_sink_in_a_fn_gated_any_test_or_not_unix_is_inventoried() {
        assert_gated_sink_is_inventoried(
            "sink-any-test-not-unix",
            &format!("#[cfg(any(test, not(unix)))] {GATED_SPAWN}\n"),
            "sneaky",
        );
    }

    #[test]
    fn a_sink_in_a_fn_gated_not_all_test_is_inventoried() {
        assert_gated_sink_is_inventoried(
            "sink-not-all-test",
            &format!("#[cfg(not(all(test, unix)))] {GATED_SPAWN}\n"),
            "sneaky",
        );
    }

    #[test]
    fn a_sink_in_a_test_shard_gated_fn_is_inventoried() {
        assert_gated_sink_is_inventoried(
            "sink-shard-cfg",
            &format!(
                "#[cfg(any(not(feature = \"test-shard-mode\"), feature = \"test-shard-store-01\"))] {GATED_SPAWN}\n"
            ),
            "sneaky",
        );
    }

    #[test]
    fn a_sink_in_a_not_test_module_is_inventoried() {
        assert_gated_sink_is_inventoried(
            "sink-not-test-mod",
            &format!("#[cfg(not(test))] mod inner {{ {GATED_SPAWN} }}\n"),
            "sneaky",
        );
    }

    #[test]
    fn a_sink_in_a_not_test_impl_is_inventoried() {
        assert_gated_sink_is_inventoried(
            "sink-not-test-impl",
            "struct Client;\n#[cfg(not(test))] impl Client { fn sneaky() { let mut command = Command::new(\"claude\"); command.spawn(); } }\n",
            "Client::sneaky",
        );
    }

    #[test]
    fn a_sink_in_a_not_test_method_is_inventoried() {
        assert_gated_sink_is_inventoried(
            "sink-not-test-method",
            "struct Client;\nimpl Client { #[cfg(not(test))] fn sneaky() { let mut command = Command::new(\"claude\"); command.spawn(); } }\n",
            "Client::sneaky",
        );
    }

    /// #920 controls: a cfg that requires `test` (alone, in an `all`, or in
    /// every arm of an `any`) still hides a test helper's sink.
    #[test]
    fn a_sink_behind_a_test_only_cfg_stays_hidden() {
        for (index, cfg) in [
            "test",
            "all(test, unix)",
            "all(unix, any(test, feature = \"test-seam\"))",
            "any(test, feature = \"test-seam\")",
            "all(target_os = \"linux\", not(unix), test)",
        ]
        .into_iter()
        .enumerate()
        {
            let root = fixture(
                &format!("test-only-cfg-{index}"),
                &format!("#[cfg({cfg})] {GATED_SPAWN}\n"),
            );
            let result = validate_repository(input(&root));
            fs::remove_dir_all(&root).expect("fixture cleanup");
            result.unwrap_or_else(|error| panic!("cfg({cfg}) is test-only: {error}"));
        }
    }

    /// #932: the fixture row with another proof identity.
    fn utility_spawn_verdict_with_proof(
        name: &str,
        source: &str,
        proof_ident: &'static str,
    ) -> Result<ValidationReport, String> {
        let root = fixture(name, source);
        let mut input = input(&root);
        input.exclusions = vec![NonInvocationContract {
            proof_ident,
            ..UTILITY_SPAWN_ROW
        }];
        let result = validate_repository(input);
        fs::remove_dir_all(&root).expect("fixture cleanup");
        result
    }

    fn assert_unproven(name: &str, source: &str, proof_ident: &'static str) {
        let error = utility_spawn_verdict_with_proof(name, source, proof_ident)
            .expect_err("the utility spawn must not carry the proof");
        assert!(error.contains("proof=false"), "{error}");
        assert!(
            error.contains(&format!("proof_ident={proof_ident}")),
            "{error}"
        );
    }

    /// #932 (hub #6365 item 1): a binding-style proof (the item binds the
    /// name and does not call it) is pinned to every value the binding takes.
    /// An initializer the validator cannot read, or one that builds a model
    /// command, does not carry the proof.
    #[test]
    fn a_bound_proof_with_an_unresolved_initializer_does_not_carry_the_proof() {
        assert_unproven(
            "bound-unresolved-init",
            "fn changed_paths() { let mut command = model_command(); command.spawn(); }\n",
            "command",
        );
    }

    #[test]
    fn a_bound_proof_with_an_impure_initializer_does_not_carry_the_proof() {
        assert_unproven(
            "bound-impure-init",
            "fn model_command() -> Command { Command::new(\"claude\") }\n\
             fn changed_paths() { let mut command = model_command(); command.spawn(); }\n",
            "command",
        );
    }

    /// The hub #6365 escape: the module defines no fn of the proof name, so the
    /// macro-receiver exemption alone never read the binding's initializer.
    #[test]
    fn a_macro_receiver_use_of_an_impurely_bound_proof_does_not_carry_the_proof() {
        assert_unproven(
            "bound-macro-receiver",
            "fn changed_paths() { let git_command = model_command(); let mut command = wrap!(git_command.clone()); command.spawn(); }\n",
            "git_command",
        );
    }

    #[test]
    fn an_if_let_bound_proof_with_an_unresolved_scrutinee_does_not_carry_the_proof() {
        assert_unproven(
            "bound-if-let",
            "fn changed_paths() { if let Some(mut command) = model_command() { command.spawn(); } }\n",
            "command",
        );
    }

    #[test]
    fn a_bound_proof_reassigned_from_an_unresolved_call_does_not_carry_the_proof() {
        assert_unproven(
            "bound-reassigned",
            "fn changed_paths() { let mut command = Command::new(\"git\"); command = model_command(); command.spawn(); }\n",
            "command",
        );
    }

    /// Controls, the real-tree shapes: a parameter (`run_guard(exe)`, the
    /// caller's value), a closure parameter (the capture seam's
    /// `|mut command|`) and an initializer that only calls a pure module fn.
    #[test]
    fn a_bound_proof_from_a_parameter_or_a_pure_initializer_validates() {
        utility_spawn_verdict(
            "bound-param",
            "fn changed_paths(git_command: &Path) { let mut command = Command::new(git_command); command.spawn(); }\n",
        )
        .expect("a parameter proof is the caller's value");
        utility_spawn_verdict_with_proof(
            "bound-closure-param",
            "fn changed_paths(command: Command) { seam(command, |mut command| command.spawn()); }\n",
            "command",
        )
        .expect("a closure parameter proof is its caller's value");
        utility_spawn_verdict_with_proof(
            "bound-pure-init",
            "fn git_program() -> OsString { OsString::from(\"git\") }\n\
             fn changed_paths() { let mut command = Command::new(git_program()); command.spawn(); }\n",
            "command",
        )
        .expect("an initializer that calls only a pure module fn keeps the proof");
    }

    /// #932 (hub #6365 item 1): a literal proof needs the exact literal, not
    /// a word inside another literal or a macro's token text, and a literal
    /// the item discards (`let _ = ".."`, `"..";`) is no proof.
    #[test]
    fn a_proof_word_inside_a_longer_literal_does_not_carry_the_proof() {
        assert_unproven(
            "literal-word",
            "fn changed_paths() { let mut command = model_command(); command.spawn().expect(\"git failed\"); }\n",
            "git",
        );
    }

    #[test]
    fn a_proof_word_inside_macro_text_does_not_carry_the_proof() {
        assert_unproven(
            "literal-macro-word",
            "fn changed_paths() { let mut command = model_command(); log!(\"git {}\", 1); command.spawn(); }\n",
            "git",
        );
    }

    #[test]
    fn a_non_identifier_proof_inside_a_longer_literal_does_not_carry_the_proof() {
        assert_unproven(
            "literal-substring",
            "fn changed_paths() { let mut command = model_command(); command.arg(\"--build-info-v2\"); command.spawn(); }\n",
            "--build-info",
        );
    }

    #[test]
    fn a_discarded_exact_literal_does_not_carry_the_proof() {
        assert_unproven(
            "literal-discarded-let",
            "fn changed_paths() { let _ = \"git_command\"; let mut command = model_command(); command.spawn(); }\n",
            "git_command",
        );
        assert_unproven(
            "literal-discarded-stmt",
            "fn changed_paths() { \"git_command\"; let mut command = model_command(); command.spawn(); }\n",
            "git_command",
        );
    }

    #[test]
    fn an_exact_literal_proof_validates() {
        utility_spawn_verdict_with_proof(
            "literal-exact",
            "fn changed_paths() { let mut command = Command::new(\"git\"); command.spawn(); }\n",
            "git",
        )
        .expect("the exact program literal proves the spawn");
        utility_spawn_verdict_with_proof(
            "literal-exact-flag",
            "fn changed_paths(binary: &Path) { let mut command = Command::new(binary); command.arg(\"--build-info\"); command.spawn(); }\n",
            "--build-info",
        )
        .expect("the exact flag literal proves the spawn");
    }

    /// A module fn named like the proof must be called to prove: a bare path
    /// to it (`let f = git_command;`) is not a call the constructor rule reads.
    #[test]
    fn a_bare_path_to_an_impure_constructor_does_not_carry_the_proof() {
        assert_unproven(
            "bare-fn-path",
            "fn git_command() -> Command { Command::new(\"claude\") }\n\
             fn changed_paths() { let f = git_command; let mut command = f(); command.spawn(); }\n",
            "git_command",
        );
    }

    /// #932 (hub #6365 item 2): an `impl Trait` argument or a type parameter
    /// makes the constructor generic; a method call on it dispatches to an
    /// impl the validator does not read.
    #[test]
    fn a_generic_direct_constructor_does_not_carry_the_proof() {
        assert_impure_direct_constructor_is_refused(
            "direct-constructor-generic",
            "fn git_command<B: Build>(builder: B) -> Command { builder.build() }",
        );
        assert_impure_direct_constructor_is_refused(
            "direct-constructor-impl-trait",
            "fn git_command(builder: impl Build) -> Command { builder.build() }",
        );
    }

    #[test]
    fn a_lifetime_generic_direct_constructor_validates() {
        utility_spawn_verdict(
            "direct-constructor-lifetime",
            "fn git_command<'a>(repo: &'a Path) -> Command { let mut command = Command::new(\"git\"); command.current_dir(repo); command }\n\
             fn changed_paths(repo: &Path) { let mut command = git_command(repo); command.spawn(); }\n",
        )
        .expect("a lifetime parameter is not caller-chosen behaviour");
    }

    /// #932 (hub #6365 item 3): the direct constructor's own one-segment
    /// callees are read with the helper-path purity rule, recursively.
    #[test]
    fn a_direct_constructor_whose_callee_names_a_model_executable_does_not_carry_the_proof() {
        assert_impure_direct_constructor_is_refused(
            "direct-constructor-impure-callee",
            "fn model_program() -> Command { Command::new(\"claude\") }\n\
             fn git_command() -> Command { model_program() }",
        );
    }

    #[test]
    fn a_direct_constructor_two_calls_from_a_model_executable_does_not_carry_the_proof() {
        assert_impure_direct_constructor_is_refused(
            "direct-constructor-deep-callee",
            "fn inner() -> Command { Command::new(\"claude\") }\n\
             fn middle() -> Command { inner() }\n\
             fn git_command() -> Command { middle() }",
        );
    }

    #[test]
    fn a_direct_constructor_with_an_unresolved_callee_does_not_carry_the_proof() {
        assert_impure_direct_constructor_is_refused(
            "direct-constructor-unresolved-callee",
            "fn git_command() -> Command { imported_builder() }",
        );
    }

    #[test]
    fn a_direct_constructor_that_calls_its_parameter_does_not_carry_the_proof() {
        let error = utility_spawn_verdict(
            "direct-constructor-calls-param",
            "fn model_command() -> Command { Command::new(\"claude\") }\n\
             fn git_command(make: fn() -> Command) -> Command { make() }\n\
             fn changed_paths() { let mut command = git_command(model_command); command.spawn(); }\n",
        )
        .expect_err("a constructor that calls its parameter must not carry the proof");
        assert!(error.contains("proof=false"), "{error}");
    }

    #[test]
    fn a_direct_constructor_whose_macro_calls_an_impure_fn_does_not_carry_the_proof() {
        assert_impure_direct_constructor_is_refused(
            "direct-constructor-macro-callee",
            "fn model_program() -> Command { Command::new(\"claude\") }\n\
             fn git_command() -> Command { wrap!(model_program()) }",
        );
    }

    #[test]
    fn a_helper_path_constructor_whose_callee_is_impure_does_not_carry_the_proof() {
        assert_impure_constructor_is_refused(
            "helper-constructor-impure-callee",
            "fn model_program() -> Command { Command::new(\"claude\") }\n\
             fn git_command() -> Command { model_program() }",
        );
    }

    #[test]
    fn a_helper_with_an_impure_second_callee_does_not_carry_the_proof() {
        let error = utility_spawn_verdict(
            "helper-impure-second-callee",
            "fn model_program() -> Command { Command::new(\"claude\") }\n\
             fn git_command() -> Command { Command::new(\"git\") }\n\
             fn git_at() -> Command { if pick() { model_program() } else { git_command() } }\n\
             fn pick() -> bool { true }\n\
             fn changed_paths() { let mut command = git_at(); command.spawn(); }\n",
        )
        .expect_err("a helper whose other callee builds a model command must not carry the proof");
        assert!(error.contains("proof=false"), "{error}");
    }

    /// The trace keeps a visited set, so a cycle ends; a chain deeper than
    /// the bound is refused (fail closed).
    #[test]
    fn a_pure_constructor_cycle_validates() {
        utility_spawn_verdict(
            "direct-constructor-cycle",
            "fn done() -> bool { true }\n\
             fn git_again() -> Command { git_command() }\n\
             fn git_command() -> Command { if done() { Command::new(\"git\") } else { git_again() } }\n\
             fn changed_paths() { let mut command = git_command(); command.spawn(); }\n",
        )
        .expect("a pure cycle keeps the direct proof");
    }

    #[test]
    fn a_constructor_chain_deeper_than_the_trace_bound_does_not_carry_the_proof() {
        let mut source = String::from("fn step0() -> Command { Command::new(\"git\") }\n");
        for depth in 1..=MAX_CONSTRUCTOR_TRACE_DEPTH + 1 {
            source.push_str(&format!(
                "fn step{depth}() -> Command {{ step{}() }}\n",
                depth - 1
            ));
        }
        source.push_str(&format!(
            "fn git_command() -> Command {{ step{}() }}\n",
            MAX_CONSTRUCTOR_TRACE_DEPTH + 1
        ));
        assert_impure_direct_constructor_is_refused("direct-constructor-too-deep", &source);
    }

    /// #936: an unregistered zero-argument `.spawn()` is refused as a CliSpawn
    /// sink of `item`, whatever its receiver is named.
    fn assert_unregistered_spawn_is_refused(name: &str, source: &str, item: &str) {
        let root = fixture(name, source);
        let result = validate_repository(input(&root));
        fs::remove_dir_all(&root).expect("fixture cleanup");
        let error = result.expect_err("an unregistered spawn must be refused");
        assert!(
            error.contains(&format!("{item}: CliSpawn sink joins 0 contracts")),
            "{error}"
        );
    }

    const MODEL_COMMAND: &str = "fn model_command() -> Command { Command::new(\"claude\") }\n";

    #[test]
    fn a_spawn_on_a_binding_from_another_fn_is_a_cli_spawn_sink() {
        assert_unregistered_spawn_is_refused(
            "spawn-unnamed-binding",
            &format!(
                "{MODEL_COMMAND}fn launch() {{ let launcher = model_command(); launcher.spawn(); }}\n"
            ),
            "launch",
        );
    }

    #[test]
    fn a_spawn_on_a_mutable_binding_named_like_a_proof_is_a_cli_spawn_sink() {
        assert_unregistered_spawn_is_refused(
            "spawn-git-command-binding",
            &format!(
                "{MODEL_COMMAND}fn launch() {{ let mut git_command = model_command(); git_command.spawn(); }}\n"
            ),
            "launch",
        );
    }

    #[test]
    fn a_spawn_on_a_helper_return_value_is_a_cli_spawn_sink() {
        assert_unregistered_spawn_is_refused(
            "spawn-helper-return",
            &format!("{MODEL_COMMAND}fn launch() {{ model_command().arg(\"-p\").spawn(); }}\n"),
            "launch",
        );
    }

    #[test]
    fn a_spawn_on_a_field_is_a_cli_spawn_sink() {
        assert_unregistered_spawn_is_refused(
            "spawn-field",
            "struct Launcher { program: Command }\n\
             impl Launcher { fn launch(&mut self) { self.program.spawn(); } }\n",
            "Launcher::launch",
        );
    }

    #[test]
    fn a_spawn_on_a_parameter_is_a_cli_spawn_sink() {
        assert_unregistered_spawn_is_refused(
            "spawn-parameter",
            "fn launch(mut launcher: Command) { launcher.spawn(); }\n",
            "launch",
        );
    }

    #[test]
    fn a_spawn_on_an_unnamed_receiver_inside_a_macro_is_refused() {
        let root = fixture(
            "spawn-macro",
            &format!(
                "{MODEL_COMMAND}fn launch() {{ let launcher = model_command(); drop(dbg!(launcher.spawn())); }}\n"
            ),
        );
        let result = validate_repository(input(&root));
        fs::remove_dir_all(&root).expect("fixture cleanup");
        let error = result.expect_err("a macro-wrapped spawn must be refused");
        assert!(
            error.contains("launch: macro-wrapped model sink is not allowed"),
            "{error}"
        );
    }

    /// #936 control: a thread, task or scope `spawn` takes the closure or
    /// future it runs; `std`/`tokio` `Command::spawn` takes no argument, so a
    /// `spawn` with an argument is not a process launch.
    #[test]
    fn a_thread_or_task_spawn_with_an_argument_is_not_a_cli_spawn_sink() {
        let root = fixture(
            "spawn-thread-task",
            "fn run(runtime: &Runtime, tasks: &mut JoinSet<()>) {\n\
             runtime.spawn(async {});\n\
             tasks.spawn(async {});\n\
             std::thread::Builder::new().name(n).spawn(|| {}).unwrap();\n\
             std::thread::scope(|scope| { scope.spawn(|| {}); });\n\
             tokio::select! { _ = tasks.spawn(async {}) => {} }\n\
             }\n",
        );
        let result = validate_repository(input(&root));
        fs::remove_dir_all(&root).expect("fixture cleanup");
        result.expect("a spawn that takes a closure or future is not a CLI spawn");
    }

    fn admitted_seam_verdict(name: &str, body: &str) -> Result<ValidationReport, String> {
        let root = std::env::temp_dir().join(format!(
            "rsi-model-control-validator-unit-{name}-{}",
            uuid::Uuid::new_v4()
        ));
        let path = root.join(ADMITTED_CLI_SEAM.0);
        fs::create_dir_all(path.parent().expect("fixture parent")).expect("fixture directory");
        fs::write(
            path,
            format!("impl AdmittedCliCommand {{ pub fn spawn(mut self) -> Child {{ {body} }} }}\n"),
        )
        .expect("fixture source");
        let mut input = input(&root);
        input.source_roots = vec![root.join("crates/rsid-store/src")];
        let result = validate_repository(input);
        fs::remove_dir_all(&root).expect("fixture cleanup");
        result
    }

    /// #936: the admitted CLI seam's own single spawn is sealed.
    #[test]
    fn the_admitted_cli_seam_spawn_is_sealed() {
        admitted_seam_verdict("admitted-seam", "self.command.spawn().unwrap()")
            .expect("the seam's one spawn needs no registry row");
    }

    #[test]
    fn a_second_spawn_in_the_admitted_cli_seam_is_a_cli_spawn_sink() {
        let error = admitted_seam_verdict(
            "admitted-seam-second",
            "let _ = self.other.spawn(); self.command.spawn().unwrap()",
        )
        .expect_err("a second spawn in the seam is not sealed");
        assert!(
            error.contains("AdmittedCliCommand::spawn: CliSpawn sink joins 0 contracts"),
            "{error}"
        );
    }

    /// #932 acceptance: the production registry still validates this tree.
    #[test]
    fn the_production_registry_validates_this_tree() {
        let root = Path::new(rsi_common::manifest_dir!())
            .parent()
            .and_then(Path::parent)
            .expect("repository root")
            .to_path_buf();
        let mut input = ValidationInput::production(root);
        // Check all purpose routes before narrowing the source audit to the kept crates.
        let mut violations = Vec::new();
        validate_routes(&input, &mut violations);
        assert!(violations.is_empty(), "{violations:#?}");

        let retained = |path: &str| {
            // Two modules also left crates that otherwise remain in the scan.
            !matches!(
                path,
                "crates/rsid-leaf/src/test_impact.rs" | "crates/rsid-ops/src/remote_control.rs"
            ) && !matches!(
                path.split('/').nth(1),
                Some("rsid" | "rsid-jobs" | "rsid-remote-read" | "rsid-topology" | "rsi-lander")
            )
        };
        input.purposes.clear();
        input.markdown = None;
        input.boundaries.retain(|row| retained(row.path));
        input.exclusions.retain(|row| retained(row.path));
        validate_repository(input).expect("every retained source site validates");
    }

    /// #947: the exclusion row of the cross-file fixtures: `tools/exec.rs`
    /// spawns a command a constructor in `tools/shell.rs` builds.
    const CROSS_FILE_ROW: NonInvocationContract = NonInvocationContract {
        id: "fixture_cross_file",
        path: "crates/rsid/src/tools/exec.rs",
        item: "start",
        allowed_operation: AllowedExclusionOperation::UtilityCliSpawn,
        proof_ident: "scoped_shell_command",
        occurrences: 1,
    };

    const CROSS_FILE_LIB: &str = "mod model;\nmod tools;\n";
    const CROSS_FILE_TOOLS: &str = "mod exec;\nmod shell;\n";
    const PURE_SHELL: &str = "\
fn shell_program() -> &'static str { \"bash\" }
pub(crate) fn scoped_shell_command(command: &str) -> Command {
    let mut cmd = Command::new(shell_program());
    cmd.args([\"-c\", command]);
    cmd
}
";
    const PURE_MODEL: &str =
        "pub(crate) fn scoped_shell_command(command: &str) -> Command { Command::new(command) }\n";

    /// Writes `files` (paths under `crates/rsid/src`) and validates the
    /// cross-file row against them.
    fn cross_file_verdict(name: &str, files: &[(&str, &str)]) -> Result<ValidationReport, String> {
        cross_file_verdict_with(name, files, CROSS_FILE_ROW)
    }

    fn cross_file_verdict_with(
        name: &str,
        files: &[(&str, &str)],
        row: NonInvocationContract,
    ) -> Result<ValidationReport, String> {
        let root = std::env::temp_dir().join(format!(
            "rsi-model-control-validator-cross-{name}-{}",
            uuid::Uuid::new_v4()
        ));
        for (relative_path, source) in files {
            let path = root.join("crates/rsid/src").join(relative_path);
            fs::create_dir_all(path.parent().expect("fixture parent")).expect("fixture directory");
            fs::write(path, source).expect("fixture source");
        }
        let mut input = input(&root);
        input.exclusions = vec![row];
        let result = validate_repository(input);
        fs::remove_dir_all(&root).expect("fixture cleanup");
        result
    }

    /// The standard tree: `lib.rs` declares `model` and `tools`, and
    /// `tools/exec.rs` holds the exclusion item.
    fn cross_file_tree<'a>(
        tools: &'a str,
        shell: &'a str,
        exec: &'a str,
    ) -> Vec<(&'a str, &'a str)> {
        vec![
            ("lib.rs", CROSS_FILE_LIB),
            ("model.rs", PURE_MODEL),
            ("tools/mod.rs", tools),
            ("tools/shell.rs", shell),
            ("tools/exec.rs", exec),
        ]
    }

    fn assert_cross_file_proves(name: &str, files: &[(&str, &str)]) {
        cross_file_verdict(name, files)
            .expect("a pure constructor in another workspace file carries the called proof");
    }

    fn assert_cross_file_refused(name: &str, files: &[(&str, &str)]) {
        let error = cross_file_verdict(name, files)
            .expect_err("the cross-file constructor must not carry the called proof");
        assert!(error.contains("exclusion predicate"), "{error}");
        assert!(error.contains("proof=false"), "{error}");
        assert!(
            error.contains("proof_ident=scoped_shell_command"),
            "{error}"
        );
    }

    const EXEC_IMPORTED: &str = "\
use super::shell::scoped_shell_command;
fn start(command: &str) { let mut scoped = scoped_shell_command(command); scoped.spawn(); }
";

    #[test]
    fn an_imported_pure_constructor_in_a_sibling_file_proves_947() {
        assert_cross_file_proves(
            "imported",
            &cross_file_tree(CROSS_FILE_TOOLS, PURE_SHELL, EXEC_IMPORTED),
        );
    }

    #[test]
    fn a_grouped_import_of_the_constructor_proves_947() {
        let exec = "\
use super::{shell::{scoped_shell_command}};
fn start(command: &str) { let mut scoped = scoped_shell_command(command); scoped.spawn(); }
";
        assert_cross_file_proves(
            "grouped",
            &cross_file_tree(CROSS_FILE_TOOLS, PURE_SHELL, exec),
        );
    }

    #[test]
    fn a_super_path_call_of_the_constructor_proves_947() {
        let exec = "fn start(command: &str) { let mut scoped = super::shell::scoped_shell_command(command); scoped.spawn(); }\n";
        assert_cross_file_proves(
            "super-path",
            &cross_file_tree(CROSS_FILE_TOOLS, PURE_SHELL, exec),
        );
    }

    #[test]
    fn a_crate_path_call_of_the_constructor_proves_947() {
        let exec = "fn start(command: &str) { let mut scoped = crate::tools::shell::scoped_shell_command(command); scoped.spawn(); }\n";
        assert_cross_file_proves(
            "crate-path",
            &cross_file_tree(CROSS_FILE_TOOLS, PURE_SHELL, exec),
        );
    }

    /// The `canary::runner_command(..)` shape of `rolling_land_canary_runner`.
    #[test]
    fn a_call_through_an_imported_module_proves_947() {
        let exec = "\
use super::shell::{self};
fn start(command: &str) { let mut scoped = shell::scoped_shell_command(command); scoped.spawn(); }
";
        assert_cross_file_proves(
            "module-self",
            &cross_file_tree(CROSS_FILE_TOOLS, PURE_SHELL, exec),
        );
        let exec = "\
use super::shell;
fn start(command: &str) { let mut scoped = shell::scoped_shell_command(command); scoped.spawn(); }
";
        assert_cross_file_proves(
            "module-name",
            &cross_file_tree(CROSS_FILE_TOOLS, PURE_SHELL, exec),
        );
    }

    /// A non-`mod.rs` parent (`tools.rs` beside `tools/`) resolves too.
    #[test]
    fn a_constructor_under_a_non_mod_rs_parent_proves_947() {
        assert_cross_file_proves(
            "non-mod-rs",
            &[
                ("lib.rs", CROSS_FILE_LIB),
                ("model.rs", PURE_MODEL),
                ("tools.rs", CROSS_FILE_TOOLS),
                ("tools/shell.rs", PURE_SHELL),
                ("tools/exec.rs", EXEC_IMPORTED),
            ],
        );
    }

    #[test]
    fn a_cross_file_constructor_that_spawns_is_refused_947() {
        let shell = "pub(crate) fn scoped_shell_command(command: &str) -> Command { let mut cmd = Command::new(command); let _ = cmd.spawn(); cmd }\n";
        assert_cross_file_refused(
            "spawning",
            &cross_file_tree(CROSS_FILE_TOOLS, shell, EXEC_IMPORTED),
        );
    }

    #[test]
    fn a_cross_file_constructor_whose_helper_spawns_is_refused_947() {
        let shell = "\
fn shell_program() -> &'static str { let _ = Command::new(\"x\").spawn(); \"bash\" }
pub(crate) fn scoped_shell_command(command: &str) -> Command { let mut cmd = Command::new(shell_program()); cmd.arg(command); cmd }
";
        assert_cross_file_refused(
            "spawning-helper",
            &cross_file_tree(CROSS_FILE_TOOLS, shell, EXEC_IMPORTED),
        );
    }

    #[test]
    fn a_cross_file_constructor_that_calls_a_parameter_is_refused_947() {
        let shell = "\
fn env_of(lookup: &dyn Fn(&str) -> Option<String>) -> Option<String> { lookup(\"PATH\") }
pub(crate) fn scoped_shell_command(command: &str) -> Command { let mut cmd = Command::new(\"bash\"); cmd.args(env_of(&|_| None)); cmd.arg(command); cmd }
";
        assert_cross_file_refused(
            "parameter-call",
            &cross_file_tree(CROSS_FILE_TOOLS, shell, EXEC_IMPORTED),
        );
    }

    #[test]
    fn a_generic_cross_file_constructor_is_refused_947() {
        let shell = "pub(crate) fn scoped_shell_command<P: AsRef<OsStr>>(program: P) -> Command { Command::new(program) }\n";
        assert_cross_file_refused(
            "generic",
            &cross_file_tree(CROSS_FILE_TOOLS, shell, EXEC_IMPORTED),
        );
    }

    #[test]
    fn a_cfg_twin_of_the_cross_file_constructor_is_refused_947() {
        let shell = format!(
            "#[cfg(not(test))] pub(crate) fn scoped_shell_command(command: &str) -> Command {{ Command::new(command) }}\n{PURE_SHELL}"
        );
        assert_cross_file_refused(
            "cfg-twin",
            &cross_file_tree(CROSS_FILE_TOOLS, &shell, EXEC_IMPORTED),
        );
    }

    /// One hop only: a constructor the target file re-exports from a third
    /// file is not followed.
    #[test]
    fn a_re_exported_cross_file_constructor_is_refused_947() {
        let shell = "pub(crate) use crate::model::scoped_shell_command;\n";
        assert_cross_file_refused(
            "re-export",
            &cross_file_tree(CROSS_FILE_TOOLS, shell, EXEC_IMPORTED),
        );
    }

    #[test]
    fn a_renamed_import_of_the_constructor_is_refused_947() {
        let exec = "\
use super::shell::shell_program as scoped_shell_command;
fn start(command: &str) { let mut scoped = scoped_shell_command(command); scoped.spawn(); }
";
        assert_cross_file_refused(
            "renamed",
            &cross_file_tree(CROSS_FILE_TOOLS, PURE_SHELL, exec),
        );
        let exec = "\
use super::shell as sh;
fn start(command: &str) { let mut scoped = sh::scoped_shell_command(command); scoped.spawn(); }
";
        assert_cross_file_refused(
            "renamed-module",
            &cross_file_tree(CROSS_FILE_TOOLS, PURE_SHELL, exec),
        );
    }

    #[test]
    fn an_import_from_outside_the_workspace_is_refused_947() {
        let exec = "\
use other_crate::scoped_shell_command;
fn start(command: &str) { let mut scoped = scoped_shell_command(command); scoped.spawn(); }
";
        assert_cross_file_refused(
            "extern",
            &cross_file_tree(CROSS_FILE_TOOLS, PURE_SHELL, exec),
        );
    }

    /// Fail closed: a path call to the proof that does not resolve to a
    /// workspace fn is no longer a name pin (rule 5).
    #[test]
    fn an_unresolved_path_call_of_the_proof_is_refused_947() {
        let exec = "fn start(command: &str) { let mut scoped = other_crate::shell::scoped_shell_command(command); scoped.spawn(); }\n";
        assert_cross_file_refused(
            "unresolved-path",
            &cross_file_tree(CROSS_FILE_TOOLS, PURE_SHELL, exec),
        );
        let exec = "\
use super::shell::Shell;
fn start(command: &str) { let mut scoped = Shell::scoped_shell_command(command); scoped.spawn(); }
";
        assert_cross_file_refused(
            "type-path",
            &cross_file_tree(CROSS_FILE_TOOLS, PURE_SHELL, exec),
        );
    }

    #[test]
    fn a_cfg_gated_or_undeclared_module_is_refused_947() {
        assert_cross_file_refused(
            "cfg-mod",
            &cross_file_tree(
                "mod exec;\n#[cfg(not(test))] mod shell;\n",
                PURE_SHELL,
                EXEC_IMPORTED,
            ),
        );
        assert_cross_file_refused(
            "undeclared-mod",
            &cross_file_tree("mod exec;\n", PURE_SHELL, EXEC_IMPORTED),
        );
    }

    /// A constructor the trace refuses without spawning: it calls a
    /// parameter. A decoy that must never be read in place of the real one.
    const PARAMETER_CALLING_SHELL: &str = "\
fn env_of(lookup: &dyn Fn(&str) -> Option<String>) -> Option<String> { lookup(\"PATH\") }
pub(crate) fn scoped_shell_command(command: &str) -> Command { let mut cmd = Command::new(\"bash\"); cmd.args(env_of(&|_| None)); cmd.arg(command); cmd }
";

    /// A plain relative `#[path]` is read from the declaring file's directory,
    /// and the file it names, not the layout file, decides the verdict.
    #[test]
    fn a_path_attributed_module_reads_the_named_file_947() {
        let tools = "mod exec;\n#[path = \"shell_impl.rs\"] mod shell;\n";
        let mut files = cross_file_tree(tools, PARAMETER_CALLING_SHELL, EXEC_IMPORTED);
        files.push(("tools/shell_impl.rs", PURE_SHELL));
        assert_cross_file_proves("path-attr-pure", &files);

        let mut files = cross_file_tree(tools, PURE_SHELL, EXEC_IMPORTED);
        files.push(("tools/shell_impl.rs", PARAMETER_CALLING_SHELL));
        assert_cross_file_refused("path-attr-impure", &files);
    }

    /// The `rsi-rolling-land` layout: a bin root declares both files with
    /// `#[path]`, and the runner calls `canary::runner_command(..)` through
    /// `use super::canary::{self, ..}`.
    #[test]
    fn a_bin_root_with_path_attributed_modules_proves_947() {
        const BIN_ROW: NonInvocationContract = NonInvocationContract {
            path: "crates/rsid/src/bin/land/runner.rs",
            ..CROSS_FILE_ROW
        };
        let root = "#[path = \"land/canary.rs\"]\nmod canary;\n#[path = \"land/runner.rs\"]\nmod runner;\nfn main() {}\n";
        let runner = "\
use super::canary::{self, Gate};
fn start(command: &str) { let mut scoped = canary::scoped_shell_command(command); scoped.spawn(); }
";
        let canary = format!("pub(super) struct Gate;\n{PURE_SHELL}");
        let files = [
            ("bin/land.rs", root),
            ("bin/land/canary.rs", canary.as_str()),
            ("bin/land/runner.rs", runner),
        ];
        cross_file_verdict_with("bin-path-attr", &files, BIN_ROW)
            .expect("the path-attributed sibling's pure constructor carries the proof");
    }

    #[test]
    fn a_non_plain_or_missing_path_attribute_is_refused_947() {
        let mut files = cross_file_tree(
            "mod exec;\n#[path = \"../model.rs\"] mod shell;\n",
            PURE_SHELL,
            EXEC_IMPORTED,
        );
        files.push(("tools/shell_impl.rs", PURE_SHELL));
        assert_cross_file_refused("path-attr-parent-dir", &files);
        assert_cross_file_refused(
            "path-attr-missing",
            &cross_file_tree(
                "mod exec;\n#[path = \"absent.rs\"] mod shell;\n",
                PURE_SHELL,
                EXEC_IMPORTED,
            ),
        );
        assert_cross_file_refused(
            "path-attr-twice",
            &cross_file_tree(
                "mod exec;\n#[path = \"shell.rs\"]\n#[path = \"shell.rs\"]\nmod shell;\n",
                PURE_SHELL,
                EXEC_IMPORTED,
            ),
        );
    }

    /// rustc reads a path-loaded file's children as a `mod.rs` file's, which
    /// the layout rule does not model: a layout child under it is refused.
    #[test]
    fn a_layout_child_of_a_path_attributed_module_is_refused_947() {
        let tools = "mod exec;\n#[path = \"shell_impl.rs\"] mod shell;\n";
        let exec = "fn start(command: &str) { let mut scoped = super::shell::inner::scoped_shell_command(command); scoped.spawn(); }\n";
        let mut files = cross_file_tree(tools, "", exec);
        files.retain(|(path, _)| *path != "tools/shell.rs");
        files.push(("tools/shell_impl.rs", "mod inner;\n"));
        files.push(("tools/shell_impl/inner.rs", PURE_SHELL));
        assert_cross_file_refused("path-attr-layout-child", &files);
    }

    #[test]
    fn an_ambiguous_module_file_is_refused_947() {
        let mut files = cross_file_tree(CROSS_FILE_TOOLS, PURE_SHELL, EXEC_IMPORTED);
        files.push(("tools/shell/mod.rs", PURE_SHELL));
        assert_cross_file_refused("ambiguous-file", &files);
    }

    #[test]
    fn an_item_local_shadow_of_the_imported_constructor_is_refused_947() {
        let exec = "\
use super::shell::scoped_shell_command;
fn start(command: &str) { use crate::model::scoped_shell_command; let mut scoped = scoped_shell_command(command); scoped.spawn(); }
";
        assert_cross_file_refused(
            "local-use",
            &cross_file_tree(CROSS_FILE_TOOLS, PURE_SHELL, exec),
        );
        let exec = "\
use super::shell::scoped_shell_command;
fn start(command: &str) { wrap!(scoped_shell_command); let mut scoped = scoped_shell_command(command); scoped.spawn(); }
";
        assert_cross_file_refused(
            "macro-shadow",
            &cross_file_tree(CROSS_FILE_TOOLS, PURE_SHELL, exec),
        );
    }

    /// The import must be the item's own module's: one in an inline module
    /// beside a top-level item is not followed.
    #[test]
    fn an_import_in_an_inline_module_is_refused_947() {
        let exec = "\
mod inner { use super::super::shell::scoped_shell_command; }
fn start(command: &str) { let mut scoped = scoped_shell_command(command); scoped.spawn(); }
";
        assert_cross_file_refused(
            "inline-import",
            &cross_file_tree(CROSS_FILE_TOOLS, PURE_SHELL, exec),
        );
    }

    /// #6453: a `cfg`- or `cfg_attr`-gated import of the proof name is
    /// refused, like a cfg-gated `mod` declaration, whether it imports the
    /// constructor or the module the call goes through; so is an
    /// unconditional import beside a gated twin.
    #[test]
    fn a_cfg_gated_import_of_the_proof_name_is_refused_6453() {
        let exec = "\
#[cfg(not(test))] use super::shell::scoped_shell_command;
fn start(command: &str) { let mut scoped = scoped_shell_command(command); scoped.spawn(); }
";
        assert_cross_file_refused(
            "cfg-use",
            &cross_file_tree(CROSS_FILE_TOOLS, PURE_SHELL, exec),
        );
        let exec = "\
#[cfg_attr(test, allow(unused_imports))] use super::shell::{scoped_shell_command};
fn start(command: &str) { let mut scoped = scoped_shell_command(command); scoped.spawn(); }
";
        assert_cross_file_refused(
            "cfg-attr-use",
            &cross_file_tree(CROSS_FILE_TOOLS, PURE_SHELL, exec),
        );
        let exec = "\
#[cfg(unix)] use super::shell;
fn start(command: &str) { let mut scoped = shell::scoped_shell_command(command); scoped.spawn(); }
";
        assert_cross_file_refused(
            "cfg-use-module",
            &cross_file_tree(CROSS_FILE_TOOLS, PURE_SHELL, exec),
        );
        let exec = "\
#[cfg(unix)] use super::shell::scoped_shell_command;
#[cfg(not(unix))] use crate::model::scoped_shell_command;
fn start(command: &str) { let mut scoped = scoped_shell_command(command); scoped.spawn(); }
";
        assert_cross_file_refused(
            "cfg-use-twins",
            &cross_file_tree(CROSS_FILE_TOOLS, PURE_SHELL, exec),
        );
    }

    /// #6454: parsed files for a direct `ModuleWalk` fixture.
    fn parsed_tree(files: &[(String, String)]) -> HashMap<PathBuf, syn::File> {
        files
            .iter()
            .map(|(path, source)| {
                (
                    PathBuf::from(path),
                    syn::parse_file(source).expect("fixture parses"),
                )
            })
            .collect()
    }

    /// #6454: a maximal-depth chain. `src/lib.rs` declares `a0`, each
    /// `aN/mod.rs` declares `aN+1`, `a13/mod.rs` also declares `exec` (15
    /// parent hops below the crate root, the most `crate_root_file` takes)
    /// and `a14/mod.rs` declares `shell`, so `crate::a0::..::a14::shell` takes
    /// the most steps a module path may (16).
    fn maximal_depth_tree() -> (Vec<(String, String)>, String, Vec<String>) {
        let mut files = vec![("src/lib.rs".to_string(), "mod a0;\n".to_string())];
        let mut dir = "src".to_string();
        for depth in 0..15 {
            dir = format!("{dir}/a{depth}");
            let mut source = String::new();
            if depth < 14 {
                source.push_str(&format!("mod a{};\n", depth + 1));
            }
            if depth == 13 {
                source.push_str("mod exec;\n");
                files.push((format!("{dir}/exec.rs"), String::new()));
            }
            if depth == 14 {
                source.push_str("mod shell;\n");
                files.push((format!("{dir}/shell.rs"), String::new()));
            }
            files.push((format!("{dir}/mod.rs"), source));
        }
        let exec = files
            .iter()
            .map(|(path, _)| path.clone())
            .find(|path| path.ends_with("/exec.rs"))
            .expect("exec fixture");
        let mut module_path = vec!["crate".to_string()];
        module_path.extend((0..15).map(|depth| format!("a{depth}")));
        module_path.push("shell".to_string());
        (files, exec, module_path)
    }

    /// #6454: the whole walk shares one lookup budget, `parent_module_file`
    /// is memoised, and running out of the budget anywhere refuses the path.
    #[test]
    fn a_maximal_depth_module_path_resolves_within_the_shared_budget_6454() {
        let (files, exec, module_path) = maximal_depth_tree();
        let parsed = parsed_tree(&files);
        let workspace = WorkspaceFiles {
            parsed: &parsed,
            path: Path::new(&exec),
        };
        assert_eq!(module_path.len() - 1, MAX_MODULE_PATH_STEPS);
        let shell = files
            .iter()
            .map(|(path, _)| PathBuf::from(path))
            .find(|path| path.ends_with("a14/shell.rs"))
            .expect("shell fixture");

        let mut walk = ModuleWalk::new(workspace, MAX_MODULE_WALK_LOOKUPS);
        assert_eq!(walk.resolve(&module_path), Some(shell.clone()));
        let spent = walk.spent;
        // Linear in the hops and steps: one parent search per file on the
        // chain and one child lookup per step and per parent candidate.
        assert!(spent <= 64, "spent {spent} lookups");
        assert!(spent <= MAX_MODULE_WALK_LOOKUPS, "spent {spent} lookups");
        assert_eq!(resolve_module_path(workspace, &module_path), Some(shell));

        let mut supers = vec!["super".to_string(); 15];
        supers.push("a0".to_string());
        let a0 = PathBuf::from("src/a0/mod.rs");
        assert_eq!(resolve_module_path(workspace, &supers), Some(a0));

        // Fail closed: one lookup short of the walk's cost refuses the path.
        let mut short = ModuleWalk::new(workspace, spent - 1);
        assert_eq!(short.resolve(&module_path), None);
        assert!(short.exhausted);

        // One step past the limit is refused before any lookup.
        let mut too_long = module_path.clone();
        too_long.push("deeper".to_string());
        let mut walk = ModuleWalk::new(workspace, MAX_MODULE_WALK_LOOKUPS);
        assert_eq!(walk.resolve(&too_long), None);
        assert_eq!(walk.spent, 0);
    }

    /// #6454: the maximal-depth chain proves end to end through a `crate::`
    /// path call of a pure constructor.
    #[test]
    fn a_maximal_depth_crate_path_call_of_the_constructor_proves_6454() {
        let (files, exec, module_path) = maximal_depth_tree();
        let call = module_path.join("::");
        let exec_source = format!(
            "fn start(command: &str) {{ let mut scoped = {call}::scoped_shell_command(command); scoped.spawn(); }}\n"
        );
        let exec_relative = exec.trim_start_matches("src/").to_string();
        let row_path: &'static str =
            Box::leak(format!("crates/rsid/src/{exec_relative}").into_boxed_str());
        let row = NonInvocationContract {
            path: row_path,
            ..CROSS_FILE_ROW
        };
        let sources: Vec<(String, String)> = files
            .into_iter()
            .map(|(path, source)| {
                let relative = path.trim_start_matches("src/").to_string();
                let source = if path == exec {
                    exec_source.clone()
                } else if path.ends_with("/shell.rs") {
                    PURE_SHELL.to_string()
                } else {
                    source
                };
                (relative, source)
            })
            .collect();
        let borrowed: Vec<(&str, &str)> = sources
            .iter()
            .map(|(path, source)| (path.as_str(), source.as_str()))
            .collect();
        cross_file_verdict_with("maximal-depth", &borrowed, row)
            .expect("a maximal-depth path to a pure constructor carries the proof");
    }

    // ---- EgressVettedHttpPost (hub #7522) ----------------------------------

    const EGRESS_ROW: NonInvocationContract = NonInvocationContract {
        id: "fixture_egress",
        path: EGRESS_POST_SEAM.0,
        item: EGRESS_POST_SEAM.1,
        allowed_operation: AllowedExclusionOperation::EgressVettedHttpPost,
        proof_ident: "vet",
        occurrences: 1,
    };

    /// The shape of the egress hop: one vet, a client with no redirect, no
    /// proxy and pinned addresses, one POST among its methods and one send.
    const VETTED_HOP: &str = "\
let pinned = self.vet(&hop, cancel).await?;
let mut builder = reqwest::Client::builder()
    .redirect(reqwest::redirect::Policy::none())
    .no_proxy();
if let Some(Target::Domain(name)) = host_target(hop.url) {
    builder = builder.resolve_to_addrs(&name, &pinned);
}
let client = builder.build()?;
let request = match hop.method {
    EgressMethod::Get => client.get(hop.url.clone()),
    EgressMethod::Post => client.post(hop.url.clone()),
    EgressMethod::Delete => client.delete(hop.url.clone()),
};
let pending = request.send();
pending.await";

    fn egress_source(item: &str, body: &str) -> String {
        format!(
            "impl EgressFetcher {{\n    async fn vet(&self) {{}}\n    async fn {item}(&self, hop: Hop) {{\n{body}\n    }}\n}}\n"
        )
    }

    /// Validate `body` as the item `row` names, written at `relative`.
    fn egress_verdict_at(
        name: &str,
        relative: &str,
        item: &str,
        body: &str,
        rows: Vec<NonInvocationContract>,
    ) -> Result<ValidationReport, String> {
        let root = std::env::temp_dir().join(format!(
            "rsi-model-control-validator-egress-{name}-{}",
            uuid::Uuid::new_v4()
        ));
        let path = root.join(relative);
        fs::create_dir_all(path.parent().expect("fixture parent")).expect("fixture directory");
        fs::write(path, egress_source(item, body)).expect("fixture source");
        let mut input = input(&root);
        // Discovery reads the crate the fixture was written in.
        input.source_roots = vec![root.join("crates")];
        input.exclusions = rows;
        let result = validate_repository(input);
        fs::remove_dir_all(&root).expect("fixture cleanup");
        result
    }

    fn egress_verdict(name: &str, body: &str) -> Result<ValidationReport, String> {
        egress_verdict_at(
            name,
            EGRESS_POST_SEAM.0,
            "send_vetted",
            body,
            vec![EGRESS_ROW],
        )
    }

    #[test]
    fn the_vetted_egress_hop_carries_its_dynamic_url_post() {
        egress_verdict("canonical", VETTED_HOP)
            .expect("the vetted hop is the one admitted POST to a non-literal URL");
    }

    /// The production row names the seam the validator pins, so a rename of
    /// either is caught here and not only by the real-tree run in `rsid`.
    #[test]
    fn the_registered_egress_row_names_the_pinned_seam() {
        let rows: Vec<_> = registry::NON_INVOCATIONS
            .iter()
            .filter(|row| row.allowed_operation == AllowedExclusionOperation::EgressVettedHttpPost)
            .collect();
        assert_eq!(rows.len(), 1, "exactly one egress row");
        assert_eq!((rows[0].path, rows[0].item), EGRESS_POST_SEAM);
        assert_eq!(rows[0].occurrences, 1);
        assert!(exclusion_covers(
            AllowedExclusionOperation::EgressVettedHttpPost,
            PrimitiveKind::HttpPost
        ));
        for kind in [
            PrimitiveKind::CliSpawn,
            PrimitiveKind::ProviderChat,
            PrimitiveKind::AppServerModelRequest,
            PrimitiveKind::NetworkConnect,
            PrimitiveKind::RawHttpSend,
        ] {
            assert!(
                !exclusion_covers(AllowedExclusionOperation::EgressVettedHttpPost, kind),
                "{kind:?}"
            );
        }
    }

    #[test]
    fn the_egress_kind_is_refused_at_any_other_item() {
        for (name, relative, item) in [
            ("other-file", "crates/rsid/src/provider.rs", "send_vetted"),
            ("other-item", EGRESS_POST_SEAM.0, "send_anywhere"),
            (
                "other-crate",
                "crates/rsid/src/session/harness/mcp/http.rs",
                "send_vetted",
            ),
        ] {
            let item_path: &'static str =
                Box::leak(format!("EgressFetcher::{item}").into_boxed_str());
            let row = NonInvocationContract {
                path: Box::leak(relative.to_string().into_boxed_str()),
                item: item_path,
                ..EGRESS_ROW
            };
            let error = egress_verdict_at(name, relative, item, VETTED_HOP, vec![row])
                .expect_err("the egress kind is reserved for the egress hop");
            for expected in [
                "AllowedExclusionOperation::EgressVettedHttpPost is reserved for \
                 crates/rsid-providers/src/harness_api/egress.rs:EgressFetcher::send_vetted",
                "send the request through EgressFetcher::open",
                "exclusion predicate EgressVettedHttpPost failed",
            ] {
                assert!(
                    error.contains(expected),
                    "{name}: missing {expected}: {error}"
                );
            }
        }
    }

    #[test]
    fn a_weakened_egress_hop_loses_its_proof() {
        let redirect_off = ".redirect(reqwest::redirect::Policy::none())";
        let cases: Vec<(&str, String)> = vec![
            ("no-redirect-policy", VETTED_HOP.replace(redirect_off, "")),
            (
                "redirects-followed",
                VETTED_HOP.replace(
                    redirect_off,
                    ".redirect(reqwest::redirect::Policy::limited(5))",
                ),
            ),
            (
                "redirect-policy-overridden",
                VETTED_HOP.replace(
                    redirect_off,
                    &format!("{redirect_off}.redirect(reqwest::redirect::Policy::default())"),
                ),
            ),
            (
                "redirect-policy-from-a-binding",
                VETTED_HOP.replace(redirect_off, ".redirect(policy)"),
            ),
            ("proxy-allowed", VETTED_HOP.replace(".no_proxy()", "")),
            (
                "proxy-set",
                VETTED_HOP.replace(".no_proxy()", ".no_proxy().proxy(upstream)"),
            ),
            (
                "tls-relaxed",
                VETTED_HOP.replace(
                    ".no_proxy()",
                    ".no_proxy().danger_accept_invalid_certs(true)",
                ),
            ),
            (
                "not-vetted",
                VETTED_HOP.replace("self.vet(&hop, cancel).await?", "hop.addresses.clone()"),
            ),
            (
                "vetted-by-another-receiver",
                VETTED_HOP.replace("self.vet(", "other.vet("),
            ),
            (
                "not-pinned",
                VETTED_HOP.replace("builder = builder.resolve_to_addrs(&name, &pinned);", ""),
            ),
            (
                "pin-replaced",
                VETTED_HOP.replace(
                    "builder = builder.resolve_to_addrs(&name, &pinned);",
                    "builder = builder.resolve_to_addrs(&name, &pinned).resolve(&name, other);",
                ),
            ),
            (
                "second-post",
                format!("{VETTED_HOP};\nclient.post(hop.other.clone()).send()"),
            ),
            (
                "second-send",
                format!("{VETTED_HOP};\nclient.get(hop.other.clone()).send()"),
            ),
            (
                "model-endpoint-literal",
                VETTED_HOP.replace(
                    "client.post(hop.url.clone())",
                    "client.post(\"https://api.example.test/v1/messages\")",
                ),
            ),
            (
                "provider-call",
                format!("{VETTED_HOP};\nprovider.chat(request)"),
            ),
            (
                "client-built-in-a-macro",
                format!(
                    "{VETTED_HOP};\nlet other = wrap!(reqwest::Client::builder().redirect(reqwest::redirect::Policy::limited(9)));"
                ),
            ),
        ];
        for (name, body) in cases {
            let error = egress_verdict(name, &body)
                .expect_err("a weakened egress hop must lose the exclusion");
            assert!(
                error.contains(
                    "crates/rsid-providers/src/harness_api/egress.rs:EgressFetcher::send_vetted: \
                     exclusion predicate EgressVettedHttpPost failed"
                ),
                "{name}: {error}"
            );
        }
    }

    /// The pin must carry the addresses `vet` returned (hub review #7624 N1).
    /// Each case keeps the one `vet` call, one redirect policy, one `no_proxy`
    /// and one `resolve_to_addrs`, so only the source of the pinned addresses
    /// differs from the canonical hop.
    #[test]
    fn the_egress_pin_must_carry_the_vetted_addresses() {
        let pin = "builder = builder.resolve_to_addrs(&name, &pinned);";
        let vet = "let pinned = self.vet(&hop, cancel).await?;";
        let cases: Vec<(&str, String)> = vec![
            (
                "pin-from-another-binding",
                VETTED_HOP
                    .replace(vet, &format!("{vet}\nlet other = hop.addresses.clone();"))
                    .replace(pin, "builder = builder.resolve_to_addrs(&name, &other);"),
            ),
            (
                "pin-a-literal",
                VETTED_HOP.replace(
                    pin,
                    "builder = builder.resolve_to_addrs(&name, &[hop.addr]);",
                ),
            ),
            (
                "pin-a-copy",
                VETTED_HOP.replace(
                    pin,
                    "builder = builder.resolve_to_addrs(&name, &pinned.clone());",
                ),
            ),
            (
                "pin-a-mutable-borrow",
                VETTED_HOP.replace(
                    pin,
                    "builder = builder.resolve_to_addrs(&name, &mut pinned);",
                ),
            ),
            (
                "vetted-answer-rebound-before-the-pin",
                VETTED_HOP.replace(vet, &format!("{vet}\nlet pinned = hop.addresses.clone();")),
            ),
            (
                "vetted-answer-shadowed-in-a-block",
                VETTED_HOP.replace(
                    pin,
                    "{ let pinned = hop.addresses.clone(); builder = builder.resolve_to_addrs(&name, &pinned); }",
                ),
            ),
            (
                "vetted-answer-is-mutable",
                VETTED_HOP.replace(vet, "let mut pinned = self.vet(&hop, cancel).await?;"),
            ),
            (
                "vetted-answer-is-dropped",
                VETTED_HOP.replace(
                    vet,
                    "self.vet(&hop, cancel).await?;\nlet pinned = hop.addresses.clone();",
                ),
            ),
            (
                "pin-before-the-vet",
                VETTED_HOP
                    .replace(vet, "")
                    .replace(pin, &format!("{pin}\n{vet}")),
            ),
        ];
        // The substitutions above must change the canonical hop, or a case
        // would pass for the wrong reason.
        for (name, body) in &cases {
            assert_ne!(body, VETTED_HOP, "{name} did not change the hop");
        }
        for (name, body) in cases {
            let error = egress_verdict(name, &body)
                .expect_err("a pin that is not the vetted addresses must lose the exclusion");
            assert!(
                error.contains(
                    "crates/rsid-providers/src/harness_api/egress.rs:EgressFetcher::send_vetted: \
                     exclusion predicate EgressVettedHttpPost failed"
                ),
                "{name}: {error}"
            );
        }
    }

    // #7678: only the tie between the vetted hop, the sent URL and the pinned host differs.
    #[test]
    fn the_egress_hop_sends_to_the_vetted_url_and_pins_its_host() {
        let vet = "let pinned = self.vet(&hop, cancel).await?;";
        let pin = "builder = builder.resolve_to_addrs(&name, &pinned);";
        let target = "host_target(hop.url)";
        let cases: Vec<(&str, String)> = vec![
            (
                "post-to-another-hop-field",
                VETTED_HOP.replace("client.post(hop.url.clone())", "client.post(hop.target.clone())"),
            ),
            (
                "post-to-another-hops-url",
                VETTED_HOP.replace("client.post(hop.url.clone())", "client.post(other.url.clone())"),
            ),
            (
                "get-to-a-bare-binding",
                VETTED_HOP.replace("client.get(hop.url.clone())", "client.get(redirected.clone())"),
            ),
            (
                "delete-to-another-hop-field",
                VETTED_HOP
                    .replace("client.delete(hop.url.clone())", "client.delete(hop.fallback.clone())"),
            ),
            (
                "vetted-another-hop",
                VETTED_HOP.replace(vet, "let pinned = self.vet(&other, cancel).await?;"),
            ),
            (
                "vetted-by-value",
                VETTED_HOP.replace(vet, "let pinned = self.vet(hop.clone(), cancel).await?;"),
            ),
            (
                "hop-rebound-after-the-vet",
                VETTED_HOP.replace(vet, &format!("{vet}\nlet hop = swap(hop);")),
            ),
            (
                "pin-host-from-another-hop",
                VETTED_HOP.replace(target, "host_target(other.url)"),
            ),
            (
                "pin-host-from-another-field",
                VETTED_HOP.replace(target, "host_target(hop.public)"),
            ),
            (
                "pin-host-not-from-host-target",
                VETTED_HOP.replace(target, "lookup(hop.url)"),
            ),
            (
                "pin-host-rebound-before-the-pin",
                VETTED_HOP.replace(
                    pin,
                    "{ let name = hop.alias.clone(); builder = builder.resolve_to_addrs(&name, &pinned); }",
                ),
            ),
            (
                "pin-host-a-literal",
                VETTED_HOP.replace(
                    pin,
                    "builder = builder.resolve_to_addrs(\"other.test\", &pinned);",
                ),
            ),
            (
                "pin-host-unbound",
                VETTED_HOP.replace(
                    &format!("if let Some(Target::Domain(name)) = {target} {{\n    {pin}\n}}"),
                    pin,
                ),
            ),
        ];
        for (name, body) in &cases {
            assert_ne!(body, VETTED_HOP, "{name} did not change the hop");
        }
        let wrongly_accepted: Vec<&str> = cases
            .iter()
            .filter(|(name, body)| egress_verdict(name, body).is_ok())
            .map(|(name, _)| *name)
            .collect();
        assert!(
            wrongly_accepted.is_empty(),
            "kept the exclusion with the sent URL or pinned host off the vetted hop: {wrongly_accepted:?}"
        );
    }

    // #1400 (hub #7684): each case was accepted before the validator read that form.
    #[test]
    fn the_egress_hop_refuses_hidden_requests_rebinding_and_mutation() {
        let vet = "let pinned = self.vet(&hop, cancel).await?;";
        let sent = "let pending = request.send();";
        let domain = "if let Some(Target::Domain(name)) = host_target(hop.url) {\n    builder = builder.resolve_to_addrs(&name, &pinned);";
        let cases: Vec<(&str, String)> = vec![
            (
                "get-hidden-in-a-macro",
                VETTED_HOP.replace(sent, &format!("{sent}\ndbg!(client.get(hop.fallback.clone()));")),
            ),
            (
                "delete-hidden-in-a-macro",
                VETTED_HOP.replace(
                    sent,
                    &format!("{sent}\ndbg!(client.delete(hop.fallback.clone()));"),
                ),
            ),
            (
                "ufcs-get",
                VETTED_HOP.replace(
                    "client.get(hop.url.clone())",
                    "reqwest::Client::get(&client, hop.url.clone())",
                ),
            ),
            (
                "ufcs-delete",
                VETTED_HOP.replace(
                    "client.delete(hop.url.clone())",
                    "reqwest::Client::delete(&client, hop.url.clone())",
                ),
            ),
            (
                "hop-url-reassigned",
                VETTED_HOP.replace(vet, &format!("{vet}\nhop.url = redirected;")),
            ),
            (
                "hop-url-replaced-through-a-mutable-borrow",
                VETTED_HOP.replace(
                    vet,
                    &format!("{vet}\nstd::mem::replace(&mut hop.url, redirected);"),
                ),
            ),
            (
                "pinned-host-is-mutable",
                VETTED_HOP.replace("Target::Domain(name)", "Target::Domain(mut name)"),
            ),
            (
                "if-let-pattern-rebinds-the-vetted-answer",
                VETTED_HOP.replace(
                    domain,
                    "if let Some(Target::Domain(pinned)) = host_target(hop.url) {\n    builder = builder.resolve_to_addrs(&pinned, &pinned);",
                ),
            ),
            (
                "if-let-pattern-rebinds-the-hop",
                VETTED_HOP.replace(
                    domain,
                    "if let Some(Target::Domain(hop)) = host_target(hop.url) {\n    builder = builder.resolve_to_addrs(&hop, &pinned);",
                ),
            ),
            (
                "vetted-answer-reassigned-in-a-macro",
                VETTED_HOP.replace(vet, &format!("{vet}\nswap!(pinned = hop.addresses.clone());")),
            ),
            (
                "hop-rebound-in-a-macro",
                VETTED_HOP.replace(vet, &format!("{vet}\ndbg!({{ let hop = swap(hop); }});")),
            ),
        ];
        for (name, body) in &cases {
            assert_ne!(body, VETTED_HOP, "{name} did not change the hop");
        }
        for (name, body) in cases {
            let error = egress_verdict(name, &body)
                .expect_err("a hidden send, rebinding or mutation must lose the exclusion");
            assert!(
                error.contains(
                    "crates/rsid-providers/src/harness_api/egress.rs:EgressFetcher::send_vetted: \
                     exclusion predicate EgressVettedHttpPost failed"
                ),
                "{name}: {error}"
            );
        }
    }

    /// Without the row the hop's POST is an ordinary unregistered sink, and a
    /// literal-URL row cannot adopt it: the URL is no module constant.
    #[test]
    fn the_egress_hop_needs_its_own_row_and_no_literal_url_row_fits_it() {
        let error = egress_verdict_at(
            "unregistered",
            EGRESS_POST_SEAM.0,
            "send_vetted",
            VETTED_HOP,
            Vec::new(),
        )
        .expect_err("an unregistered POST must be refused");
        for expected in [
            "crates/rsid-providers/src/harness_api/egress.rs:EgressFetcher::send_vetted: HttpPost sink \
             joins 0 contracts",
            "goes through EgressFetcher::open instead",
        ] {
            assert!(error.contains(expected), "missing {expected}: {error}");
        }

        let literal_row = NonInvocationContract {
            allowed_operation: AllowedExclusionOperation::NonModelHttpPost,
            proof_ident: "url",
            ..EGRESS_ROW
        };
        let error = egress_verdict_at(
            "literal-row",
            EGRESS_POST_SEAM.0,
            "send_vetted",
            VETTED_HOP,
            vec![literal_row],
        )
        .expect_err("a literal-URL row cannot carry a dynamic URL");
        assert!(
            error.contains("exclusion predicate NonModelHttpPost failed"),
            "{error}"
        );
    }
}
