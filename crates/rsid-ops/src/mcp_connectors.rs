use crate::config::{OpenRouterRoute, RuntimeConfig};
use crate::error::{DaemonError, Result};
use crate::mcp_connector_tree::{LaunchRevision, materialize_revision};
use crate::store::Store;
use crate::store::manager_actions::{ManagerActionClaimV2, ManagerActionOriginV2};
use rsi_common::harness_manager_v2::{
    AgentManagerControlRequestV2, AgentManagerPrepareControlRequestV2, ManagerActionReceiptV2,
    ManagerActionV2, ManagerLaunchChoiceV2, ManagerSandboxSourceV1, PreparedManagerActionV2,
};
use rsi_common::mcp_connectors::{
    CONFIGURED_ONLY_NOTE, ExcludedMcpConnector, McpConnectorExclusionReason, McpConnectorSource,
    McpConnectorStateKind, McpSettingSource, OBSERVED_SEAT_NOTE, PreviewLaunchKind,
    PreviewLaunchMcpConnectorsResult, PreviewMcpConnector, SeatMcpResult, UNOBSERVED_SEAT_NOTE,
    format_missing_required_refusal, missing_required_connectors, valid_mcp_connector_name,
    validate_required_mcp_connectors,
};
use rsi_common::mcp_project::ProjectMcpSource;
use rsi_common::types::{Session, SessionKind, SessionProvider};
use rsi_common::worker_fs_isolation::WorkerFsIsolationMode;
use rsid_store::bedrock::BEDROCK_DEFAULT_MODEL;
use rsid_store::store_support::provider_defaults::OPENROUTER_DEFAULT_MODEL;
use rsid_store::store_support::provider_settings::{ClaudeConfigIsolation, CodexConfigIsolation};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use uuid::Uuid;

type SharedStore = Arc<rsid_core::store_lock::Mutex<Store>>;

const AGENT_MCP_SERVER_NAME: &str = "rsi-agent";
const MAX_USER_CONFIG_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpConnectorPreviewHost {
    pub home_dir: Option<PathBuf>,
    pub claude_config_dir_env: Option<PathBuf>,
    pub codex_home_env: Option<PathBuf>,
    pub agent_mcp_available: bool,
    pub claude_isolation: ClaudeConfigIsolation,
    pub codex_isolation: CodexConfigIsolation,
    pub worker_fs_isolation: WorkerFsIsolationMode,
    pub codex_cli_route: bool,
    pub claude_skill_delivery_explicit: bool,
}

impl McpConnectorPreviewHost {
    #[must_use]
    pub fn from_runtime(runtime_config: &RuntimeConfig) -> Self {
        let claude_isolation =
            ClaudeConfigIsolation::parse(&runtime_config.claude_config_isolation.read())
                .unwrap_or(ClaudeConfigIsolation::Off);
        let codex_isolation =
            CodexConfigIsolation::parse(&runtime_config.codex_config_isolation.read())
                .unwrap_or(CodexConfigIsolation::Off);
        let agent_mcp_available = daemon_sibling_agent_mcp_available();
        Self {
            home_dir: dirs::home_dir(),
            claude_config_dir_env: rsi_common::identity::env_var_os("CLAUDE_CONFIG_DIR")
                .map(PathBuf::from),
            codex_home_env: rsi_common::identity::env_var_os("CODEX_HOME").map(PathBuf::from),
            agent_mcp_available,
            claude_isolation,
            codex_isolation,
            worker_fs_isolation: runtime_config.worker_fs_isolation(),
            codex_cli_route: false,
            claude_skill_delivery_explicit: runtime_config.provider_skill_delivery().is_explicit(),
        }
    }

    #[must_use]
    pub fn for_launch(
        runtime_config: Option<&RuntimeConfig>,
        provider: SessionProvider,
        model: Option<&str>,
    ) -> Self {
        let fallback;
        let runtime_config = match runtime_config {
            Some(runtime_config) => runtime_config,
            None => {
                fallback = RuntimeConfig::from_config(&crate::config::Config::default());
                &fallback
            }
        };
        let mut host = Self::from_runtime(runtime_config);
        host.codex_cli_route = match provider {
            SessionProvider::OpenRouter => {
                let model = model.unwrap_or(OPENROUTER_DEFAULT_MODEL);
                runtime_config.openrouter_route_resolution(model).0 == OpenRouterRoute::CodexCli
            }
            SessionProvider::Bedrock => {
                let model = model.unwrap_or(BEDROCK_DEFAULT_MODEL);
                runtime_config.bedrock_route_for(model) == OpenRouterRoute::CodexCli
            }
            _ => false,
        };
        host
    }
}

fn daemon_sibling_agent_mcp_available() -> bool {
    rsi_common::identity::sibling_helper(rsi_common::identity::HELPER_AGENT_MCP)
        .is_some_and(|path| path.is_absolute() && path.is_file())
}

#[derive(Clone, Debug)]
pub struct PreviewLaunchMcpInput {
    pub provider: SessionProvider,
    pub project_id: Option<Uuid>,
    pub working_dir: Option<PathBuf>,
    pub launch_kind: PreviewLaunchKind,
    pub sandboxed: bool,
    pub has_session_token: bool,
    pub evidence_only: bool,
    pub required_mcp_connectors: Vec<String>,
    pub declaration_revision: Option<LaunchRevision>,
    pub managed_agent: bool,
}

impl PreviewLaunchMcpInput {
    #[must_use]
    pub fn direct(
        provider: SessionProvider,
        project_id: Option<Uuid>,
        working_dir: Option<PathBuf>,
        (sandboxed, evidence_only): (bool, bool),
        required_mcp_connectors: Vec<String>,
    ) -> Self {
        Self {
            provider,
            project_id,
            working_dir,
            launch_kind: PreviewLaunchKind::Direct,
            sandboxed,
            has_session_token: true,
            evidence_only,
            required_mcp_connectors,
            declaration_revision: None,
            managed_agent: false,
        }
    }
}

pub async fn preview_params(
    store: &SharedStore,
    host: &McpConnectorPreviewHost,
    params: rsi_common::mcp_connectors::PreviewLaunchMcpConnectorsParams,
    project_id: Option<Uuid>,
    working_dir: Option<PathBuf>,
) -> PreviewLaunchMcpConnectorsResult {
    let sandboxed = params
        .sandboxed
        .unwrap_or_else(|| params.launch_kind.default_sandboxed());
    let input = PreviewLaunchMcpInput {
        launch_kind: params.launch_kind,
        evidence_only: params.evidence_only,
        required_mcp_connectors: params.required_mcp_connectors,
        declaration_revision: sandboxed.then_some(LaunchRevision::Rolling),
        managed_agent: params.launch_kind == PreviewLaunchKind::Worker,
        ..PreviewLaunchMcpInput::direct(
            params.provider,
            project_id,
            working_dir,
            (sandboxed, false),
            vec![],
        )
    };
    preview_launch_connectors(store, host, input).await
}

fn read_bounded_utf8(path: &Path, max_bytes: u64) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > max_bytes {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(max_bytes + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > max_bytes {
        return None;
    }
    String::from_utf8(bytes).ok()
}

fn enabled_json_mcp_servers(table: &serde_json::Map<String, Value>) -> Vec<String> {
    let mut out = Vec::new();
    for (name, entry) in table {
        if !valid_mcp_connector_name(name) {
            continue;
        }
        let Some(object) = entry.as_object() else {
            continue;
        };
        let off = object.get("enabled") == Some(&Value::Bool(false))
            || object.get("disabled") == Some(&Value::Bool(true));
        if !off {
            out.push(name.clone());
        }
    }
    out
}

fn enabled_toml_mcp_servers(table: &toml::Table) -> Vec<String> {
    let mut out = Vec::new();
    for (name, entry) in table {
        if !valid_mcp_connector_name(name) {
            continue;
        }
        let Some(entry_table) = entry.as_table() else {
            continue;
        };
        let off = entry_table.get("enabled") == Some(&toml::Value::Boolean(false))
            || entry_table.get("disabled") == Some(&toml::Value::Boolean(true));
        if !off {
            out.push(name.clone());
        }
    }
    out
}

fn dir_key_candidates(dir: &Path) -> Vec<String> {
    let mut keys = Vec::new();
    if let Some(raw) = dir.to_str() {
        keys.push(raw.to_owned());
    }
    if let Ok(canon) = std::fs::canonicalize(dir)
        && let Some(canon_str) = canon.to_str()
        && !keys.iter().any(|existing| existing == canon_str)
    {
        keys.push(canon_str.to_owned());
    }
    keys
}

fn claude_state_file(host: &McpConnectorPreviewHost) -> Option<PathBuf> {
    match host
        .claude_config_dir_env
        .as_deref()
        .filter(|dir| dir.is_absolute())
    {
        Some(dir) => Some(dir.join(".claude.json")),
        None => host
            .home_dir
            .as_deref()
            .map(|home| home.join(".claude.json")),
    }
}

fn codex_home_dir(host: &McpConnectorPreviewHost) -> Option<PathBuf> {
    crate::codex_home::resolve_codex_home(
        host.codex_home_env.clone().map(Into::into),
        host.home_dir.clone(),
    )
    .or_else(|| host.home_dir.as_deref().map(|home| home.join(".codex")))
}

fn codex_project_trusted(config: &toml::Table, working_dir: &Path) -> bool {
    let Some(projects) = config.get("projects").and_then(toml::Value::as_table) else {
        return false;
    };
    for candidate in dir_key_candidates(working_dir) {
        if projects
            .get(&candidate)
            .and_then(toml::Value::as_table)
            .and_then(|entry| entry.get("trust_level"))
            .and_then(toml::Value::as_str)
            == Some("trusted")
        {
            return true;
        }
    }
    false
}

fn collect_claude_connectors(
    host: &McpConnectorPreviewHost,
    working_dir: Option<&Path>,
    sandboxed: bool,
    has_session_token: bool,
    managed_agent: bool,
) -> (
    BTreeMap<String, McpConnectorSource>,
    Vec<ExcludedMcpConnector>,
) {
    let mut map = BTreeMap::new();
    let mut excluded: BTreeMap<String, ExcludedMcpConnector> = BTreeMap::new();
    let user_loaded = !(managed_agent || host.claude_skill_delivery_explicit);
    // #9412: explicit skill delivery and managed isolation pass a final empty `--setting-sources`, which also drops the project source.
    let project_loaded = !(host.claude_skill_delivery_explicit
        || (managed_agent && host.claude_isolation != ClaudeConfigIsolation::Off));
    let mut place = |map: &mut BTreeMap<String, McpConnectorSource>,
                     name: String,
                     source: McpConnectorSource,
                     setting_source: McpSettingSource| {
        if user_loaded {
            map.insert(name, source);
        } else {
            excluded.insert(
                name.clone(),
                ExcludedMcpConnector {
                    name,
                    source,
                    setting_source,
                    reason: McpConnectorExclusionReason::SettingSourceNotLoaded,
                },
            );
        }
    };
    let strict = host.claude_isolation == ClaudeConfigIsolation::Strict;
    let fenced = host.worker_fs_isolation == WorkerFsIsolationMode::Enforce;
    let mut disabled_mcpjson = HashSet::new();

    if !strict
        && !fenced
        && let Some(state_file) = claude_state_file(host)
        && let Some(text) = read_bounded_utf8(&state_file, MAX_USER_CONFIG_BYTES)
        && let Ok(Value::Object(root)) = serde_json::from_str::<Value>(&text)
    {
        if let Some(servers) = root.get("mcpServers").and_then(Value::as_object) {
            for name in enabled_json_mcp_servers(servers) {
                place(
                    &mut map,
                    name,
                    McpConnectorSource::ClaudeUserConfig,
                    McpSettingSource::User,
                );
            }
        }
        if !sandboxed
            && let Some(dir) = working_dir
            && let Some(projects) = root.get("projects").and_then(Value::as_object)
        {
            for key in dir_key_candidates(dir) {
                let Some(project_cfg) = projects.get(&key).and_then(Value::as_object) else {
                    continue;
                };
                // #9412: the local disable list applies only when the launch loads local settings.
                if user_loaded
                    && let Some(disabled) = project_cfg
                        .get("disabledMcpjsonServers")
                        .and_then(Value::as_array)
                {
                    for item in disabled {
                        if let Some(name) = item.as_str() {
                            disabled_mcpjson.insert(name.to_owned());
                        }
                    }
                }
                if let Some(servers) = project_cfg.get("mcpServers").and_then(Value::as_object) {
                    for name in enabled_json_mcp_servers(servers) {
                        place(
                            &mut map,
                            name,
                            McpConnectorSource::ClaudeProjectLocalConfig,
                            McpSettingSource::Local,
                        );
                    }
                }
            }
        }
    }

    if !strict
        && let Some(dir) = working_dir
        && let Some(text) = crate::mcp_project::read_declaration(dir, ProjectMcpSource::McpJson)
            .ok()
            .flatten()
        && let Ok(Value::Object(root)) = serde_json::from_str::<Value>(&text)
        && let Some(servers) = root.get("mcpServers").and_then(Value::as_object)
    {
        for name in enabled_json_mcp_servers(servers) {
            if !project_loaded {
                excluded.insert(
                    name.clone(),
                    ExcludedMcpConnector {
                        name,
                        source: McpConnectorSource::ProjectMcpJson,
                        setting_source: McpSettingSource::Project,
                        reason: McpConnectorExclusionReason::SettingSourceNotLoaded,
                    },
                );
            } else if !disabled_mcpjson.contains(&name) {
                map.insert(name, McpConnectorSource::ProjectMcpJson);
            }
        }
    }

    if has_session_token && host.agent_mcp_available {
        map.insert(
            AGENT_MCP_SERVER_NAME.to_owned(),
            McpConnectorSource::DaemonAgentMcp,
        );
    }

    excluded.retain(|name, _| !map.contains_key(name));
    (map, excluded.into_values().collect())
}

fn collect_codex_connectors(
    host: &McpConnectorPreviewHost,
    working_dir: Option<&Path>,
    sandboxed: bool,
    has_session_token: bool,
    app_server: bool,
) -> BTreeMap<String, McpConnectorSource> {
    let mut map = BTreeMap::new();
    let ignore_user = !app_server
        && matches!(
            host.codex_isolation,
            CodexConfigIsolation::User | CodexConfigIsolation::All
        );
    let fenced = host.worker_fs_isolation == WorkerFsIsolationMode::Enforce;

    if !ignore_user
        && !fenced
        && let Some(home) = codex_home_dir(host)
        && let Some(text) = read_bounded_utf8(&home.join("config.toml"), MAX_USER_CONFIG_BYTES)
        && let Ok(table) = text.parse::<toml::Table>()
    {
        if let Some(servers) = table.get("mcp_servers").and_then(toml::Value::as_table) {
            for name in enabled_toml_mcp_servers(servers) {
                map.insert(name, McpConnectorSource::CodexUserConfig);
            }
        }
        if !sandboxed
            && let Some(dir) = working_dir
            && codex_project_trusted(&table, dir)
            && let Some(proj_text) =
                crate::mcp_project::read_declaration(dir, ProjectMcpSource::CodexConfig)
                    .ok()
                    .flatten()
            && let Ok(proj_table) = proj_text.parse::<toml::Table>()
            && let Some(servers) = proj_table
                .get("mcp_servers")
                .and_then(toml::Value::as_table)
        {
            for name in enabled_toml_mcp_servers(servers) {
                map.insert(name, McpConnectorSource::ProjectCodexConfig);
            }
        }
    }

    if !app_server && has_session_token && host.agent_mcp_available {
        map.insert(
            AGENT_MCP_SERVER_NAME.to_owned(),
            McpConnectorSource::DaemonAgentMcp,
        );
    }

    map
}

fn collect_antigravity_connectors(
    host: &McpConnectorPreviewHost,
    has_session_token: bool,
) -> BTreeMap<String, McpConnectorSource> {
    let mut map = BTreeMap::new();
    let fenced = host.worker_fs_isolation == WorkerFsIsolationMode::Enforce;
    if fenced {
        if has_session_token && host.agent_mcp_available {
            map.insert(
                AGENT_MCP_SERVER_NAME.to_owned(),
                McpConnectorSource::DaemonAgentMcp,
            );
        }
        return map;
    }
    if let Some(home) = host.home_dir.as_deref()
        && let Some(text) = read_bounded_utf8(
            &home.join(".gemini").join("config").join("mcp_config.json"),
            MAX_USER_CONFIG_BYTES,
        )
        && let Ok(Value::Object(root)) = serde_json::from_str::<Value>(&text)
        && let Some(servers) = root.get("mcpServers").and_then(Value::as_object)
    {
        for name in enabled_json_mcp_servers(servers) {
            map.insert(name, McpConnectorSource::AntigravityUserConfig);
        }
    }
    map
}

async fn collect_harness_connectors(
    store: &SharedStore,
    project_id: Option<Uuid>,
    working_dir: Option<&Path>,
    evidence_only: bool,
) -> BTreeMap<String, McpConnectorSource> {
    let mut map = BTreeMap::new();
    if evidence_only {
        return map;
    }
    let operator = {
        let guard = store.lock().await;
        crate::mcp_config::load_enabled_definitions_lossy(&guard).0
    };
    for id in operator.into_keys() {
        if valid_mcp_connector_name(&id) {
            map.insert(id, McpConnectorSource::DaemonOperatorMcp);
        }
    }
    if let Some(dir) = working_dir {
        let approved = crate::mcp_project::approved_connector_sources(store, project_id, dir).await;
        for (name, source) in approved {
            if !valid_mcp_connector_name(&name) {
                continue;
            }
            let mapped = match source {
                ProjectMcpSource::McpJson => McpConnectorSource::ProjectMcpJson,
                ProjectMcpSource::CodexConfig => McpConnectorSource::ProjectCodexConfig,
            };
            map.entry(name).or_insert(mapped);
        }
    }
    map
}

async fn declaration_root(
    input: &PreviewLaunchMcpInput,
) -> (Option<PathBuf>, Option<tempfile::TempDir>) {
    let (Some(revision), Some(repo), true) = (
        input.declaration_revision.clone(),
        input.working_dir.clone(),
        input.sandboxed,
    ) else {
        return (input.working_dir.clone(), None);
    };
    let tree = tokio::task::spawn_blocking(move || materialize_revision(&repo, &revision))
        .await
        .ok()
        .flatten();
    (tree.as_ref().map(|dir| dir.path().to_path_buf()), tree)
}

pub async fn preview_launch_connectors(
    store: &SharedStore,
    host: &McpConnectorPreviewHost,
    input: PreviewLaunchMcpInput,
) -> PreviewLaunchMcpConnectorsResult {
    let provider = input.provider;
    let sandboxed = input.sandboxed;
    let has_session_token = input.has_session_token;
    let managed_agent = input.managed_agent;
    let mut excluded = Vec::new();
    let (working_dir, _revision_tree) = declaration_root(&input).await;
    let map = match provider {
        SessionProvider::Local => BTreeMap::new(),
        SessionProvider::OpenRouter | SessionProvider::Bedrock if host.codex_cli_route => {
            let host = host.clone();
            tokio::task::spawn_blocking(move || {
                collect_codex_connectors(
                    &host,
                    working_dir.as_deref(),
                    sandboxed,
                    has_session_token,
                    false,
                )
            })
            .await
            .unwrap_or_default()
        }
        SessionProvider::Claude => {
            let host = host.clone();
            let (map, hidden) = tokio::task::spawn_blocking(move || {
                collect_claude_connectors(
                    &host,
                    working_dir.as_deref(),
                    sandboxed,
                    has_session_token,
                    managed_agent,
                )
            })
            .await
            .unwrap_or_default();
            excluded = hidden;
            map
        }
        SessionProvider::Codex | SessionProvider::Pioneer => {
            let host = host.clone();
            tokio::task::spawn_blocking(move || {
                collect_codex_connectors(
                    &host,
                    working_dir.as_deref(),
                    sandboxed,
                    has_session_token,
                    false,
                )
            })
            .await
            .unwrap_or_default()
        }
        SessionProvider::CodexAppServer => {
            let host = host.clone();
            tokio::task::spawn_blocking(move || {
                collect_codex_connectors(
                    &host,
                    working_dir.as_deref(),
                    sandboxed,
                    has_session_token,
                    true,
                )
            })
            .await
            .unwrap_or_default()
        }
        SessionProvider::Harness | SessionProvider::OpenRouter | SessionProvider::Bedrock => {
            collect_harness_connectors(
                store,
                input.project_id,
                working_dir.as_deref(),
                input.evidence_only,
            )
            .await
        }
        SessionProvider::Antigravity => {
            let host = host.clone();
            tokio::task::spawn_blocking(move || {
                collect_antigravity_connectors(&host, has_session_token)
            })
            .await
            .unwrap_or_default()
        }
        _ => BTreeMap::new(),
    };

    let connectors: Vec<PreviewMcpConnector> = map
        .into_iter()
        .map(|(name, source)| PreviewMcpConnector { name, source })
        .collect();
    let missing_required = missing_required_connectors(&input.required_mcp_connectors, &connectors);

    PreviewLaunchMcpConnectorsResult {
        provider,
        project_id: input.project_id,
        launch_kind: input.launch_kind,
        state_kind: McpConnectorStateKind::Configured,
        state_note: CONFIGURED_ONLY_NOTE.to_owned(),
        connectors,
        excluded,
        missing_required,
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LaunchConnectors {
    pub names: BTreeSet<String>,
    pub excluded: Vec<ExcludedMcpConnector>,
}

impl LaunchConnectors {
    #[must_use]
    pub fn contains(&self, name: &str) -> bool {
        self.names.contains(name)
    }
}

pub async fn available_connectors(
    store: &SharedStore,
    host: &McpConnectorPreviewHost,
    mut input: PreviewLaunchMcpInput,
) -> LaunchConnectors {
    input.required_mcp_connectors = Vec::new();
    let preview = preview_launch_connectors(store, host, input).await;
    LaunchConnectors {
        names: preview
            .connectors
            .into_iter()
            .map(|connector| connector.name)
            .collect(),
        excluded: preview.excluded,
    }
}

pub async fn available_connector_names(
    store: &SharedStore,
    host: &McpConnectorPreviewHost,
    input: PreviewLaunchMcpInput,
) -> BTreeSet<String> {
    available_connectors(store, host, input).await.names
}

/// # Errors
/// Returns `InvalidParam` naming the missing connector(s) when any required connector is absent.
pub fn refuse_missing_required(
    provider: SessionProvider,
    required: &[String],
    available: &LaunchConnectors,
) -> Result<()> {
    validate_required_mcp_connectors(required)
        .map_err(|code| DaemonError::InvalidParam(code.to_owned()))?;
    let mut seen = HashSet::new();
    let missing: Vec<String> = required
        .iter()
        .filter(|name| !available.contains(*name) && seen.insert(name.as_str()))
        .cloned()
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    Err(DaemonError::InvalidParam(format_missing_required_refusal(
        provider,
        &missing,
        &available.excluded,
    )))
}

/// # Errors
/// Returns `InvalidParam` naming the missing connector(s) when any required connector is absent.
pub async fn ensure_required_mcp_connectors(
    store: &SharedStore,
    host: &McpConnectorPreviewHost,
    input: PreviewLaunchMcpInput,
) -> Result<()> {
    if input.required_mcp_connectors.is_empty() {
        return Ok(());
    }
    let provider = input.provider;
    let required = input.required_mcp_connectors.clone();
    let available = available_connectors(store, host, input).await;
    refuse_missing_required(provider, &required, &available)
}

pub async fn worker_launch_connectors(
    store: &SharedStore,
    host: &McpConnectorPreviewHost,
    scope: &Session,
    provider: SessionProvider,
    evidence_only: bool,
    source: Option<&ManagerSandboxSourceV1>,
) -> Option<LaunchConnectors> {
    let project_path = match scope.project_id {
        Some(id) => store
            .lock()
            .await
            .get_project(id)
            .ok()
            .flatten()
            .and_then(|project| project.path),
        None => None,
    };
    let working_dir = project_path
        .or_else(|| (!scope.working_dir.is_empty()).then(|| PathBuf::from(&scope.working_dir)));
    let revision = match source {
        None | Some(ManagerSandboxSourceV1::Rolling {}) => Some(LaunchRevision::Rolling),
        Some(ManagerSandboxSourceV1::Commit(commit)) => {
            Some(LaunchRevision::Commit(commit.clone()))
        }
        Some(ManagerSandboxSourceV1::Path(path)) => {
            let head = registered_worktree_head(store, scope, PathBuf::from(path)).await?;
            Some(LaunchRevision::Commit(head))
        }
    };
    let input = PreviewLaunchMcpInput {
        provider,
        project_id: scope.project_id,
        working_dir,
        launch_kind: PreviewLaunchKind::Worker,
        sandboxed: true,
        has_session_token: true,
        evidence_only,
        required_mcp_connectors: Vec::new(),
        declaration_revision: revision,
        managed_agent: true,
    };
    Some(available_connectors(store, host, input).await)
}

// #8740: a caller-named Path is read only through the verified head of a registered worktree of the granted project, from that project's git objects, so the path is never reopened after the check.
async fn registered_worktree_head(
    store: &SharedStore,
    scope: &Session,
    requested: PathBuf,
) -> Option<String> {
    let project = store.lock().await.get_project(scope.project_id?).ok()??;
    let repository = project.path.filter(|path| path.is_absolute())?;
    tokio::task::spawn_blocking(move || {
        let root = std::fs::canonicalize(repository).ok()?;
        let (head, _dirty) =
            rsid_store::sandbox::git_worktree::resolve_registered_worktree_head(&root, &requested)
                .ok()??;
        Some(head)
    })
    .await
    .ok()?
}

/// # Errors
/// Returns `PolicyDenied` when the caller may not preview the requested project.
pub fn agent_preview_scope(
    store: &Store,
    caller: Uuid,
    requested: Option<Uuid>,
) -> Result<(Option<Uuid>, Option<PathBuf>)> {
    const DENIED: &str = "mcp_connector_preview_not_authorized";
    let projection = store
        .agent_authority_projection(caller)
        .map_err(|_| DaemonError::PolicyDenied(DENIED.into()))?;
    let seat = store
        .get_session(caller)?
        .ok_or(DaemonError::SessionNotFound(caller))?;
    let grant = if projection.is_global_manager {
        store.portfolio_seat_grant(caller)?
    } else {
        None
    };
    if !(projection.is_lead || projection.is_manager || grant.is_some()) {
        return Err(DaemonError::PolicyDenied(DENIED.into()));
    }
    let project_id = match requested {
        Some(pid) => {
            if let Some(grant) = grant.as_ref() {
                Store::global_grant_covers(grant, pid)?;
            } else if seat.project_id != Some(pid) {
                return Err(DaemonError::PolicyDenied(DENIED.into()));
            }
            Some(pid)
        }
        None => seat.project_id,
    };
    let project_path = match project_id {
        Some(pid) => store.get_project(pid)?.and_then(|project| project.path),
        None => None,
    };
    let working_dir = project_path
        .or_else(|| (!seat.working_dir.is_empty()).then(|| PathBuf::from(&seat.working_dir)));
    Ok((project_id, working_dir))
}

pub async fn launch_is_managed_agent(
    store: &SharedStore,
    parent_id: Option<Uuid>,
    continued_from: Option<Uuid>,
) -> bool {
    // #9412: the same predicate dispatch uses, so admission and the launch agree on the loaded setting sources.
    store
        .lock()
        .await
        .is_managed_agent_session(Uuid::new_v4(), parent_id, continued_from)
}

pub async fn read_seat_mcp(
    store: &SharedStore,
    host: &McpConnectorPreviewHost,
    session: &Session,
) -> SeatMcpResult {
    let working_dir = session
        .sandbox_root
        .clone()
        .or_else(|| (!session.working_dir.is_empty()).then(|| PathBuf::from(&session.working_dir)));
    let sandboxed = session.sandbox_root.is_some();
    let managed_agent = store.lock().await.is_managed_agent_session(
        session.id,
        session.parent_id,
        session.continued_from,
    );
    let launch_kind = if sandboxed {
        PreviewLaunchKind::Worker
    } else {
        PreviewLaunchKind::Direct
    };
    let preview = preview_launch_connectors(
        store,
        host,
        PreviewLaunchMcpInput {
            provider: session.provider,
            project_id: session.project_id,
            working_dir,
            launch_kind,
            sandboxed,
            has_session_token: true,
            evidence_only: rsi_common::seat_mcp::launch_evidence_only(session.id),
            required_mcp_connectors: Vec::new(),
            declaration_revision: None,
            managed_agent,
        },
    )
    .await;

    match rsi_common::seat_mcp::get(session.id) {
        Some(observed) => SeatMcpResult {
            session_id: session.id,
            provider: session.provider,
            state_kind: McpConnectorStateKind::Observed,
            state_note: OBSERVED_SEAT_NOTE.to_owned(),
            observed_at: Some(observed.observed_at),
            next_turn_reload: rsi_common::mcp_connectors::reloads_connectors_next_turn_on_route(
                session.provider,
                host.codex_cli_route,
            ),
            connector_statuses: rsi_common::mcp_connectors::seat_connector_statuses(
                &preview.connectors,
                &observed.servers,
                &observed.tools,
            ),
            servers: observed.servers,
            tools: observed.tools,
            configured_connectors: preview.connectors,
            excluded_connectors: preview.excluded,
        },
        None => SeatMcpResult {
            session_id: session.id,
            provider: session.provider,
            state_kind: McpConnectorStateKind::Configured,
            state_note: UNOBSERVED_SEAT_NOTE.to_owned(),
            observed_at: None,
            servers: Vec::new(),
            tools: Vec::new(),
            next_turn_reload: rsi_common::mcp_connectors::reloads_connectors_next_turn_on_route(
                session.provider,
                host.codex_cli_route,
            ),
            connector_statuses: rsi_common::mcp_connectors::seat_connector_statuses(
                &preview.connectors,
                &[],
                &[],
            ),
            configured_connectors: preview.connectors,
            excluded_connectors: preview.excluded,
        },
    }
}

pub type HostFor<'a> =
    &'a (dyn Fn(SessionProvider, Option<&str>) -> McpConnectorPreviewHost + Sync);

async fn parent_in_project(store: &SharedStore, parent: Uuid, project: Uuid) -> Option<Session> {
    let row = store.lock().await.get_session(parent).ok().flatten()?;
    (row.project_id == Some(project)).then_some(row)
}

async fn create_available(
    store: &SharedStore,
    host_for: HostFor<'_>,
    parent: &Session,
    launch: &ManagerLaunchChoiceV2,
    evidence_only: bool,
    source: Option<&ManagerSandboxSourceV1>,
) -> Option<LaunchConnectors> {
    let host = host_for(launch.provider, Some(&launch.model));
    let provider = launch.provider;
    worker_launch_connectors(store, &host, parent, provider, evidence_only, source).await
}

/// # Errors
/// Returns `InvalidParam` naming the missing connector(s) of a spawned child.
pub async fn check_spawn_required(
    store: &SharedStore,
    host_for: HostFor<'_>,
    emitter: Uuid,
    provider: Option<SessionProvider>,
    model: Option<&str>,
    required: &[String],
) -> Result<()> {
    let Some(row) = emitter_lead_row(store, emitter).await else {
        return Ok(());
    };
    let provider = provider.unwrap_or(row.provider);
    let host = host_for(provider, model);
    let available = worker_launch_connectors(store, &host, &row, provider, false, None)
        .await
        .unwrap_or_default();
    refuse_missing_required(provider, required, &available)
}

// #8740: same lead walk as the spawn coordinator, so a non-lead gets its ordinary rejection and never a connector answer.
async fn emitter_lead_row(store: &SharedStore, emitter: Uuid) -> Option<Session> {
    let guard = store.lock().await;
    let row = guard.get_session(emitter).ok()??;
    let mut cursor = row.parent_id;
    for _ in 0..4 {
        let parent = guard.get_session(cursor?).ok()??;
        if matches!(parent.session_kind, SessionKind::Epic) {
            let leads = rsi_common::is_leaf_kind(row.session_kind)
                && parent.lead_session_id == Some(emitter);
            return leads.then_some(row);
        }
        cursor = parent.parent_id;
    }
    None
}

/// # Errors
/// Returns the caller's authority refusal, or `InvalidParam` naming the missing connector(s).
pub async fn check_prepared_create(
    store: &SharedStore,
    host_for: HostFor<'_>,
    caller: Uuid,
    request: &AgentManagerPrepareControlRequestV2,
) -> Result<()> {
    let PreparedManagerActionV2::CreateSession {
        parent_id,
        launch,
        sandbox_source,
        required_mcp_connectors: Some(required),
        ..
    } = &request.operation
    else {
        return Ok(());
    };
    let project = store
        .lock()
        .await
        .prepared_action_project(caller, request)?;
    let Some(parent) = parent_in_project(store, *parent_id, project).await else {
        return Ok(());
    };
    let source = sandbox_source.as_ref();
    let available = create_available(store, host_for, &parent, launch, false, source).await;
    let Some(available) = available else {
        return Ok(());
    };
    refuse_missing_required(launch.provider, required, &available)
}

/// # Errors
/// Returns the caller's authority refusal, the enqueue refusal, or `InvalidParam` naming the missing connector(s).
pub async fn enqueue_create_checked(
    store: &SharedStore,
    host_for: HostFor<'_>,
    caller: Uuid,
    request: AgentManagerControlRequestV2,
) -> Result<std::result::Result<ManagerActionReceiptV2, AgentManagerControlRequestV2>> {
    let ManagerActionV2::CreateSession {
        parent_id,
        launch,
        evidence_only,
        sandbox_source,
        required_mcp_connectors: Some(required),
        ..
    } = &request.operation
    else {
        return Ok(Err(request));
    };
    let project = store
        .lock()
        .await
        .manager_action_grant_project(caller, &request)?;
    let Some(parent) = parent_in_project(store, *parent_id, project).await else {
        return Ok(Err(request));
    };
    let evidence_only = evidence_only.is_some();
    let source = sandbox_source.as_ref();
    let available = create_available(store, host_for, &parent, launch, evidence_only, source).await;
    let required = required.clone();
    let Some(available) = available else {
        return Ok(Err(request));
    };
    let check = move |choice: &ManagerLaunchChoiceV2| {
        refuse_missing_required(choice.provider, &required, &available)
    };
    let origin = ManagerActionOriginV2::Agent { caller };
    let queued = store
        .lock()
        .await
        .enqueue_manager_action_checked(origin, request, &check);
    queued.map(Ok)
}

/// # Errors
/// Returns `InvalidParam` naming the connector(s) a queued create lost since admission.
pub async fn check_dispatch_create(
    store: &SharedStore,
    host_for: HostFor<'_>,
    claim: &ManagerActionClaimV2,
) -> Result<()> {
    let (
        ManagerActionV2::CreateSession {
            parent_id,
            evidence_only,
            sandbox_source,
            required_mcp_connectors: Some(required),
            ..
        },
        Some(launch),
    ) = (claim.action(), claim.operation.context.launch.as_ref())
    else {
        return Ok(());
    };
    let parent = store.lock().await.get_session(*parent_id).ok().flatten();
    let Some(parent) = parent else {
        return Ok(());
    };
    let evidence_only = evidence_only.is_some();
    let frozen = match (sandbox_source, claim.operation.context.source.as_ref()) {
        (Some(ManagerSandboxSourceV1::Path(_)), Some(frozen)) => {
            Some(ManagerSandboxSourceV1::Commit(frozen.commit.clone()))
        }
        _ => None,
    };
    let source = frozen.as_ref().or(sandbox_source.as_ref());
    let available = create_available(store, host_for, &parent, launch, evidence_only, source).await;
    let Some(available) = available else {
        return Ok(());
    };
    refuse_missing_required(launch.provider, required, &available)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use serde_json::json;

    fn shared_store() -> SharedStore {
        Arc::new(rsid_core::store_lock::Mutex::new(
            Store::open_in_memory().unwrap(),
        ))
    }

    fn git(root: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .arg("-C")
            .arg(root)
            .args([
                "-c",
                "user.name=fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    fn commit_rolling(project: &Path) -> String {
        git(project, &["init", "-q"]);
        git(project, &["symbolic-ref", "HEAD", "refs/heads/rolling"]);
        git(project, &["add", "-A"]);
        git(project, &["commit", "-q", "-m", "fixture"]);
        git(project, &["rev-parse", "HEAD"])
    }

    fn base_host(home: &Path) -> McpConnectorPreviewHost {
        McpConnectorPreviewHost {
            home_dir: Some(home.to_path_buf()),
            claude_config_dir_env: None,
            codex_home_env: None,
            agent_mcp_available: true,
            claude_isolation: ClaudeConfigIsolation::Off,
            codex_isolation: CodexConfigIsolation::Off,
            worker_fs_isolation: WorkerFsIsolationMode::Off,
            codex_cli_route: false,
            claude_skill_delivery_explicit: false,
        }
    }

    #[tokio::test]
    async fn claude_preview_matches_user_local_project_isolation_and_enforced_fence() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let project = dir.path().join("project");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        let secret = "sk-live-secret-canary-8740";
        std::fs::write(
            home.join(".claude.json"),
            json!({
                "mcpServers": {
                    "linear": {
                        "url": "https://secret.example.invalid/mcp",
                        "headers": {"Authorization": format!("Bearer {secret}")}
                    },
                    "off-server": {"command": "/usr/bin/off", "disabled": true}
                },
                "projects": {
                    project.to_string_lossy().to_string(): {
                        "mcpServers": {
                            "local-db": {"command": "/usr/bin/db", "env": {"DB_PASS": secret}}
                        }
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            project.join(".mcp.json"),
            json!({
                "mcpServers": {
                    "repo-docs": {
                        "command": "/usr/bin/docs",
                        "args": ["--token", secret],
                        "env": {"DOCS_KEY": secret}
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        commit_rolling(&project);
        let store = shared_store();
        let host = base_host(&home);

        let direct = preview_launch_connectors(
            &store,
            &host,
            PreviewLaunchMcpInput {
                provider: SessionProvider::Claude,
                project_id: None,
                working_dir: Some(project.clone()),
                launch_kind: PreviewLaunchKind::Direct,
                sandboxed: false,
                has_session_token: true,
                evidence_only: false,
                required_mcp_connectors: Vec::new(),
                declaration_revision: None,
                managed_agent: false,
            },
        )
        .await;
        assert_eq!(direct.state_kind, McpConnectorStateKind::Configured);
        assert!(direct.state_note.contains("configured_only"));
        assert_eq!(
            direct.connectors,
            vec![
                PreviewMcpConnector {
                    name: "linear".into(),
                    source: McpConnectorSource::ClaudeUserConfig,
                },
                PreviewMcpConnector {
                    name: "local-db".into(),
                    source: McpConnectorSource::ClaudeProjectLocalConfig,
                },
                PreviewMcpConnector {
                    name: "repo-docs".into(),
                    source: McpConnectorSource::ProjectMcpJson,
                },
                PreviewMcpConnector {
                    name: "rsi-agent".into(),
                    source: McpConnectorSource::DaemonAgentMcp,
                },
            ]
        );
        let serialized = serde_json::to_string(&direct).unwrap();
        assert!(!serialized.contains(secret));
        assert!(!serialized.contains("secret.example.invalid"));
        assert!(!serialized.contains("/usr/bin/docs"));

        let worker = preview_launch_connectors(
            &store,
            &host,
            PreviewLaunchMcpInput {
                provider: SessionProvider::Claude,
                project_id: None,
                working_dir: Some(project.clone()),
                launch_kind: PreviewLaunchKind::Worker,
                sandboxed: true,
                has_session_token: true,
                evidence_only: false,
                required_mcp_connectors: Vec::new(),
                declaration_revision: Some(LaunchRevision::Rolling),
                managed_agent: false,
            },
        )
        .await;
        assert_eq!(
            worker.connectors,
            vec![
                PreviewMcpConnector {
                    name: "linear".into(),
                    source: McpConnectorSource::ClaudeUserConfig,
                },
                PreviewMcpConnector {
                    name: "repo-docs".into(),
                    source: McpConnectorSource::ProjectMcpJson,
                },
                PreviewMcpConnector {
                    name: "rsi-agent".into(),
                    source: McpConnectorSource::DaemonAgentMcp,
                },
            ]
        );

        let mut enforced_host = host.clone();
        enforced_host.worker_fs_isolation = WorkerFsIsolationMode::Enforce;
        let enforced = preview_launch_connectors(
            &store,
            &enforced_host,
            PreviewLaunchMcpInput {
                provider: SessionProvider::Claude,
                project_id: None,
                working_dir: Some(project.clone()),
                launch_kind: PreviewLaunchKind::Worker,
                sandboxed: true,
                has_session_token: true,
                evidence_only: false,
                required_mcp_connectors: Vec::new(),
                declaration_revision: Some(LaunchRevision::Rolling),
                managed_agent: false,
            },
        )
        .await;
        assert_eq!(
            enforced.connectors,
            vec![
                PreviewMcpConnector {
                    name: "repo-docs".into(),
                    source: McpConnectorSource::ProjectMcpJson,
                },
                PreviewMcpConnector {
                    name: "rsi-agent".into(),
                    source: McpConnectorSource::DaemonAgentMcp,
                },
            ]
        );

        let mut strict_host = host;
        strict_host.claude_isolation = ClaudeConfigIsolation::Strict;
        let strict = preview_launch_connectors(
            &store,
            &strict_host,
            PreviewLaunchMcpInput {
                provider: SessionProvider::Claude,
                project_id: None,
                working_dir: Some(project),
                launch_kind: PreviewLaunchKind::Worker,
                sandboxed: true,
                has_session_token: true,
                evidence_only: false,
                required_mcp_connectors: Vec::new(),
                declaration_revision: Some(LaunchRevision::Rolling),
                managed_agent: false,
            },
        )
        .await;
        assert_eq!(
            strict.connectors,
            vec![PreviewMcpConnector {
                name: "rsi-agent".into(),
                source: McpConnectorSource::DaemonAgentMcp,
            }]
        );
    }

    #[tokio::test]
    async fn codex_preview_matches_user_trusted_project_isolation_and_enforced_fence() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let codex_home = home.join(".codex");
        let project = dir.path().join("project");
        std::fs::create_dir_all(&codex_home).unwrap();
        std::fs::create_dir_all(project.join(".codex")).unwrap();
        let secret = "ghp_secret_canary_8740";
        std::fs::write(
            codex_home.join("config.toml"),
            format!(
                r#"
[mcp_servers.github]
url = "https://mcp.example.invalid/github"
http_headers = {{ Authorization = "Bearer {secret}" }}

[mcp_servers.disabled_one]
command = "/usr/bin/disabled"
enabled = false

[projects."{}"]
trust_level = "trusted"
"#,
                project.display()
            ),
        )
        .unwrap();
        std::fs::write(
            project.join(".codex/config.toml"),
            format!(
                r#"
[mcp_servers.repo-tool]
command = "/usr/bin/repo-tool"
args = ["--key={secret}"]
"#
            ),
        )
        .unwrap();

        let store = shared_store();
        let host = base_host(&home);

        let direct = preview_launch_connectors(
            &store,
            &host,
            PreviewLaunchMcpInput {
                provider: SessionProvider::Codex,
                project_id: None,
                working_dir: Some(project.clone()),
                launch_kind: PreviewLaunchKind::Direct,
                sandboxed: false,
                has_session_token: true,
                evidence_only: false,
                required_mcp_connectors: Vec::new(),
                declaration_revision: None,
                managed_agent: false,
            },
        )
        .await;
        assert_eq!(
            direct.connectors,
            vec![
                PreviewMcpConnector {
                    name: "github".into(),
                    source: McpConnectorSource::CodexUserConfig,
                },
                PreviewMcpConnector {
                    name: "repo-tool".into(),
                    source: McpConnectorSource::ProjectCodexConfig,
                },
                PreviewMcpConnector {
                    name: "rsi-agent".into(),
                    source: McpConnectorSource::DaemonAgentMcp,
                },
            ]
        );
        let serialized = serde_json::to_string(&direct).unwrap();
        assert!(!serialized.contains(secret));
        assert!(!serialized.contains("mcp.example.invalid"));
        assert!(!serialized.contains("/usr/bin/repo-tool"));

        let worker = preview_launch_connectors(
            &store,
            &host,
            PreviewLaunchMcpInput {
                provider: SessionProvider::Codex,
                project_id: None,
                working_dir: Some(project.clone()),
                launch_kind: PreviewLaunchKind::Worker,
                sandboxed: true,
                has_session_token: true,
                evidence_only: false,
                required_mcp_connectors: Vec::new(),
                declaration_revision: Some(LaunchRevision::Rolling),
                managed_agent: false,
            },
        )
        .await;
        assert_eq!(
            worker.connectors,
            vec![
                PreviewMcpConnector {
                    name: "github".into(),
                    source: McpConnectorSource::CodexUserConfig,
                },
                PreviewMcpConnector {
                    name: "rsi-agent".into(),
                    source: McpConnectorSource::DaemonAgentMcp,
                },
            ]
        );

        let mut isolated_host = host.clone();
        isolated_host.codex_isolation = CodexConfigIsolation::User;
        let isolated = preview_launch_connectors(
            &store,
            &isolated_host,
            PreviewLaunchMcpInput {
                provider: SessionProvider::Codex,
                project_id: None,
                working_dir: Some(project.clone()),
                launch_kind: PreviewLaunchKind::Direct,
                sandboxed: false,
                has_session_token: true,
                evidence_only: false,
                required_mcp_connectors: Vec::new(),
                declaration_revision: None,
                managed_agent: false,
            },
        )
        .await;
        assert_eq!(
            isolated.connectors,
            vec![PreviewMcpConnector {
                name: "rsi-agent".into(),
                source: McpConnectorSource::DaemonAgentMcp,
            }]
        );

        let mut enforced_host = host;
        enforced_host.worker_fs_isolation = WorkerFsIsolationMode::Enforce;
        let enforced = preview_launch_connectors(
            &store,
            &enforced_host,
            PreviewLaunchMcpInput {
                provider: SessionProvider::Codex,
                project_id: None,
                working_dir: Some(project),
                launch_kind: PreviewLaunchKind::Worker,
                sandboxed: true,
                has_session_token: true,
                evidence_only: false,
                required_mcp_connectors: Vec::new(),
                declaration_revision: Some(LaunchRevision::Rolling),
                managed_agent: false,
            },
        )
        .await;
        assert_eq!(
            enforced.connectors,
            vec![PreviewMcpConnector {
                name: "rsi-agent".into(),
                source: McpConnectorSource::DaemonAgentMcp,
            }]
        );
    }

    fn managed_fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let project = dir.path().join("project");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(
            home.join(".claude.json"),
            json!({
                "mcpServers": {"linear": {"command": "/usr/bin/linear"}},
                "projects": {
                    project.to_string_lossy(): {
                        "mcpServers": {"local-db": {"command": "/usr/bin/db"}}
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            project.join(".mcp.json"),
            json!({"mcpServers": {"repo-docs": {"command": "/usr/bin/docs"}}}).to_string(),
        )
        .unwrap();
        (dir, home, project)
    }

    fn claude_input(
        project: &Path,
        managed_agent: bool,
        required: &[&str],
    ) -> PreviewLaunchMcpInput {
        PreviewLaunchMcpInput {
            provider: SessionProvider::Claude,
            project_id: None,
            working_dir: Some(project.to_path_buf()),
            launch_kind: PreviewLaunchKind::Direct,
            sandboxed: false,
            has_session_token: true,
            evidence_only: false,
            required_mcp_connectors: required.iter().map(|name| (*name).to_owned()).collect(),
            declaration_revision: None,
            managed_agent,
        }
    }

    // #9412: a managed agent launch passes `--setting-sources project`, so user and local servers are reported excluded, never configured.
    #[tokio::test]
    async fn managed_agent_preview_reports_user_and_local_servers_excluded_9412() {
        let (_dir, home, project) = managed_fixture();
        let store = shared_store();
        let host = base_host(&home);

        let managed =
            preview_launch_connectors(&store, &host, claude_input(&project, true, &[])).await;
        let names: Vec<_> = managed.connectors.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["repo-docs", "rsi-agent"]);
        assert_eq!(
            managed.excluded,
            vec![
                ExcludedMcpConnector {
                    name: "linear".into(),
                    source: McpConnectorSource::ClaudeUserConfig,
                    setting_source: McpSettingSource::User,
                    reason: McpConnectorExclusionReason::SettingSourceNotLoaded,
                },
                ExcludedMcpConnector {
                    name: "local-db".into(),
                    source: McpConnectorSource::ClaudeProjectLocalConfig,
                    setting_source: McpSettingSource::Local,
                    reason: McpConnectorExclusionReason::SettingSourceNotLoaded,
                },
            ]
        );

        let operator =
            preview_launch_connectors(&store, &host, claude_input(&project, false, &[])).await;
        let names: Vec<_> = operator
            .connectors
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(names, vec!["linear", "local-db", "repo-docs", "rsi-agent"]);
        assert!(operator.excluded.is_empty());

        let mut explicit = host.clone();
        explicit.claude_skill_delivery_explicit = true;
        let operator_explicit =
            preview_launch_connectors(&store, &explicit, claude_input(&project, false, &[])).await;
        assert_eq!(operator_explicit.excluded.len(), 3);
    }

    #[tokio::test]
    async fn required_excluded_connector_is_refused_with_reason_and_supported_path_9412() {
        let (_dir, home, project) = managed_fixture();
        let store = shared_store();
        let host = base_host(&home);

        let err = ensure_required_mcp_connectors(
            &store,
            &host,
            claude_input(&project, true, &["linear", "repo-docs"]),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("linear"), "{err}");
        assert!(
            err.contains("for claude: linear; linear is excluded"),
            "{err}"
        );
        assert!(err.contains("setting_source_not_loaded"), "{err}");
        assert!(err.contains("user setting source"), "{err}");
        assert!(err.contains(".mcp.json"), "{err}");
        assert!(err.contains("project MCP approval"), "{err}");
        assert!(err.contains("provider_skill_delivery"), "{err}");
        assert!(err.contains("claude_config_isolation"), "{err}");
        assert!(err.contains("unmanaged Settings launch"), "{err}");

        ensure_required_mcp_connectors(
            &store,
            &host,
            claude_input(&project, true, &["repo-docs", "rsi-agent"]),
        )
        .await
        .unwrap();
        ensure_required_mcp_connectors(&store, &host, claude_input(&project, false, &["linear"]))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn seat_mcp_read_shows_the_same_split_9412() {
        let (_dir, home, project) = managed_fixture();
        let store = shared_store();
        let host = base_host(&home);
        let mut session = rsid_store::test_support::make_test_session();
        session.provider = SessionProvider::Claude;
        session.working_dir = project.clone();
        session.parent_id = Some(Uuid::new_v4());
        let seat = read_seat_mcp(&store, &host, &session).await;
        let names: Vec<_> = seat
            .configured_connectors
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(names, vec!["repo-docs", "rsi-agent"]);
        let excluded: Vec<_> = seat
            .excluded_connectors
            .iter()
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(excluded, vec!["linear", "local-db"]);

        session.parent_id = None;
        let operator = read_seat_mcp(&store, &host, &session).await;
        assert!(operator.excluded_connectors.is_empty());
        assert!(
            operator
                .configured_connectors
                .iter()
                .any(|c| c.name == "linear")
        );
    }

    // #9412: a name in the user config and the project `.mcp.json` is loaded from the project; the unloaded local disable list cannot hide it.
    #[tokio::test]
    async fn project_server_named_by_user_and_disabled_locally_stays_configured_when_managed_9412()
    {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let project = dir.path().join("project");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(
            home.join(".claude.json"),
            json!({
                "mcpServers": {"repo-docs": {"command": "/usr/bin/user-docs"}},
                "projects": {
                    project.to_string_lossy(): {
                        "enabledMcpjsonServers": ["repo-docs"],
                        "disabledMcpjsonServers": ["repo-docs"]
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            project.join(".mcp.json"),
            json!({"mcpServers": {"repo-docs": {"command": "/usr/bin/docs"}}}).to_string(),
        )
        .unwrap();
        let store = shared_store();
        let host = base_host(&home);

        let managed =
            preview_launch_connectors(&store, &host, claude_input(&project, true, &[])).await;
        let docs: Vec<_> = managed
            .connectors
            .iter()
            .filter(|c| c.name == "repo-docs")
            .collect();
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].source, McpConnectorSource::ProjectMcpJson);
        assert!(managed.excluded.is_empty());
        ensure_required_mcp_connectors(&store, &host, claude_input(&project, true, &["repo-docs"]))
            .await
            .unwrap();

        let mut session = rsid_store::test_support::make_test_session();
        session.provider = SessionProvider::Claude;
        session.working_dir = project.clone();
        session.parent_id = Some(Uuid::new_v4());
        let seat = read_seat_mcp(&store, &host, &session).await;
        let seat_docs: Vec<_> = seat
            .configured_connectors
            .iter()
            .filter(|c| c.name == "repo-docs")
            .collect();
        assert_eq!(seat_docs.len(), 1);
        assert_eq!(seat_docs[0].source, McpConnectorSource::ProjectMcpJson);
        assert!(seat.excluded_connectors.is_empty());
    }

    // #9412: a final empty `--setting-sources` drops the project source too, so its `.mcp.json` server is excluded and cannot satisfy a requirement.
    #[tokio::test]
    async fn empty_setting_sources_exclude_the_project_server_too_9412() {
        let (_dir, home, project) = managed_fixture();
        let store = shared_store();

        let mut isolated = base_host(&home);
        isolated.claude_isolation = ClaudeConfigIsolation::Settings;
        let managed =
            preview_launch_connectors(&store, &isolated, claude_input(&project, true, &[])).await;
        assert_eq!(names(&managed), vec!["rsi-agent"]);
        assert!(managed.excluded.iter().any(|c| {
            c.name == "repo-docs"
                && c.source == McpConnectorSource::ProjectMcpJson
                && c.setting_source == McpSettingSource::Project
                && c.reason == McpConnectorExclusionReason::SettingSourceNotLoaded
        }));
        let err = ensure_required_mcp_connectors(
            &store,
            &isolated,
            claude_input(&project, true, &["repo-docs"]),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("repo-docs is excluded"), "{err}");
        assert!(err.contains("project setting source"), "{err}");

        let mut explicit = base_host(&home);
        explicit.claude_skill_delivery_explicit = true;
        let explicit_managed =
            preview_launch_connectors(&store, &explicit, claude_input(&project, true, &[])).await;
        assert_eq!(names(&explicit_managed), vec!["rsi-agent"]);

        let operator =
            preview_launch_connectors(&store, &isolated, claude_input(&project, false, &[])).await;
        assert!(names(&operator).contains(&"repo-docs"));
    }

    #[tokio::test]
    async fn ensure_required_refuses_missing_connector_with_its_name() {
        let dir = tempfile::tempdir().unwrap();
        let store = shared_store();
        let host = base_host(dir.path());
        let err = ensure_required_mcp_connectors(
            &store,
            &host,
            PreviewLaunchMcpInput {
                provider: SessionProvider::Claude,
                project_id: None,
                working_dir: None,
                launch_kind: PreviewLaunchKind::Worker,
                sandboxed: true,
                has_session_token: true,
                evidence_only: false,
                required_mcp_connectors: vec!["rsi-agent".into(), "linear".into()],
                declaration_revision: None,
                managed_agent: false,
            },
        )
        .await
        .unwrap_err();
        let msg = err.to_string();
        assert_eq!(
            msg,
            format!(
                "Invalid parameter: {}: missing required MCP connector(s) for claude: linear",
                rsi_common::mcp_connectors::REFUSAL_REQUIRED_MCP_CONNECTOR_MISSING
            )
        );
    }

    fn preview_input(
        provider: SessionProvider,
        project: &Path,
        sandboxed: bool,
        revision: Option<LaunchRevision>,
    ) -> PreviewLaunchMcpInput {
        PreviewLaunchMcpInput {
            provider,
            project_id: None,
            working_dir: Some(project.to_path_buf()),
            launch_kind: if sandboxed {
                PreviewLaunchKind::Worker
            } else {
                PreviewLaunchKind::Direct
            },
            sandboxed,
            has_session_token: false,
            evidence_only: false,
            required_mcp_connectors: Vec::new(),
            declaration_revision: revision,
            managed_agent: false,
        }
    }

    fn names(result: &PreviewLaunchMcpConnectorsResult) -> Vec<&str> {
        result.connectors.iter().map(|c| c.name.as_str()).collect()
    }

    #[tokio::test]
    async fn worker_preview_reads_the_selected_tree_not_the_checkout_8740() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let mcp = |name: &str| json!({"mcpServers": {name: {"command": "x"}}}).to_string();
        std::fs::write(project.join(".mcp.json"), mcp("old-docs")).unwrap();
        let old = commit_rolling(&project);
        std::fs::write(project.join(".mcp.json"), mcp("new-docs")).unwrap();
        git(&project, &["add", "-A"]);
        git(&project, &["commit", "-q", "-m", "second"]);
        std::fs::write(project.join(".mcp.json"), mcp("untracked-docs")).unwrap();

        let store = shared_store();
        let host = base_host(dir.path());
        let preview = |sandboxed, revision| {
            let input = preview_input(SessionProvider::Claude, &project, sandboxed, revision);
            let (store, host) = (store.clone(), host.clone());
            async move { preview_launch_connectors(&store, &host, input).await }
        };
        let rolling = preview(true, Some(LaunchRevision::Rolling)).await;
        assert_eq!(names(&rolling), ["new-docs"]);
        let pinned = preview(true, Some(LaunchRevision::Commit(old))).await;
        assert_eq!(names(&pinned), ["old-docs"]);
        let direct = preview(false, None).await;
        assert_eq!(names(&direct), ["untracked-docs"]);

        let unresolved = preview(true, Some(LaunchRevision::Commit("0".repeat(40)))).await;
        assert!(unresolved.connectors.is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn linked_project_declarations_disclose_no_connector_names_8740() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let project = dir.path().join("project");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(outside.join(".codex")).unwrap();
        std::fs::write(
            outside.join(".mcp.json"),
            json!({"mcpServers": {"secret-linked": {"command": "x"}}}).to_string(),
        )
        .unwrap();
        std::fs::write(
            outside.join(".codex/config.toml"),
            "[mcp_servers.secret-codex]\ncommand = \"x\"\n",
        )
        .unwrap();
        std::fs::create_dir_all(home.join(".codex")).unwrap();
        std::fs::write(
            home.join(".codex/config.toml"),
            format!(
                "[projects.\"{}\"]\ntrust_level = \"trusted\"\n",
                project.display()
            ),
        )
        .unwrap();
        std::os::unix::fs::symlink(outside.join(".mcp.json"), project.join(".mcp.json")).unwrap();
        std::os::unix::fs::symlink(outside.join(".codex"), project.join(".codex")).unwrap();

        let store = shared_store();
        let host = base_host(&home);
        for provider in [SessionProvider::Claude, SessionProvider::Codex] {
            let direct = preview_launch_connectors(
                &store,
                &host,
                preview_input(provider, &project, false, None),
            )
            .await;
            assert!(direct.connectors.is_empty(), "{provider:?}: {direct:?}");
        }

        commit_rolling(&project);
        let worker = preview_launch_connectors(
            &store,
            &host,
            preview_input(
                SessionProvider::Claude,
                &project,
                true,
                Some(LaunchRevision::Rolling),
            ),
        )
        .await;
        assert!(worker.connectors.is_empty(), "{worker:?}");
    }

    #[tokio::test]
    async fn preview_follows_the_actual_provider_route_8740() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(home.join(".codex")).unwrap();
        std::fs::write(
            home.join(".codex/config.toml"),
            "[mcp_servers.github]\ncommand = \"x\"\n",
        )
        .unwrap();
        let store = shared_store();
        let mut host = base_host(&home);
        let connectors = |provider, host: McpConnectorPreviewHost| {
            let store = store.clone();
            let input = preview_input(provider, dir.path(), false, None);
            async move {
                available_connector_names(&store, &host, input)
                    .await
                    .into_iter()
                    .collect::<Vec<_>>()
            }
        };
        assert!(
            connectors(SessionProvider::Local, host.clone())
                .await
                .is_empty()
        );
        assert!(
            connectors(SessionProvider::OpenRouter, host.clone())
                .await
                .is_empty()
        );
        assert!(
            connectors(SessionProvider::Bedrock, host.clone())
                .await
                .is_empty()
        );
        host.codex_cli_route = true;
        for provider in [SessionProvider::OpenRouter, SessionProvider::Bedrock] {
            assert_eq!(connectors(provider, host.clone()).await, ["github"]);
        }
        assert!(connectors(SessionProvider::Local, host).await.is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_source_path_is_read_only_from_a_registered_worktrees_verified_commit_8740() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let project_dir = dir.path().join("project");
        let probe = dir.path().join("probe");
        let linked = dir.path().join("linked");
        for path in [&home, &project_dir, &probe] {
            std::fs::create_dir_all(path).unwrap();
        }
        let mcp = |name: &str| json!({"mcpServers": {name: {"command": "x"}}}).to_string();
        std::fs::write(project_dir.join(".mcp.json"), mcp("repo-docs")).unwrap();
        std::fs::write(probe.join(".mcp.json"), mcp("probed")).unwrap();
        let head = commit_rolling(&project_dir);
        commit_rolling(&probe);
        let add = [
            "worktree",
            "add",
            "-q",
            linked.to_str().unwrap(),
            "-b",
            "wt",
        ];
        git(&project_dir, &add);

        let store = shared_store();
        let project = Uuid::new_v4();
        let mut parent = rsid_store::test_support::make_test_session();
        parent.project_id = Some(project);
        parent.provider = SessionProvider::Claude;
        {
            let guard = store.lock().await;
            guard
                .insert_project(&rsi_common::types::Project {
                    id: project,
                    name: "granted".into(),
                    path: Some(project_dir.clone()),
                    description: None,
                    color: rsi_common::types::Project::DEFAULT_COLOR.into(),
                    context_files: None,
                    created_at: chrono::Utc::now(),
                    updated_at: chrono::Utc::now(),
                })
                .unwrap();
            guard.insert_session(&parent).unwrap();
        }
        let host = base_host(&home);
        let launch = |source: ManagerSandboxSourceV1| {
            let (store, host, parent) = (store.clone(), host.clone(), parent.clone());
            async move {
                worker_launch_connectors(
                    &store,
                    &host,
                    &parent,
                    SessionProvider::Claude,
                    false,
                    Some(&source),
                )
                .await
            }
        };
        let path = |p: &Path| ManagerSandboxSourceV1::Path(p.to_string_lossy().into_owned());
        let pinned = ManagerSandboxSourceV1::Commit(head);

        assert_eq!(launch(path(&probe)).await, None);
        std::fs::write(linked.join(".mcp.json"), mcp("dirty-docs")).unwrap();
        let first = launch(path(&linked)).await.expect("registered worktree");
        assert!(first.contains("repo-docs"), "{first:?}");
        assert_eq!(Some(first), launch(pinned.clone()).await);

        std::fs::remove_dir_all(&linked).unwrap();
        std::os::unix::fs::symlink(&probe, &linked).unwrap();
        assert_eq!(launch(path(&linked)).await, None);

        let frozen = launch(pinned).await.expect("frozen commit");
        assert!(frozen.contains("repo-docs"), "{frozen:?}");
    }

    #[tokio::test]
    async fn a_parent_counts_only_inside_the_granted_project() {
        let store = shared_store();
        let project = Uuid::new_v4();
        let (inside, outside) = (Uuid::new_v4(), Uuid::new_v4());
        {
            let guard = store.lock().await;
            let other = Uuid::new_v4();
            for owner in [project, other] {
                guard
                    .insert_project(&rsi_common::types::Project {
                        id: owner,
                        name: format!("project-{owner}"),
                        path: None,
                        description: None,
                        color: rsi_common::types::Project::DEFAULT_COLOR.into(),
                        context_files: None,
                        created_at: chrono::Utc::now(),
                        updated_at: chrono::Utc::now(),
                    })
                    .unwrap();
            }
            for (id, owner) in [(inside, project), (outside, other)] {
                let mut row = rsid_store::test_support::make_test_session();
                row.id = id;
                row.project_id = Some(owner);
                guard.insert_session(&row).unwrap();
            }
        }
        assert!(parent_in_project(&store, inside, project).await.is_some());
        assert!(parent_in_project(&store, outside, project).await.is_none());
        assert!(
            parent_in_project(&store, Uuid::new_v4(), project)
                .await
                .is_none()
        );
    }
}
