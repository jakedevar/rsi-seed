use crate::config::RuntimeConfig;
use crate::error::{DaemonError, Result};
use crate::prompt_transport::{self as pt, PromptTransportProof as Proof};
use rsid_core::process_control::{
    BoundedLineError, BoundedLines, CaptureLimits, PROVIDER_MAX_LINE_BYTES,
    PROVIDER_MAX_STDERR_BYTES, ProcessContainment, capture_bounded_with_stdin,
    configure_tokio_process_group,
};
use rsid_store::model_control::CliExecutionCapability;
use rsid_store::model_control::registry::RuntimeExecutionRoute;
pub(crate) use rsid_store::store_support::provider_defaults::claude_effort_level;
pub(crate) use rsid_store::store_support::provider_settings::ClaudeConfigIsolation;
use rsid_store::store_support::provider_settings::ClaudePromptCacheTtl;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use tokio::process::{Child, Command};
use tokio::sync::mpsc;

pub(crate) mod model_discovery;
pub(crate) mod stderr_notice;
pub mod turn_spool;

/// The daemon-internal launch request, which lives below the providers and the
/// topology cluster in `rsid-ops` (#4257) and keeps this path.
pub use rsid_ops::launch_config::LaunchConfig;

/// MCP server name for the agent-control gateway. Claude lists its tools as
/// `mcp__rsi-agent__rsi_control_*`; Codex uses the same server name.
/// #1549: Claude Code's native wake/cron tools never fire under headless
/// `claude -p`; denying them leaves RSI's `schedule_wake` / `AgentSubmitJob`
/// as the only way to wait.
/// #6170: `Monitor` (and the background-task tools `TaskOutput`/`TaskStop`)
/// deliver their result as a later in-session notification that nothing turns
/// into a new headless turn, so a worker that ends its turn "waiting on the
/// monitor" is stranded. Wait with `AgentSubmitJob` + one `when` wake.
const CLAUDE_DISALLOWED_TOOLS_ARG: &str =
    "--disallowedTools=ScheduleWakeup,CronCreate,CronDelete,CronList,Monitor,TaskOutput,TaskStop";

/// #8784: the provider-native delegation tools RSI forbids an RSI-managed agent; denying them drops about 7.6k tokens.
pub(crate) const CLAUDE_MANAGED_AGENT_DISALLOWED_TOOLS: [&str; 4] =
    ["Agent", "Workflow", "ListAgents", "ReportFindings"];

/// #8784: an agent names the `project` source alone (an empty list also drops CLAUDE.md, claude 2.1.340).
pub(crate) const CLAUDE_MANAGED_AGENT_SETTING_SOURCES_ARGS: [&str; 2] =
    ["--setting-sources", "project"];

/// #8784: the CLI opt-out of its bundled skills (`loop`, `schedule`, `code-review`, ...).
pub(crate) const CLAUDE_BUNDLED_SKILLS_ENV: &str = "CLAUDE_CODE_DISABLE_BUNDLED_SKILLS";
pub(crate) const CLAUDE_BUNDLED_SKILLS_OFF: &str = "1";

pub const AGENT_MCP_SERVER_NAME: &str = "rsi-agent";

/// #8784: one variadic `--disallowedTools=` argument: the wake and background tools, plus delegation tools for an agent.
fn claude_disallowed_tools_arg(managed_agent: bool) -> String {
    let mut arg = CLAUDE_DISALLOWED_TOOLS_ARG.to_string();
    if managed_agent {
        for tool in CLAUDE_MANAGED_AGENT_DISALLOWED_TOOLS {
            arg.push(',');
            arg.push_str(tool);
        }
    }
    arg
}

/// #3565: the Claude Code override of its `<total_tokens>` reminder and the
/// value that turns it off. Set on every launch of a managed session.
pub(crate) const CLAUDE_TOTAL_TOKENS_REMINDER_ENV: &str = "CLAUDE_CODE_TOTAL_TOKENS_REMINDER";
pub(crate) const CLAUDE_TOTAL_TOKENS_REMINDER_OFF: &str = "off";

/// #7548: the Claude Code opt-out of the claude.ai connectors (the account's
/// Gmail, Docs and similar MCP servers) and the value that turns them off. Set
/// only on an agent launch ([`managed_agent_dispatch`]): no RSI agent flow
/// uses a connector, and the operator's own sessions keep theirs.
pub(crate) const CLAUDE_CLAUDEAI_CONNECTORS_ENV: &str = "ENABLE_CLAUDEAI_MCP_SERVERS";
pub(crate) const CLAUDE_CLAUDEAI_CONNECTORS_OFF: &str = "false";

/// #7548: the sessions whose latest dispatch check
/// ([`crate::launch_dispatch::check`], which precedes every provider spawn of
/// a fresh launch, continue and rotation) found them to be RSI-managed agents
/// (`Store::is_managed_agent_session`). Each check overwrites its session's
/// entry, so the set holds only sessions whose last check said agent. Kept
/// here, not as a `LaunchConfig` field, so the daemon's dozens of launch
/// literals stay unchanged (the `rsid` crate-size ceiling).
static MANAGED_AGENT_DISPATCHES: std::sync::Mutex<std::collections::BTreeSet<uuid::Uuid>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

/// Record the dispatch check's verdict for `session_id` (#7548).
pub(crate) fn record_managed_agent_dispatch(session_id: uuid::Uuid, managed_agent: bool) {
    let mut sessions = MANAGED_AGENT_DISPATCHES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if managed_agent {
        sessions.insert(session_id);
    } else {
        sessions.remove(&session_id);
    }
}

/// Whether this launch's session was last checked as an RSI-managed agent; a
/// launch with no RSI session id is not (#7548).
fn managed_agent_dispatch(session_id: Option<uuid::Uuid>) -> bool {
    session_id.is_some_and(|id| {
        MANAGED_AGENT_DISPATCHES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(&id)
    })
}

// #9635: Resolve the MCP server name: Seed launches use `identity::MCP_SERVER_NAME` ("seed-agent").
fn mcp_server_name(config: &LaunchConfig) -> &'static str {
    if config.seed_agent_tools {
        rsi_common::identity::MCP_SERVER_NAME
    } else {
        AGENT_MCP_SERVER_NAME
    }
}

/// #2758: the tool arguments of a read-only Claude session, in `=` form because
/// both flags are variadic. `--tools` names the built-in tools that exist at all
/// (no shell, no edit tool); it does not filter MCP tools, so the `rsi-agent`
/// server stays. `dontAsk` denies a tool that is not pre-approved, so
/// `--allowedTools` approves the same built-ins and the whole `rsi-agent`
/// server (`mcp__rsi-agent` is the server-wide rule). The `--settings` hooks
/// (custody `PreToolUse`, mail `PostToolUse`) are added separately and stay.
/// `[observed]` claude 2.1.301 `system/init`: `tools` lists the built-ins named
/// here plus `mcp__<server>__*`, and an MCP call without the allow rule is
/// denied in don't-ask mode.
fn claude_read_only_tool_args(server_name: &str) -> [String; 2] {
    let tools = rsi_common::harness_tool_policy::CLAUDE_READ_ONLY_TOOLS.join(",");
    [
        format!("--tools={tools}"),
        format!("--allowedTools={tools},mcp__{server_name}"),
    ]
}

/// Every flag a Claude launch ([`ClaudeClient::launch_inner`]) and the model
/// discovery probe ([`model_discovery::PROBE_ARGS`]) pass, as passed. The
/// provider contract canary (#2755) asks the installed CLI whether it still
/// knows each: `claude --help` is not exhaustive (it omits `--max-turns`), so a
/// flag absent from the help text is checked with an `unknown option` probe.
/// Add a flag here in the same change that passes it; the test
/// `launch_flag_list_covers_the_derived_flags` pins the flags derived from
/// other constants. `--bare` is deliberately absent and pinned absent: RSI
/// authenticates through the ambient OAuth login, which `--bare` never reads.
pub(crate) const CLAUDE_LAUNCH_FLAGS: &[&str] = &[
    "-p",
    "--output-format",
    "--input-format",
    "--verbose",
    "--permission-mode",
    "--disallowedTools",
    "--tools",
    "--allowedTools",
    "--setting-sources",
    "--strict-mcp-config",
    "--mcp-config",
    // #8739: only with the rsi-agent MCP server, and never under `dontAsk`.
    "--permission-prompt-tool",
    "--include-hook-events",
    "--settings",
    "--model",
    "--max-turns",
    "--system-prompt",
    // #6816: only when the system prompt is too large for argv.
    "--system-prompt-file",
    "--resume",
    "--effort",
    "--fallback-model",
    "--max-budget-usd",
    "--no-session-persistence",
    "--disable-slash-commands",
    "--plugin-dir",
    // #2759: only on a topology node's handoff turn.
    "--json-schema",
];

/// The `--json-schema=<schema>` argument of a handoff turn (#2759).
pub(crate) fn structured_handoff_flag() -> String {
    format!(
        "--json-schema={}",
        rsi_common::structured_handoff::structured_handoff_schema_text()
    )
}

/// Claude Code environment variable that pins every subagent's model.
pub(crate) const CLAUDE_SUBAGENT_MODEL_ENV: &str = "CLAUDE_CODE_SUBAGENT_MODEL";
/// Claude Code environment variable that caps concurrent subagents.
pub(crate) const CLAUDE_MAX_CONCURRENT_SUBAGENTS_ENV: &str = "CLAUDE_CODE_MAX_CONCURRENT_SUBAGENTS";

/// The environment a Claude launch adds for the operator's subagent caps
/// (#2763, `[source]` Claude Code sub-agents docs). Empty for the defaults.
pub(crate) fn claude_subagent_env(
    caps: &rsid_store::store_support::provider_settings::SubagentCaps,
) -> Vec<(&'static str, String)> {
    let mut env = Vec::new();
    if let Some(model) = &caps.model {
        env.push((CLAUDE_SUBAGENT_MODEL_ENV, model.clone()));
    }
    if let Some(cap) = caps.max_concurrent {
        env.push((CLAUDE_MAX_CONCURRENT_SUBAGENTS_ENV, cap.to_string()));
    }
    env
}

/// Whether two Claude model names are the same model: case-insensitive, and a
/// context-variant tag (`claude-opus-5[1m]`) does not make a different model.
pub fn same_claude_model(a: &str, b: &str) -> bool {
    use rsi_common::claude_catalog::strip_context_variant_suffix;
    strip_context_variant_suffix(a).eq_ignore_ascii_case(strip_context_variant_suffix(b))
}

// #8871: a metered launch is never unbounded; the operator's own cap replaces this one.
const CLAUDE_DEFAULT_METERED_BUDGET_USD: f64 = 50.0;

fn claude_billing_cap(
    runtime: &crate::config::RuntimeConfig,
    model: Option<&str>,
    login: rsi_common::provider_login::ProviderLoginMethod,
) -> Option<f64> {
    let modes = runtime.provider_billing_modes.read();
    let mode = rsi_common::provider_billing::resolve(
        "Claude",
        model,
        modes.get("claude_billing_mode").map(String::as_str),
        Some(login.as_str()),
    );
    mode.is_metered().then(|| {
        runtime
            .claude_max_budget_usd()
            .unwrap_or(CLAUDE_DEFAULT_METERED_BUDGET_USD)
    })
}

/// The `--fallback-model` chain a Claude CLI launch of `model` passes (#2762):
/// the operator's `claude_fallback_models` without the session's own model
/// (the CLI refuses a fallback equal to the main model and would not start),
/// and empty for a Bedrock-routed model, whose names live in another
/// namespace. Also the set of models whose appearance next to the session's
/// own in a result's `modelUsage` means a fallback ran.
pub fn claude_fallback_chain_for(model: Option<&str>, chain: &[String]) -> Vec<String> {
    if model.and_then(crate::bedrock::bedrock_vendor).is_some() {
        return Vec::new();
    }
    chain
        .iter()
        .filter(|candidate| model.is_none_or(|own| !same_claude_model(own, candidate)))
        .cloned()
        .collect()
}

/// The Seed tool server's arguments, the same under every provider. A session
/// with a scratch directory names the file there that keeps why the server
/// refused to start.
pub(crate) fn seed_agent_mcp_args(config: &LaunchConfig) -> Vec<String> {
    use rsi_common::identity;
    use rsi_common::session_profile::{ControlToolsMode, ON_DEMAND_MCP_ARG, profile_spec};

    let mut args = vec!["--seed".to_string()];
    if let Some(scratch) = &config.execution_scratch {
        let record = scratch.temp().join(identity::REFUSAL_RECORD_FILENAME);
        args.push(identity::REFUSAL_RECORD_ARG.to_string());
        args.push(record.to_string_lossy().into_owned());
    }
    let provider = config
        .provider
        .unwrap_or(rsi_common::types::SessionProvider::Claude);
    if profile_spec(provider, config.session_profile).control_tools == ControlToolsMode::OnDemand {
        args.push(ON_DEMAND_MCP_ARG.to_string());
    }
    args
}

/// The `seed-agent-mcp` binary installed next to the running daemon.
fn daemon_sibling_agent_mcp_path() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()?
        .parent()
        .map(|directory| directory.join(rsi_common::identity::HELPER_AGENT_MCP))
}

/// Stamp the exact daemon-owned execution environment shared by every CLI
/// provider.  Scratch revalidation happens at the final command-construction
/// boundary so replacement or mount drift cannot reach a child process.
///
/// This is also the shared credential-scrub chokepoint (Claude, Codex, AGY
/// and the `CodexAppServer` `build_app_server_command`): see
/// [`crate::vault::scrub_credential_env`].
pub(crate) fn stamp_execution_environment(
    cmd: &mut Command,
    config: &LaunchConfig,
    invocation_id: uuid::Uuid,
) -> Result<()> {
    use rsi_common::identity;

    if let Some(session_id) = config.rsi_session_id {
        cmd.env(identity::ENV_SESSION_ID, session_id.to_string());
        if config.cargo_target_dir.is_some() || config.execution_scratch.is_some() {
            if let Some(cwd) = &config.working_dir {
                let mut env: std::collections::HashMap<_, _> =
                    rsi_common::identity::env_for_child().into_iter().collect();
                for (key, value) in cmd.as_std().get_envs() {
                    if let Some(value) = value {
                        env.insert(key.to_owned(), value.to_owned());
                    } else {
                        env.remove(key);
                    }
                }
                cmd.envs(rsid_core::git_worker_identity::fallback(
                    cwd,
                    session_id,
                    &env.into_iter().collect::<Vec<_>>(),
                ));
            }
        }
    }
    cmd.env(identity::ENV_MODEL_INVOCATION_ID, invocation_id.to_string());
    if let Some(socket_path) = &config.rsi_socket {
        cmd.env(identity::ENV_SOCKET, socket_path.as_os_str());
    }
    if let Some(token) = &config.rsi_session_token {
        cmd.env(identity::ENV_SESSION_TOKEN, token.expose_for_transport());
    }
    // Hub #4702: the project's Python policy for the agent shell hook.
    cmd.env(
        rsi_common::python_policy::ENV_PYTHON_POLICY,
        crate::python_policy::effective(config.project_id).as_str(),
    );
    if let Some(role) = config.session_kind.and_then(claude_agent_role_for_kind) {
        cmd.env(identity::ENV_CLAUDE_AGENT_ROLE, role);
    }
    if let Some(scratch) = &config.execution_scratch {
        scratch.revalidate()?;
        cmd.env(
            identity::ENV_PROCESS_OWNERSHIP_NAMESPACE,
            identity::process_ownership_namespace(),
        );
        cmd.env(identity::ENV_CARGO_TARGET_DIR, scratch.target());
        cmd.envs(scratch.temp_env());
        scratch.stamp_build_env(cmd);
    } else if let Some(dir) = &config.cargo_target_dir {
        // Compatibility for pre-existing internally-constructed sandbox
        // configs; normal Slice 8 paths always carry a descriptor.
        cmd.env(identity::ENV_CARGO_TARGET_DIR, dir);
    }
    // #694 K1: no provider API key reaches an agent-facing CLI by
    // inheritance. A route credential the launch explicitly injected (Codex
    // fallback only) survives; every other slot/generic var is removed.
    crate::vault::scrub_credential_env(cmd);
    Ok(())
}

/// Point Claude Code at Amazon Bedrock when `config.model` is a Bedrock Claude
/// model ID (`[<geo>.]anthropic.claude-*`); otherwise leave `cmd` untouched.
///
/// Claude Code reads `CLAUDE_CODE_USE_BEDROCK`, `AWS_REGION` and the Bedrock
/// API key from its environment. The key is injected through the vault so the
/// exposure is recorded; unlike Codex, Claude Code's tool shells inherit it
/// (its subprocess scrub forces the `default` permission mode).
pub(crate) fn apply_bedrock_launch_env(
    cmd: &mut Command,
    config: &LaunchConfig,
    vault: &crate::vault::VaultHandle,
) -> Result<()> {
    let is_bedrock_claude = config
        .model
        .as_deref()
        .and_then(crate::bedrock::bedrock_vendor)
        == Some(crate::bedrock::BedrockVendor::Anthropic);
    if !is_bedrock_claude {
        return Ok(());
    }
    let region = crate::bedrock::region().map_err(DaemonError::Process)?;
    let resolved = crate::bedrock::credential_from(vault).map_err(DaemonError::Process)?;
    cmd.env("CLAUDE_CODE_USE_BEDROCK", "1");
    cmd.env("AWS_REGION", region);
    vault.inject_cli_credential(
        cmd,
        crate::vault::Slot::Bedrock,
        crate::bedrock::BEDROCK_ENV,
        &resolved.secret,
        rsi_common::provider_credentials::CliExposureConsumer::SessionClaudeCli,
        rsi_common::provider_credentials::CliExposureReason::Route,
    );
    Ok(())
}

/// hub #2919: the `--system-prompt` value of one Claude launch.
///
/// Without a `SessionStart` hook (`session_start_hook` false, the default
/// `provider_lifecycle_hooks`) this is exactly `config.system_prompt`. With one,
/// a prompt that starts with the session's startup preamble
/// ([`crate::provider_preamble::startup_parts`] for its kind and working
/// directory, the head a fresh launch composes) passes the rest only and
/// defers the preamble to the hooks, split at startup part boundaries when it
/// exceeds the per-hook cap. An indivisible part over that cap keeps the prompt. Any other launch (a resumed
/// turn) puts back a preamble the hook never delivered, in front of its prompt,
/// unless the prompt already starts with it.
/// #9599: resolve the `--system-prompt` value of one Claude launch, prepending
/// deterministic local grown instructions for tokenless Seed launches and
/// failing closed if `<SEED_HOME>/grown/instructions` is tampered or invalid.
pub(crate) fn claude_launch_system_prompt_checked(
    config: &LaunchConfig,
    session_start_hook: bool,
) -> Result<Option<String>> {
    let grown = rsid_ops::seed_instructions::for_tokenless_seed_launch(config)?;
    let profile_prompt = rsi_common::session_profile::compose_profile_system_prompt(
        rsi_common::types::SessionProvider::Claude,
        config.session_profile,
        config.working_dir.as_deref(),
    );
    let base = if !config.inject_harness_preamble {
        match (profile_prompt, config.system_prompt.as_deref()) {
            (None, explicit) => explicit.map(str::to_string),
            (Some(p), None | Some("")) => Some(p),
            (Some(p), Some(explicit)) => Some(format!("{p}\n\n{explicit}")),
        }
    } else {
        let harness = claude_harness_system_prompt(config, session_start_hook);
        match (profile_prompt, harness) {
            (None, h) => h,
            (Some(p), None) => Some(p),
            (Some(p), Some(h)) => Some(format!("{p}\n\n{h}")),
        }
    };
    Ok(rsid_ops::seed_instructions::merge_system_prompt(
        grown.as_ref(),
        base.as_deref(),
    ))
}

#[cfg(test)]
pub(crate) fn claude_launch_system_prompt(
    config: &LaunchConfig,
    session_start_hook: bool,
) -> Option<String> {
    claude_launch_system_prompt_checked(config, session_start_hook)
        .ok()
        .flatten()
}

fn claude_harness_system_prompt(config: &LaunchConfig, session_start_hook: bool) -> Option<String> {
    let Some(session_id) = config.rsi_session_id else {
        return config.system_prompt.clone();
    };
    let prompt = config.system_prompt.as_deref();
    if session_start_hook && let Some(split) = split_startup_preamble(config, prompt) {
        return deferred_or_kept(session_id, prompt, split);
    }
    let Some(preamble) = crate::session_start_preamble::take_undelivered(session_id) else {
        return config.system_prompt.clone();
    };
    if prompt.is_some_and(|prompt| prompt.starts_with(&preamble)) {
        return config.system_prompt.clone();
    }
    tracing::warn!(%session_id, "SessionStart hook did not deliver the preamble; it goes back in the prompt");
    Some(match prompt {
        Some(prompt) => format!("{preamble}\n\n{prompt}"),
        None => preamble,
    })
}

fn match_startup_preamble(
    prompt: &str,
    parts: Vec<String>,
) -> Option<(Vec<String>, Option<String>)> {
    if parts.is_empty() {
        return None;
    }
    let preamble = parts.join("\n\n");
    if prompt == preamble {
        return Some((parts, None));
    }
    let rest = prompt.strip_prefix(&format!("{preamble}\n\n"))?.to_string();
    Some((parts, Some(rest)))
}

/// `(parts, rest)` when `prompt` starts with the session's startup preamble.
fn split_startup_preamble(
    config: &LaunchConfig,
    prompt: Option<&str>,
) -> Option<(Vec<String>, Option<String>)> {
    let prompt = prompt?;
    let mut parts = crate::provider_preamble::startup_parts(
        config.session_kind.unwrap_or_default(),
        config.working_dir.as_deref()?,
    );
    if let Some(split) = match_startup_preamble(prompt, parts.clone()) {
        return Some(split);
    }
    if crate::provider_preamble::render_verified_node_preamble(&mut parts) {
        return match_startup_preamble(prompt, parts);
    }
    None
}

fn deferred_or_kept(
    session_id: uuid::Uuid,
    prompt: Option<&str>,
    (parts, rest): (Vec<String>, Option<String>),
) -> Option<String> {
    if !crate::session_start_preamble::defer_parts(session_id, &parts) {
        tracing::info!(%session_id, "preamble part over the SessionStart context cap; it stays in the prompt");
        return prompt.map(str::to_string);
    }
    rest
}

/// The `seed-rpc` binary installed next to the running daemon: the only
/// executable a boundary-mail hook may run (#1183 review). Never resolved from
/// `PATH`, so a workspace-controlled binary cannot receive the session token.
pub(crate) fn daemon_sibling_rsi_rpc_path() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()?
        .parent()
        .map(|directory| directory.join(rsi_common::identity::HELPER_RPC))
}

/// The shell command a boundary-mail hook runs: `'<abs seed-rpc>'
/// boundary-mail-hook [args]`, or `None`
/// unless `rsi_rpc` is an existing absolute file whose UTF-8 path can be
/// single-quoted safely. The Codex CLI launch installs the same command.
pub(crate) fn boundary_mail_hook_command(rsi_rpc: Option<&Path>, args: &[&str]) -> Option<String> {
    let Some(path) = rsi_rpc
        .filter(|path| path.is_absolute() && path.is_file())
        .and_then(Path::to_str)
        .filter(|path| !path.contains('\'') && !path.contains('\n'))
    else {
        return None;
    };
    let mut command = format!(
        "'{path}' {}",
        rsi_common::boundary_mail_hook::HOOK_SUBCOMMAND
    );
    for arg in args {
        command.push(' ');
        command.push_str(arg);
    }
    Some(command)
}

// #9658: Format a validated Seed boundary-mail hook command using the unified `worker_isolation`
// #9658: helper/parent-dir trust standard and a provider-specific mode flag.
fn seed_boundary_mail_hook_command_with_flag(rsi_rpc: Option<&Path>, flag: &str) -> Option<String> {
    let trusted = crate::worker_isolation::trusted_seed_helper_executable(rsi_rpc?)?;
    let path = trusted
        .to_str()
        .filter(|path| !path.contains('\'') && !path.contains('\n'))?;
    Some(format!(
        "'{path}' --seed {} {flag}",
        rsi_common::boundary_mail_hook::HOOK_SUBCOMMAND,
    ))
}

/// The shell command a Seed Claude boundary-mail hook runs (#9658):
/// `'<abs seed-rpc>' --seed boundary-mail-hook --no-spill`, preserving
/// `HookOutputDialect::Claude` (`#7082` forged-envelope escaping and `#7300`
/// credential redaction) while suppressing `[rsi-spill]`.
pub(crate) fn seed_claude_boundary_mail_hook_command(rsi_rpc: Option<&Path>) -> Option<String> {
    seed_boundary_mail_hook_command_with_flag(
        rsi_rpc,
        rsi_common::boundary_mail_hook::NO_SPILL_FLAG,
    )
}

/// The shell command a Seed Codex boundary-mail hook runs (#9658):
/// `'<abs seed-rpc>' --seed boundary-mail-hook --mail-only`, keeping
/// `HookOutputDialect::Codex` (mail delivery only, no `updatedToolOutput`).
pub(crate) fn seed_codex_boundary_mail_hook_command(rsi_rpc: Option<&Path>) -> Option<String> {
    seed_boundary_mail_hook_command_with_flag(
        rsi_rpc,
        rsi_common::boundary_mail_hook::MAIL_ONLY_FLAG,
    )
}

pub(crate) fn required_boundary_mail_hook_command(
    path: Option<&Path>,
    args: &[&str],
) -> Result<String> {
    boundary_mail_hook_command(path, args).ok_or_else(|| {
        DaemonError::Process(format!(
            "trusted seed-rpc sibling missing or unusable ({path:?}); install seed-rpc next to rsid and restart the daemon"
        ))
    })
}

/// Maps a `SessionKind` to the `$CLAUDE_AGENT_ROLE` value expected by
/// `tools/git-hooks/pre-commit` (RSI-021 branch/path invariant gate).
///
///   - implementer leaves (`Standard`, `TaskRabbit`, `Bug`, `Task`,
///     `Feature`, `Refactor`) -> `pipeline-implement` (must not commit on
///     main/master — matches rsi sandbox-branch reality)
///   - container kinds (`Group`, `Epic`) never spawn a provider subprocess
///     (`rsi_common::types::is_leaf_kind`) -> `None`, like any future
///     variant not yet classified here
///
/// Single mapping site shared by every provider's env stamping
/// (`claude.rs`, `codex.rs`, `agy.rs`, `codex_app_server.rs`).
#[must_use]
pub const fn claude_agent_role_for_kind(
    kind: rsi_common::types::SessionKind,
) -> Option<&'static str> {
    use rsi_common::types::SessionKind;
    match kind {
        SessionKind::Standard
        | SessionKind::TaskRabbit
        | SessionKind::Bug
        | SessionKind::Task
        | SessionKind::Feature
        | SessionKind::Refactor => Some("pipeline-implement"),
        _ => None,
    }
}

/// Raw event from Claude's stream-json output (defined in `rsid-harness`, #2616,
/// because the harness tool context carries it).
pub use rsid_harness::stream::StreamEvent;

/// Wraps a running Claude CLI process (without the event receiver).
/// The receiver is returned separately to avoid lock contention.
pub struct CliTurnProcess {
    child: Option<Child>,
    stop: rsid_core::process_control::WorkerStopHandle,
    pub detached: Option<turn_spool::DetachedTurn>,
    codex_private_history: bool,
    prompt_transport: Proof,
}

pub type ClaudeProcess = CliTurnProcess;

impl CliTurnProcess {
    pub fn direct(child: Child, stop: rsid_core::process_control::WorkerStopHandle) -> Self {
        Self {
            child: Some(child),
            stop,
            detached: None,
            codex_private_history: false,
            prompt_transport: Default::default(),
        }
    }

    pub(crate) fn with_prompt_transport(mut self, p: Proof) -> Self {
        self.prompt_transport = p;
        self
    }
    pub fn prompt_transport_proven(&self) -> bool {
        self.detached.is_none() && self.prompt_transport.is_proven()
    }

    pub(crate) fn with_private_codex_history(mut self, private: bool) -> Self {
        self.codex_private_history = private;
        self
    }

    pub fn uses_private_codex_history(&self) -> bool {
        self.codex_private_history
            || self
                .detached
                .as_ref()
                .is_some_and(turn_spool::DetachedTurn::uses_private_codex_history)
    }

    #[cfg(any(test, feature = "test-seam"))]
    pub fn from_child_for_route_test(child: Child) -> Self {
        let stop = rsid_core::process_control::WorkerStopHandle::new(child.id(), None);
        Self::direct(child, stop)
    }

    #[cfg(any(test, feature = "test-seam"))]
    pub fn detached_for_test(child: Child, turn: turn_spool::DetachedTurn) -> Self {
        Self::detached_child(child, turn)
    }

    pub(crate) fn detached_child(child: Child, mut turn: turn_spool::DetachedTurn) -> Self {
        turn.set_spawned_pid(child.id());
        let stop = rsid_core::process_control::WorkerStopHandle::new(child.id(), None)
            .with_escape_sweep(turn.escape_sweep());
        Self {
            stop,
            child: Some(child),
            detached: Some(turn),
            codex_private_history: false,
            prompt_transport: Default::default(),
        }
    }

    /// Send SIGINT to gracefully interrupt the session.
    pub fn interrupt(&self) -> Result<()> {
        if let Some(turn) = &self.detached {
            return turn.signal(nix::sys::signal::Signal::SIGINT);
        }
        if let Some(pid) = self.child.as_ref().and_then(Child::id) {
            nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(pid as i32),
                nix::sys::signal::Signal::SIGINT,
            )
            .map_err(|e| DaemonError::Process(format!("Failed to send SIGINT: {}", e)))?;
        }
        Ok(())
    }

    /// Force kill the process.
    pub async fn kill(&mut self) -> Result<()> {
        if let Some(turn) = self.detached.clone() {
            if turn.is_handed_off() {
                return Ok(());
            }
            let stop = async {
                turn.custody(uuid::Uuid::nil(), uuid::Uuid::nil()).await?;
                turn.signal(nix::sys::signal::Signal::SIGQUIT)?;
                tokio::time::timeout(std::time::Duration::from_secs(5), self.wait())
                    .await
                    .map_err(|_| DaemonError::Process("turn shim force stop timed out".into()))??;
                Ok::<_, DaemonError>(())
            }
            .await;
            match stop {
                Ok(()) => {
                    // The shim only signals its own process group; escaped
                    // descendants die with the recorded scope (#2007).
                    turn.kill_recorded_scope();
                    return Ok(());
                }
                Err(error) => {
                    // Shutdown may hand custody off while this bounded stop
                    // awaits identity or exit. Its new owner must not be killed.
                    if turn.is_handed_off() {
                        return Ok(());
                    }
                    tracing::warn!(%error, "Turn shim stop failed; killing the owned child process group");
                    turn.kill_recorded_scope();
                }
            }
        }
        if let Some(child) = self.child.as_mut() {
            rsid_ops::process_scope::kill_worker_child(child, &self.stop).await
        } else {
            Err(DaemonError::Process(
                "adopted turn could not be stopped safely".into(),
            ))
        }
    }

    /// Wait for the process to exit.
    pub async fn wait(&mut self) -> Result<std::process::ExitStatus> {
        if let Some(child) = self.child.as_mut() {
            return Ok(self.stop.wait(child).await?);
        }
        loop {
            if let Some(status) = self.try_wait()? {
                return Ok(status);
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    /// OS pid of the provider child, `None` once it was reaped.
    pub fn pid(&self) -> Option<u32> {
        self.child
            .as_ref()
            .and_then(Child::id)
            .or_else(|| self.detached.as_ref().and_then(|t| t.pid()))
    }

    /// Arm an RAII guard that terminates the owned child cohort (scope and
    /// process group) if dropped before being disarmed (#9522, #4926).
    pub fn terminate_on_drop(&self) -> rsid_core::process_control::WorkerTerminateGuard {
        self.stop.terminate_on_drop()
    }

    /// Check if the process is still running.
    pub fn try_wait(&mut self) -> Result<Option<std::process::ExitStatus>> {
        if let Some(child) = self.child.as_mut() {
            return Ok(self.stop.try_wait(child)?);
        }
        let turn = self.detached.as_ref().expect("adopted handle has custody");
        let status = turn.exit_status()?;
        // #7350 W1: an adopted turn is swept from its poll, as a launched one is by its handle.
        self.stop
            .adopted_turn_progress(turn.pid(), status.is_some());
        Ok(status)
    }

    pub fn adopt(turn: turn_spool::DetachedTurn) -> Self {
        Self {
            child: None,
            stop: rsid_core::process_control::WorkerStopHandle::new(None, None)
                .with_escape_sweep(turn.escape_sweep()),
            detached: Some(turn),
            codex_private_history: false,
            prompt_transport: Default::default(),
        }
    }
}

impl Drop for CliTurnProcess {
    fn drop(&mut self) {
        self.stop.release();
    }
}

/// Client for interacting with the Claude CLI.
pub struct ClaudeClient {
    binary_path: PathBuf,
    /// Daemon-global runtime settings, shared with every other holder of the
    /// same `Arc`. Read live in [`ClaudeClient::launch`] so an
    /// `UpdateDaemonConfig` mutation takes effect on the next spawn without a
    /// daemon restart — the same contract `CodexClient` has for
    /// `codex_sandbox_mode`.
    ///
    /// `None` = discovery-only client (see [`ClaudeClient::for_discovery`]),
    /// which never spawns a session subprocess.
    runtime_config: Option<Arc<RuntimeConfig>>,
    /// Daemon-installed `seed-agent-mcp` sibling that exposes the typed
    /// `rsi_control_*` tools to a tokened session (see
    /// [`ClaudeClient::agent_mcp_config`]). `None` for discovery/test clients.
    agent_mcp_path: Option<PathBuf>,
    /// Daemon-installed `seed-rpc` sibling the #1049 boundary-mail hook runs.
    /// `None` (discovery/test clients, or not installed) installs no hook.
    boundary_mail_hook_path: Option<PathBuf>,
}

/// Validate `config.effort` before it reaches `--effort`.
///
/// An unknown `--effort` VALUE is not rejected by the CLI: it prints
/// `Warning: Unknown --effort value '<x>' — ignoring it and using the default
/// effort.` on stderr and runs anyway (V-006). That warning only reaches the
/// operator at end-of-stream as a "Provider diagnostic", and nothing corrects
/// the `effort` RSI persisted — so the session record says `ultra` while the
/// model ran at the default. `ultra` is in RSI's own vocabulary
/// (`normalize_orchestration_max_child_effort`) and `AgentSpawnChild.effort`
/// has no enum, so the hardest-classified work was the most likely to silently
/// downgrade.
///
/// Rejecting the launch matches the Codex path, which already fails an
/// unsupported effort with `InvalidParam`
/// (`validated_codex_reasoning_effort`), and keeps the two providers
/// symmetric. Silently dropping the flag was rejected as a fix: it reproduces
/// the same "record and behavior disagree" defect one layer up.
///
/// #2768: `ladder` is the model's own ladder from the CLI's `initialize`
/// reply ([`model_discovery::known_effort_ladder`]). When it is known it is
/// the whole truth: a level it omits (`max` on a smaller model) is refused and
/// a level it lists is passed, `ultracode` included. When it is unknown (no
/// probe yet, or the reply did not describe the model) the compiled
/// `low..max` list applies, and `ultracode` is refused because the CLI has not
/// reported it for this model.
fn validated_claude_effort(
    config: &LaunchConfig,
    ladder: Option<&[String]>,
) -> Result<Option<String>> {
    // #4566: one decision for the adapter and the effort-ceiling invariant.
    rsi_common::model_control::claude_launch_effort(
        config.effort.as_deref(),
        config.model.as_deref(),
        ladder,
    )
    .map_err(DaemonError::InvalidParam)
}

/// #289: the live ladder the store's successor-seat check reads: the last
/// good probe of the Claude binary a launch would use, or `None`.
fn live_effort_ladder_for_store(model: &str) -> Option<Vec<String>> {
    let binary_path = crate::provider_cli::resolve("claude")?;
    model_discovery::known_effort_ladder(&binary_path, Some(model))
}

/// #289: let rsid-store judge a successor seat's Claude effort by the live
/// ladder, as [`validated_claude_effort`] does. Called once at daemon start.
pub fn install_live_effort_ladder_source() {
    rsid_store::store_support::provider_defaults::install_claude_effort_ladder_source(
        live_effort_ladder_for_store,
    );
    rsi_common::model_utils::install_live_effort_ladder_source(live_effort_ladder_for_admission);
}

/// #4512: the live ladder manager admission and the effort pin read
/// (`rsi_common::model_utils::live_effort_ladder`): the same probes the
/// Claude and Codex launch validation read ([`validated_claude_effort`],
/// `codex::validated_codex_reasoning_effort`). Any other provider has none.
fn live_effort_ladder_for_admission(
    provider: rsi_common::types::SessionProvider,
    model: &str,
) -> Option<Vec<String>> {
    use rsi_common::types::SessionProvider;
    match provider {
        SessionProvider::Claude => live_effort_ladder_for_store(model),
        SessionProvider::Codex | SessionProvider::CodexAppServer => {
            let binary_path = crate::provider_cli::resolve("codex")?;
            crate::codex_live_catalog::known_effort_ladder(&binary_path, model)
        }
        _ => None,
    }
}

impl ClaudeClient {
    #[cfg(any(test, feature = "test-seam"))]
    pub fn with_binary_path_for_test(binary_path: PathBuf) -> Self {
        Self {
            binary_path,
            runtime_config: None,
            agent_mcp_path: None,
            boundary_mail_hook_path: None,
        }
    }

    /// Supply the trusted hook fixture for a tokened test launch.
    #[cfg(any(test, feature = "test-seam"))]
    pub fn with_boundary_mail_hook_path_for_test(mut self, path: PathBuf) -> Self {
        self.boundary_mail_hook_path = Some(path);
        self
    }

    /// Create a new client, finding the Claude binary in PATH.
    pub fn new(runtime_config: Arc<RuntimeConfig>) -> Result<Self> {
        let binary_path =
            crate::provider_cli::resolve("claude").ok_or(DaemonError::ClaudeBinaryNotFound)?;

        tracing::info!(path = %binary_path.display(), "Found Claude binary");
        Ok(Self {
            binary_path,
            runtime_config: Some(runtime_config),
            agent_mcp_path: daemon_sibling_agent_mcp_path(),
            boundary_mail_hook_path: daemon_sibling_rsi_rpc_path(),
        })
    }

    /// Build a client for model discovery only.
    ///
    /// Discovery starts no model turn (see [`ClaudeClient::discover_models`]):
    /// its one `initialize` probe runs in a neutral directory, so it has no
    /// working directory to isolate and needs no runtime config. Calling [`ClaudeClient::launch`]
    /// on such a client is still safe: a missing runtime config resolves to
    /// [`ClaudeConfigIsolation::Off`], i.e. the pre-feature argv.
    pub fn for_discovery() -> Result<Self> {
        let binary_path =
            crate::provider_cli::resolve("claude").ok_or(DaemonError::ClaudeBinaryNotFound)?;

        Ok(Self {
            binary_path,
            runtime_config: None,
            agent_mcp_path: None,
            boundary_mail_hook_path: None,
        })
    }

    /// The `--mcp-config` payload that gives a tokened session the typed
    /// `rsi_control_*` tools, or `None` when the session carries no authority
    /// token or the gateway binary is not installed.
    ///
    /// Mirrors the Codex path (`CodexClient::build_cmd`): the server is the
    /// daemon-installed sibling (never resolved from PATH, so a mutable
    /// workspace binary cannot become an authority bridge), it is passed as a
    /// session-ephemeral CLI argument (never written to a settings file), and
    /// the token is NOT in the payload. `seed-agent-mcp` reads
    /// `SEED_SESSION_TOKEN`/`SEED_SOCKET` from the environment it inherits from
    /// the Claude CLI, which [`stamp_execution_environment`] stamped
    /// `[observed]` (claude 2.1.x: a `--mcp-config` stdio server resolved
    /// `rsi_control_status` to the caller's session with no `env` block).
    ///
    /// A missing gateway degrades to `seed-rpc` over Bash instead of failing
    /// the launch.
    /// #8739: whether this launch holds proof for the gateway and CLI it starts; the reason it does not is kept for the session's record.
    fn hook_ask_proven(&self, config: &LaunchConfig) -> bool {
        let (Some(session_id), Some(_), Some(gateway)) = (
            config.rsi_session_id,
            config.rsi_session_token.as_ref(),
            self.agent_mcp_path
                .as_deref()
                .filter(|path| path.is_absolute() && path.is_file()),
        ) else {
            return false;
        };
        match crate::hook_ask_gate::proven(gateway, &self.binary_path) {
            Ok(()) => {
                crate::hook_ask_gate::clear_unavailable(session_id);
                true
            }
            Err(reason) => {
                crate::hook_ask_gate::note_unavailable(session_id, reason);
                false
            }
        }
    }

    fn agent_mcp_config(&self, config: &LaunchConfig, hook_ask_tool: bool) -> Option<String> {
        config.rsi_session_id?;
        config.rsi_session_token.as_ref()?;
        // #9658: Reject symlinked `seed-agent-mcp` in Seed mode to match `worker_isolation.rs`.
        let Some(path) = self
            .agent_mcp_path
            .as_deref()
            .filter(|path| {
                if !path.is_absolute() {
                    return false;
                }
                if config.seed_agent_tools {
                    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_file())
                } else {
                    path.is_file()
                }
            })
            .and_then(Path::to_str)
        else {
            tracing::warn!(
                path = ?self.agent_mcp_path,
                "seed-agent-mcp sibling missing; Claude session gets no native rsi_control tools"
            );
            return None;
        };
        // #8739: the CLI exits at start unless its permission prompt tool is listed, so the launch asks for it by argument.
        // #9635: Seed launches register under `identity::MCP_SERVER_NAME` ("seed-agent") with `args: ["--seed"]`.
        let server_name = mcp_server_name(config);
        let args = if config.seed_agent_tools {
            seed_agent_mcp_args(config)
        } else if hook_ask_tool {
            vec![rsi_common::hook_ask::GATEWAY_ARG.to_string()]
        } else {
            Vec::new()
        };
        Some(
            serde_json::json!({
                "mcpServers": {
                    (server_name): {
                        "type": "stdio",
                        "command": path,
                        "args": args,
                    }
                }
            })
            .to_string(),
        )
    }

    /// #2766: the lifecycle hooks the operator enabled, read at each launch.
    /// No runtime config (a test client) installs none.
    fn lifecycle_hooks(&self) -> rsi_common::provider_lifecycle_hooks::LifecycleHookSet {
        self.runtime_config
            .as_ref()
            .map(|runtime_config| runtime_config.provider_lifecycle_hooks())
            .unwrap_or_default()
    }

    /// #2767: whether this launch delivers its repository skills explicitly
    /// (`provider_skill_delivery = explicit`). `false` for the default `ambient`
    /// and for no runtime config (a test client): argv unchanged.
    fn skill_delivery_explicit(&self) -> bool {
        self.runtime_config
            .as_ref()
            .is_some_and(|runtime_config| runtime_config.provider_skill_delivery().is_explicit())
    }

    /// Resolve the operator's configured isolation policy for this spawn.
    ///
    /// Read fresh on every launch so an `UpdateDaemonConfig` mutation applies
    /// to the next session without a daemon restart.
    fn config_isolation(&self) -> ClaudeConfigIsolation {
        let Some(runtime_config) = self.runtime_config.as_ref() else {
            return ClaudeConfigIsolation::Off;
        };
        let raw = runtime_config.claude_config_isolation.read().clone();
        // Defensive fallback — `update_field` validates on write, so an
        // unparseable value should never reach here. Failing to `Off` keeps a
        // corrupted setting from silently changing launch behavior.
        ClaudeConfigIsolation::parse(&raw).unwrap_or(ClaudeConfigIsolation::Off)
    }

    fn prompt_cache_ttl(&self) -> ClaudePromptCacheTtl {
        self.runtime_config
            .as_ref()
            .map(|runtime_config| runtime_config.claude_prompt_cache_ttl())
            .unwrap_or_default()
    }

    /// The operator's subagent governance for this spawn, read fresh so an
    /// `UpdateDaemonConfig` mutation applies to the next launch (#2763).
    fn subagent_caps(&self) -> rsid_store::store_support::provider_settings::SubagentCaps {
        self.runtime_config
            .as_ref()
            .map(|runtime_config| runtime_config.claude_subagent_caps())
            .unwrap_or_default()
    }

    /// Check if the Claude binary is available without creating a client.
    pub fn is_available() -> bool {
        crate::provider_cli::resolve("claude").is_some()
    }

    /// Discover the Claude models the installed CLI offers this account.
    ///
    /// Asks the CLI itself through its stream-json `initialize` control
    /// request (see [`model_discovery`]). That request sends no prompt and
    /// starts no model turn, so discovery stays unbilled; an earlier approach
    /// that resolved aliases by running a real turn was a paid,
    /// un-attributed invocation and must not come back. A successful probe is
    /// cached for [`model_discovery::CACHE_TTL`]; a failed one falls back to
    /// the last good probe and then to the compiled catalog.
    ///
    /// #2768: the catalog also carries each described model's effort ladder,
    /// and a probe refreshes the ladders the launch validates `--effort`
    /// against. This item stays the registered catalog-only probe owner
    /// (`claude_catalog` in the model-control registry).
    pub async fn discover_models(&self) -> Result<model_discovery::ClaudeCatalog> {
        Ok(
            model_discovery::cached_or_probe(&self.binary_path, || self.probe_cli_model_catalog())
                .await,
        )
    }

    /// #2768: an effort outside the compiled list (`ultracode`) is valid only
    /// for a model whose live ladder lists it. A daemon that has not probed
    /// this binary since it started knows no ladder and would refuse such an
    /// effort, so read the ladders once first (one unbilled `initialize`
    /// probe, cached like the picker's). A compiled-list effort, no effort or
    /// an already probed binary costs nothing; a failed probe leaves the
    /// compiled fallback in force.
    pub async fn ensure_effort_ladders_for(&self, effort: Option<&str>) {
        let Some(effort) = effort else {
            return;
        };
        if claude_effort_level(Some(effort)).is_some() {
            return;
        }
        if model_discovery::has_probed(&self.binary_path) {
            return;
        }
        let _ = self.discover_models().await;
    }

    /// Run one bounded `initialize` probe against the Claude CLI.
    async fn probe_cli_model_catalog(&self) -> Result<model_discovery::ClaudeCatalog> {
        let mut command = Command::new(&self.binary_path);
        command
            .args(model_discovery::PROBE_ARGS)
            // A neutral directory: no project `.claude/` settings, `.mcp.json`
            // or CLAUDE.md from the daemon's cwd shapes the answer.
            .current_dir(std::env::temp_dir())
            .env(
                rsi_common::identity::ENV_PROCESS_OWNERSHIP_NAMESPACE,
                rsi_common::identity::process_ownership_namespace(),
            );
        // Same credential scrub as a session launch (#694 K1): the probe sees
        // the login a session would, and no inherited provider key.
        crate::vault::scrub_credential_env(&mut command);
        let output = capture_bounded_with_stdin(
            command,
            CaptureLimits::catalog(),
            &tokio_util::sync::CancellationToken::new(),
            Some(model_discovery::probe_request()),
        )
        .await
        .map_err(|error| DaemonError::Process(format!("Claude model probe failed: {error}")))?;
        if !output.status.success() {
            return Err(DaemonError::Process(format!(
                "Claude model probe exited with {}",
                output.status
            )));
        }
        model_discovery::parse_initialize_models(&output.stdout)
    }

    /// Launch a new Claude session.
    /// Returns the process handle and event receiver.
    /// This design prevents lock contention in the session manager.
    pub fn launch(
        &self,
        config: &LaunchConfig,
        execution: CliExecutionCapability,
    ) -> Result<(ClaudeProcess, mpsc::Receiver<StreamEvent>)> {
        self.launch_inner(config, execution, None)
    }

    fn launch_inner(
        &self,
        config: &LaunchConfig,
        execution: CliExecutionCapability,
        shim_override: Option<&Path>,
    ) -> Result<(ClaudeProcess, mpsc::Receiver<StreamEvent>)> {
        let invocation_id = execution.invocation_id();
        let mut cmd = Command::new(&self.binary_path);
        let read_only = config
            .tool_policy
            .as_ref()
            .and_then(|policy| policy.cli_access)
            == Some(rsi_common::harness_tool_policy::CliAccessMode::ReadOnly);
        let profile_spec = rsi_common::session_profile::profile_spec(
            rsi_common::types::SessionProvider::Claude,
            config.session_profile,
        );
        let managed_agent = managed_agent_dispatch(config.rsi_session_id);
        let disallowed_tools_arg = claude_disallowed_tools_arg(managed_agent);
        cmd.args([
            "-p",
            "--output-format",
            "stream-json",
            "--verbose",
            "--permission-mode",
            // #2758: a read-only policy runs `dontAsk` (the tools below are the
            // only ones allowed; the rest are denied, never prompted) instead
            // of today's `bypassPermissions`.
            if read_only {
                rsi_common::harness_tool_policy::CLAUDE_READ_ONLY_PERMISSION_MODE
            } else {
                "bypassPermissions"
            },
            // #1549: print-mode sessions are headless, so Claude Code's own
            // wake/cron tools never fire and a worker that arms one ends its
            // turn and is never resumed. Only RSI's `schedule_wake` and
            // `AgentSubmitJob` are real. `=` form: the flag is variadic.
            disallowed_tools_arg.as_str(),
        ]);
        if read_only {
            cmd.args(claude_read_only_tool_args(mcp_server_name(config)));
        } else if let Some(tools) = profile_spec.builtin_tools.as_deref() {
            let joined = tools
                .iter()
                .map(|tool| tool.as_str())
                .collect::<Vec<_>>()
                .join(",");
            cmd.arg(format!("--tools={joined}"));
        }

        // RSI settles the entire CLI process group at each print-mode turn.
        // Claude background tasks cannot survive that boundary; restoring their
        // stopped-task notifications can abort the next --resume before a reply.
        cmd.env("CLAUDE_CODE_DISABLE_BACKGROUND_TASKS", "1");

        // #3565: Claude Code (2.1.305) appends a `<total_tokens>N tokens left`
        // reminder after every tool result for models that advertise the
        // capability (`totalTokensReminder`, default `padded-countdown`), 36-47k
        // tokens per manager seat. rsid measures context fill itself (usage
        // events, the #1005/#1254 caps), so the model-side counter carries
        // nothing the rotation depends on. `CLAUDE_CODE_TOTAL_TOKENS_REMINDER`
        // is the CLI's own override and wins over its settings and rollout.
        cmd.env(
            CLAUDE_TOTAL_TOKENS_REMINDER_ENV,
            CLAUDE_TOTAL_TOKENS_REMINDER_OFF,
        );
        // #7689: pin the main conversation's cache TTL so usage credits cannot drop it to 5 minutes.
        match self.prompt_cache_ttl().env_value() {
            Some(ttl) => cmd.env(ClaudePromptCacheTtl::ENV, ttl),
            None => cmd.env_remove(ClaudePromptCacheTtl::ENV),
        };

        // #7548: an OAuth login also loads the account's claude.ai connectors
        // (scope `claudeai`): their server instructions, deferred tool names and
        // surfaced definitions, about 4.3 KB per session for one Docs connector
        // and more per connector. No RSI agent flow uses one, so only an agent
        // launch (a child or a manager seat) turns them off; the operator's own
        // parentless sessions keep them. `[observed]` claude 2.1.330
        // `mcp_status`: with this variable `false` the connector is gone and a
        // `--mcp-config` server (`rsi-agent`) still connects, unlike
        // `--strict-mcp-config`, which would also drop the operator's own MCP
        // servers. A CLI that predates the variable ignores it.
        if managed_agent || profile_spec.trim_optional_tools {
            cmd.env(
                CLAUDE_CLAUDEAI_CONNECTORS_ENV,
                CLAUDE_CLAUDEAI_CONNECTORS_OFF,
            );
            cmd.env(CLAUDE_BUNDLED_SKILLS_ENV, CLAUDE_BUNDLED_SKILLS_OFF);
        }

        // #2763: subagent governance. Each variable is set only when the
        // operator chose a value, so the defaults leave the environment exactly
        // as it was (the CLI keeps its own model inheritance and its default
        // of 20 concurrent subagents).
        for (name, value) in claude_subagent_env(&self.subagent_caps()) {
            cmd.env(name, value);
        }

        // SECURITY: optionally stop this session from executing the working
        // directory's own Claude configuration. `Off` (the default) appends
        // nothing, so the argv above is exactly what it was before this
        // feature existed.
        //
        // Ordering note: `--permission-mode` is passed unconditionally, above
        // and outside this block, on purpose. `[source]` permission-modes: a
        // `defaultMode` of `auto` or `bypassPermissions` "doesn't take effect"
        // from a settings file, so routing RSI's permission intent through
        // settings instead of the flag would silently stop working. For `-p`
        // the built-in starting mode is Manual, so dropping the flag would
        // break every agent.
        let isolation = self.config_isolation();
        cmd.args(isolation.cli_flags());

        // Native agent-control tools. Under `strict` isolation this is the
        // only MCP server the session connects. The next argument is always an
        // option or the `--` separator, so the CLI's variadic `--mcp-config`
        // takes exactly this payload.
        // #8739: without proof that the gateway lists the tool the CLI would exit at start, so the launch stays as it was.
        // #9635: Seed S1 has no ResolveHookAsk verb, so skip `hook_ask_proven` when `seed_agent_tools` is true.
        let hook_ask_tool = !read_only && !config.seed_agent_tools && self.hook_ask_proven(config);
        if let Some(mcp_config) = self.agent_mcp_config(config, hook_ask_tool) {
            cmd.arg("--mcp-config").arg(mcp_config);
            // #8739: a prompt nobody can see goes to RSI's own MCP tool, which raises it to the operator; `dontAsk` never prompts.
            if hook_ask_tool {
                cmd.arg(rsi_common::hook_ask::PERMISSION_PROMPT_FLAG).arg(
                    rsi_common::hook_ask::claude_permission_tool(mcp_server_name(config)),
                );
                // #8739: that tool is handed no reason; the asking hook's own message is only in the hook events.
                cmd.arg(rsi_common::hook_ask::HOOK_EVENTS_FLAG);
            }
        }

        // #1049: deliver mail at tool boundaries. Only sessions rsid launches
        // with its own attribution token get the per-session `--settings`
        // PostToolUse hook; the operator's global settings are never touched.
        // #9658: Seed launches optionally install minimal mail-only `--settings`
        // #9658: (`AskUserQuestion` + `PostToolUse`) when both session id and token are set,
        // #9658: skipping all old-harness shell/file guards and lifecycle hooks.
        let lifecycle = if config.seed_agent_tools {
            rsi_common::provider_lifecycle_hooks::LifecycleHookSet::default()
        } else {
            self.lifecycle_hooks()
        };
        let (hook_command, seed_hook_command) = if config.seed_agent_tools {
            if config.rsi_session_id.is_some() && config.rsi_session_token.is_some() {
                match seed_claude_boundary_mail_hook_command(
                    self.boundary_mail_hook_path.as_deref(),
                ) {
                    Some(command) => (None, Some(command)),
                    None => {
                        tracing::warn!(
                            path = ?self.boundary_mail_hook_path,
                            "seed-rpc sibling missing or unusable; Claude seed session gets no boundary-mail hook"
                        );
                        (None, None)
                    }
                }
            } else {
                (None, None)
            }
        } else if config.rsi_session_token.is_some() {
            (
                Some(required_boundary_mail_hook_command(
                    self.boundary_mail_hook_path.as_deref(),
                    &[],
                )?),
                None,
            )
        } else {
            (None, None)
        };
        let session_start_hook = !config.seed_agent_tools
            && config.inject_harness_preamble
            && hook_command.is_some()
            && lifecycle
                .contains(rsi_common::provider_lifecycle_hooks::LifecycleHookEvent::SessionStart);
        // Prepare the debt before installing handlers so this launch installs
        // exactly one handler per chunk, also retained for compact/clear.
        // #9599: fail closed if local grown instructions are tampered or violate caps.
        let launch_system_prompt = claude_launch_system_prompt_checked(config, session_start_hook)?;
        let parts = config
            .rsi_session_id
            .filter(|_| config.inject_harness_preamble)
            .map_or(1, crate::session_start_preamble::part_count);
        if let Some(command) = seed_hook_command.as_deref() {
            cmd.arg("--settings")
                .arg(rsi_common::boundary_mail_hook::claude_seed_settings_json(
                    command,
                ));
        } else if let Some(command) = hook_command.as_deref() {
            cmd.arg("--settings").arg(
                rsi_common::provider_lifecycle_hooks::claude_settings_json_with_parts(
                    command, lifecycle, parts,
                ),
            );
        }

        // #2767: explicit skills delivery. The repository's `.claude/skills`
        // become one content-addressed plugin (`rsi-skills`) named by the launch,
        // so the skill set does not depend on the cwd's own settings, the
        // operator's home or a `--bare` default. Absent under `ambient`.
        //
        // #2923: naming the plugin is not enough, the CLI still loads the user's
        // `~/.claude/skills`, the working directory's `.claude/skills` and every
        // settings-enabled plugin. Explicit delivery therefore also passes an
        // empty `--setting-sources` (after any isolation value, so it wins),
        // which leaves only the CLI's bundled skills and the delivered plugin.
        // A plugin that cannot be built delivers nothing; it never falls back
        // to ambient skills.
        // #8784: the default `ambient` never ran the suppression for an agent, so an agent names its `project` source alone (CLAUDE.md stays); isolation keeps the explicit path.
        if self.skill_delivery_explicit()
            || (managed_agent && isolation != ClaudeConfigIsolation::Off)
        {
            cmd.args(rsi_common::provider_skill_delivery::CLAUDE_AMBIENT_SUPPRESS_ARGS);
            if let Some(plugin_dir) = rsid_ops::skill_delivery::claude_plugin_dir_for_launch(
                config.working_dir.as_deref(),
            ) {
                cmd.arg("--plugin-dir").arg(plugin_dir);
            }
        } else if profile_spec.trim_optional_tools {
            cmd.args(rsi_common::provider_skill_delivery::CLAUDE_AMBIENT_SUPPRESS_ARGS);
        } else if managed_agent {
            cmd.args(CLAUDE_MANAGED_AGENT_SETTING_SOURCES_ARGS);
        }

        // Set working directory
        if let Some(dir) = &config.working_dir {
            cmd.current_dir(dir);
        }

        // Optional model override
        if let Some(model) = &config.model {
            // Some models are only sized correctly (1M) when launched with the
            // `[1m]` variant tag; see `claude_launch_model` (#1038).
            let launch_model = rsi_common::claude_catalog::claude_launch_model(model);
            cmd.args([format!("--model={launch_model}")]);
        }

        // Optional max turns
        if let Some(max) = &config.max_turns {
            cmd.args([format!("--max-turns={max}")]);
        }

        // Optional system prompt. hub #2919: without a `SessionStart` hook
        // this is exactly `config.system_prompt`.
        //
        // #6816: like the prompt (#6807), a system prompt past the
        // single-argument limit fails `execve` with E2BIG. An oversized one
        // goes to a private file named by `--system-prompt-file`; a small one
        // keeps its exact `--system-prompt=<text>` argv.
        if let Some(prompt) = launch_system_prompt {
            if crate::prompt_transport::prompt_fits_argv(&prompt) {
                cmd.args([format!("--system-prompt={prompt}")]);
            } else {
                let dir = config
                    .execution_scratch
                    .as_ref()
                    .map(|scratch| scratch.temp().to_path_buf())
                    .unwrap_or_else(std::env::temp_dir);
                let path = crate::prompt_transport::write_prompt_file(&dir, &prompt)?;
                let mut flag = std::ffi::OsString::from("--system-prompt-file=");
                flag.push(path.as_os_str());
                cmd.arg(flag);
            }
        }

        // Resume a previous session
        if let Some(resume_id) = &config.resume_session_id {
            cmd.args([format!("--resume={resume_id}")]);
        }

        // Optional effort level (Claude Code 1.0.33+), validated against the
        // values the CLI actually accepts — see `validated_claude_effort`.
        let ladder =
            model_discovery::known_effort_ladder(&self.binary_path, config.model.as_deref());
        if let Some(effort) = validated_claude_effort(config, ladder.as_deref())? {
            cmd.args([format!("--effort={effort}")]);
        }

        // #2759: a topology node's handoff turn has the harness validate the
        // handoff's shape (`structured_output` on the result event). `=` form,
        // like the other value flags, so the JSON never reads as an option.
        if config.structured_handoff {
            cmd.arg(structured_handoff_flag());
        }

        // #2762: read per spawn so an `UpdateDaemonConfig` applies to the next session.
        if let Some(runtime_config) = self.runtime_config.as_ref() {
            let chain = claude_fallback_chain_for(
                config.model.as_deref(),
                &runtime_config.claude_fallback_models(),
            );
            if !chain.is_empty() {
                cmd.args([format!("--fallback-model={}", chain.join(","))]);
            }
            let login = crate::provider_login::ProviderLoginService::global()
                .login(crate::provider_login::LoginProvider::Claude);
            if let Some(usd) =
                claude_billing_cap(runtime_config, config.model.as_deref(), login.method)
            {
                cmd.args([format!("--max-budget-usd={usd}")]);
            }
        }

        // hub #2765: the operator's allowlisted extra launch options, after
        // every flag RSI sets (validated at write time, so none of them
        // overlaps an RSI flag or widens privilege). Empty adds nothing.
        if let Some(applied) = self.runtime_config.as_deref().and_then(|runtime| {
            crate::provider_launch_overrides::resolve(
                &runtime.provider_launch_overrides(),
                rsi_common::provider_launch_overrides::OverrideProvider::Claude,
            )
        }) {
            cmd.args(&applied.args);
            if let Some(session_id) = config.rsi_session_id {
                crate::provider_launch_overrides::note_applied(session_id, applied);
            }
        }

        apply_bedrock_launch_env(&mut cmd, config, &crate::vault::global())?;
        stamp_execution_environment(&mut cmd, config, invocation_id)?;

        // #6807: a prompt past the single-argument limit fails `execve` with
        // E2BIG and starts no turn. `claude -p` reads its prompt from stdin
        // when none follows `--`, so an oversized prompt goes there; a small
        // one keeps its exact argv. `--` stays either way: it still ends the
        // variadic options before it.
        let stdin_prompt = (!crate::prompt_transport::prompt_fits_argv(&config.query))
            .then(|| config.query.as_bytes());
        cmd.arg("--");
        if stdin_prompt.is_none() {
            cmd.arg(&config.query);
        }
        let args: Vec<_> = cmd.as_std().get_args().collect();
        let argv_ok = stdin_prompt.is_none()
            && args.ends_with(&["--".as_ref(), std::ffi::OsStr::new(&config.query)]);

        // hub #6613: worker filesystem isolation (off: nothing changes).
        let fence = crate::worker_isolation::plan(
            crate::worker_isolation::FenceProvider::ClaudeCli,
            config,
            &self.binary_path,
            &mut cmd,
        )?;
        let detached = if let Some(shim) =
            turn_spool::available_shim(config, self.runtime_config.as_deref(), shim_override)
        {
            let (wrapped, turn) = turn_spool::prepare_command(
                &cmd,
                config,
                invocation_id,
                &shim,
                turn_spool::TurnOutput::Claude,
                stdin_prompt,
                &fence,
            )?;
            cmd = wrapped;
            Some(turn)
        } else {
            cmd =
                rsid_ops::process_scope::ScopedWorkerCommand::wrap_unspawned(&cmd, invocation_id)?;
            fence.apply(&mut cmd, None)?;

            if stdin_prompt.is_some() {
                cmd.stdin(Stdio::piped());
            } else {
                // #1662: detach stdin when the prompt travels in argv so the provider CLI never inherits caller stdin.
                cmd.stdin(Stdio::null());
            }
            cmd.stdout(Stdio::piped());
            cmd.stderr(Stdio::piped());
            configure_tokio_process_group(&mut cmd, ProcessContainment::Group)?;
            None
        };

        let scope = rsid_ops::process_scope::command_scope(&cmd);
        let sweep = rsid_ops::process_scope::arm_descendant_sweep(&mut cmd);
        let mut child = execution
            .bind_command(RuntimeExecutionRoute::ClaudeCli, cmd)
            .spawn()?;
        let stop = rsid_core::process_control::WorkerStopHandle::new(child.id(), scope)
            .with_escape_sweep(sweep.clone());
        if let Some(mut turn) = detached {
            turn.set_escape_sweep(sweep);
            return Ok(turn.into_process(child));
        }
        let (prompt_transport, writer_rx) = match stdin_prompt {
            Some(p) => pt::spawn_stdin(child.stdin.take(), p.to_vec(), true),
            None => (
                if argv_ok {
                    Proof::proven()
                } else {
                    Proof::default()
                },
                None,
            ),
        };
        let writer_proof = prompt_transport.clone();
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| DaemonError::Process("Failed to capture stdout".to_string()))?;
        let stderr = child.stderr.take();

        // Create channel for stream events
        let (event_tx, event_rx) = mpsc::channel(100);

        // Spawn task to read and parse NDJSON from stdout
        let stderr_tx = event_tx.clone();
        let reader_stop = stop.clone();
        tokio::spawn(async move {
            let mut lines = BoundedLines::new(stdout, PROVIDER_MAX_LINE_BYTES);

            loop {
                let next_line = match lines.next_line().await {
                    Err(BoundedLineError::Exceeded { limit }) => {
                        match lines.drain_oversized_line().await {
                            Ok(()) => {
                                if event_tx
                                    .send(crate::provider::stdout_line_truncated_event(limit))
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                                continue;
                            }
                            Err(error) => Err(error),
                        }
                    }
                    other => other,
                };
                let line = match next_line {
                    Ok(Some(line)) => line,
                    Ok(None) => break,
                    Err(error) => {
                        let _ = reader_stop.terminate("provider pipe read failed");
                        let _ = event_tx.try_send(StreamEvent {
                            event_type: "process_error".to_string(),
                            data: serde_json::json!({
                                "error": error.to_string(),
                                "source": "stdout",
                                "terminal": true,
                                "error_class": "provider_output_read_error",
                            }),
                        });
                        break;
                    }
                };
                if line.trim().is_empty() {
                    continue;
                }
                match serde_json::from_str::<StreamEvent>(&line) {
                    Ok(event) => {
                        if event_tx.send(event).await.is_err() {
                            break; // Receiver dropped
                        }
                    }
                    Err(e) => {
                        // #9635: Redact any live session bearer before logging or surfacing unparsed stdout.
                        let safe_line =
                            rsi_common::session_token_redaction::redact_session_tokens(&line);
                        let raw_error = e.to_string();
                        let safe_error =
                            rsi_common::session_token_redaction::redact_session_tokens(&raw_error);
                        tracing::warn!(line = %safe_line, error = %safe_error, "Failed to parse stream event");
                        // Send a synthetic error event so TUI can display it
                        let error_event = StreamEvent {
                            event_type: "parse_error".to_string(),
                            data: serde_json::json!({
                                "error": safe_error.as_ref(),
                                "raw_line": safe_line.as_ref(),
                            }),
                        };
                        if event_tx.send(error_event).await.is_err() {
                            break;
                        }
                    }
                }
            }
            pt::finish_stdin(writer_rx, &writer_proof, &event_tx).await;
        });

        // Spawn task to capture stderr and surface errors as synthetic events
        if let Some(stderr) = stderr {
            let reader_stop = stop.clone();
            tokio::spawn(async move {
                let mut lines = BoundedLines::new(stderr, PROVIDER_MAX_LINE_BYTES);
                let mut stderr_lines = Vec::new();
                let mut stderr_bytes = 0_usize;

                loop {
                    let line = match lines.next_line().await {
                        Ok(Some(line)) => line,
                        Ok(None) => break,
                        Err(error) => {
                            let _ = reader_stop.terminate("provider pipe read failed");
                            let error_class = if matches!(error, BoundedLineError::Exceeded { .. })
                            {
                                "provider_output_overflow"
                            } else {
                                "provider_output_read_error"
                            };
                            let _ = stderr_tx.try_send(StreamEvent {
                                event_type: "process_error".to_string(),
                                data: serde_json::json!({
                                    "error": error.to_string(),
                                    "source": "stderr",
                                    "terminal": true,
                                    "error_class": error_class,
                                }),
                            });
                            return;
                        }
                    };
                    if stderr_notice::is_untrusted_workspace_allow_notice(&line) {
                        // #7558: the outcome every launch intends; not a diagnostic.
                        // #9635: Redact any live session bearer before emitting stderr diagnostics.
                        let safe_line =
                            rsi_common::session_token_redaction::redact_session_tokens(&line);
                        tracing::debug!(line = %safe_line, "Claude CLI stderr: project allow rules ignored in an untrusted sandbox");
                        continue;
                    }
                    if !line.trim().is_empty() {
                        // #9635: Redact any live session bearer before emitting stderr diagnostics or synthetic events.
                        let safe_line =
                            rsi_common::session_token_redaction::redact_session_tokens(&line);
                        tracing::warn!(line = %safe_line, "Claude CLI stderr");
                        let separator = usize::from(!stderr_lines.is_empty());
                        let next_bytes = stderr_bytes
                            .saturating_add(separator)
                            .saturating_add(safe_line.len());
                        if next_bytes > PROVIDER_MAX_STDERR_BYTES {
                            let _ = reader_stop.terminate("provider pipe read failed");
                            let _ = stderr_tx.try_send(StreamEvent {
                                event_type: "process_error".to_string(),
                                data: serde_json::json!({
                                    "error": format!(
                                        "provider stderr exceeded {}-byte bound",
                                        PROVIDER_MAX_STDERR_BYTES
                                    ),
                                    "source": "stderr",
                                    "terminal": true,
                                    "error_class": "provider_output_overflow",
                                }),
                            });
                            return;
                        }
                        stderr_bytes = next_bytes;
                        stderr_lines.push(safe_line.into_owned());
                    }
                }

                // Send accumulated stderr as a single synthetic error event
                if !stderr_lines.is_empty() {
                    let combined = stderr_lines.join("\n");
                    let error_event = StreamEvent {
                        event_type: "process_error".to_string(),
                        data: serde_json::json!({
                            "error": combined,
                            "source": "stderr",
                        }),
                    };
                    let _ = stderr_tx.send(error_event).await;
                }
            });
        }

        let proc = ClaudeProcess::direct(child, stop).with_prompt_transport(prompt_transport);
        Ok((proc, event_rx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::launch_config_fixture::launch_config_for_provider_test;
    use rsi_common::model_control::ModelInvocationPurpose;
    use rsid_store::sandbox::execution_scratch::SandboxExecutionScratch;
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use tempfile::TempDir;

    /// hub #6613 acceptance 3: with `worker_fs_isolation` off (no runtime installed), every provider's plan
    /// is `off` and applying it after the scope wrap leaves program, argv,
    /// env and cwd byte-identical.
    #[test]
    fn worker_fs_isolation_off_keeps_every_launch_byte_identical() {
        use crate::worker_isolation::{FenceProvider, command_snapshot, plan};
        let mut config = launch_config_for_provider_test("hello ${HOME}");
        config.working_dir = Some(PathBuf::from("/tmp"));
        for provider in [
            FenceProvider::ClaudeCli,
            FenceProvider::CodexCli,
            FenceProvider::AgyCli,
            FenceProvider::CodexAppServer,
        ] {
            let mut cmd = Command::new("/usr/bin/claude");
            cmd.args([
                "-p",
                "--output-format",
                "stream-json",
                "--",
                "hello ${HOME}",
            ])
            .env("SEED_SESSION_ID", "x")
            .env_remove("ANTHROPIC_API_KEY")
            .current_dir("/tmp");
            let before = command_snapshot(&cmd);
            let fence = plan(provider, &config, Path::new("/usr/bin/claude"), &mut cmd).unwrap();
            assert!(!fence.confines(), "{provider:?}");
            fence.apply(&mut cmd, None).unwrap();
            fence
                .apply(&mut cmd, Some(Path::new("/tmp/spool")))
                .unwrap();
            assert_eq!(command_snapshot(&cmd), before, "{provider:?}");
        }
    }

    /// hub #6613 D1: under `enforce` a launch slice 1 cannot fence is refused
    /// before spawn with the typed reason; `probe` never refuses.
    #[test]
    fn worker_fs_isolation_enforce_refuses_what_it_cannot_fence() {
        use crate::worker_isolation::{
            FenceProvider, InProcessRoute, host_tool_fence, in_process_gate, plan_with,
        };
        use rsi_common::worker_fs_isolation::{REASON_UNSUPPORTED, WorkerFsIsolationMode};
        let mut cmd = Command::new("/usr/bin/codex");
        let mut config = launch_config_for_provider_test("q");
        config.working_dir = Some(PathBuf::from("/tmp"));
        for provider in [
            InProcessRoute::Harness,
            InProcessRoute::OpenRouterHarness,
            InProcessRoute::BedrockHarness,
            InProcessRoute::Local,
        ]
        .map(FenceProvider::InProcess)
        {
            let Err(DaemonError::StructuredRpc { data, .. }) = plan_with(
                WorkerFsIsolationMode::Enforce,
                provider,
                &config,
                Path::new("/usr/bin/codex"),
                &mut cmd,
            ) else {
                panic!("{provider:?} must be refused under enforce");
            };
            assert_eq!(data["code"], REASON_UNSUPPORTED);
            let probe = plan_with(
                WorkerFsIsolationMode::Probe,
                provider,
                &config,
                Path::new("/usr/bin/codex"),
                &mut cmd,
            )
            .unwrap();
            assert!(!probe.confines());
        }
        // #7697: enforce fences the in-process routes' host tools; one with no sandbox to confine to is refused.
        let mut unsandboxed = config.clone();
        unsandboxed.working_dir = None;
        for route in [
            InProcessRoute::Harness,
            InProcessRoute::OpenRouterHarness,
            InProcessRoute::BedrockHarness,
            InProcessRoute::Local,
        ] {
            let Err(DaemonError::StructuredRpc { data, .. }) =
                in_process_gate(WorkerFsIsolationMode::Enforce, route, &unsandboxed)
            else {
                panic!("{route:?} without a working directory must be refused under enforce");
            };
            assert_eq!(data["code"], REASON_UNSUPPORTED);
            for mode in [WorkerFsIsolationMode::Probe, WorkerFsIsolationMode::Off] {
                in_process_gate(mode, route, &config).unwrap();
                assert!(host_tool_fence(mode, route, &config).unwrap().is_none());
            }
        }
        let mut container = unsandboxed.clone();
        container.exec_target = rsi_common::exec_target::ExecTarget::Container(
            rsi_common::exec_target::ContainerExecTarget {
                docker_host: "ssh://arch-laptop".into(),
                container: "tb2-main-1".into(),
                workdir: "/app".into(),
                user: None,
                compose_project: "tb2-trial".into(),
                pinned_digests: vec![format!("sha256:{}", "a".repeat(64))],
                per_call_ceiling_secs: 900,
            },
        );
        assert!(
            host_tool_fence(
                WorkerFsIsolationMode::Enforce,
                InProcessRoute::OpenRouterHarness,
                &container,
            )
            .unwrap()
            .is_none()
        );
        assert!(
            in_process_gate(
                WorkerFsIsolationMode::Enforce,
                InProcessRoute::Local,
                &container
            )
            .is_err()
        );
        // A Claude launch with no working directory has nothing to confine to.
        config.working_dir = None;
        for provider in [
            FenceProvider::ClaudeCli,
            FenceProvider::CodexCli,
            FenceProvider::AgyCli,
            FenceProvider::CodexAppServer,
        ] {
            let refused = plan_with(
                WorkerFsIsolationMode::Enforce,
                provider,
                &config,
                Path::new("/usr/bin/claude"),
                &mut cmd,
            );
            let Err(DaemonError::StructuredRpc { message, .. }) = refused else {
                panic!("a {provider:?} launch without a working directory must be refused");
            };
            assert!(message.starts_with(REASON_UNSUPPORTED), "{message}");
        }
    }

    // #9025
    #[cfg(target_os = "linux")]
    fn private_devpts_supported() -> bool {
        use rsid_leaf::worker_fs_isolation::landlock::LandlockFence;
        LandlockFence::from_policy(&Default::default())
            .is_ok_and(|mut fence| fence.isolate_devpts().is_ok())
    }

    // #8895: an enforced Antigravity launch is confined on its own HOME and never reaches the operator's `~/.gemini`.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn an_enforced_antigravity_launch_is_confined_on_its_own_home() {
        use crate::worker_isolation::{FenceProvider, enforce_agy};
        use rsi_common::worker_fs_isolation::HostAnchors;
        use rsid_leaf::worker_fs_isolation::{host::SandboxFsFacts, landlock};
        use std::os::unix::fs::PermissionsExt;
        if landlock::kernel_abi().unwrap_or(0) < 3 {
            return;
        }
        let dir = tempfile::Builder::new()
            .prefix("rsi-8895")
            .tempdir_in("/tmp")
            .unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let (home, sandbox, other) = (root.join("home"), root.join("sandbox"), root.join("other"));
        let operator_cli = home.join(".gemini/antigravity-cli");
        for path in [
            operator_cli.clone(),
            sandbox.join(".rsi-tmp"),
            other.clone(),
            home.join(".rsi-seed/jobs/scoped-test-rust-tools/.published"),
            home.join(".rsi-seed/jobs/scoped-test-rust-tools/.src"),
            root.join("bin"),
        ] {
            fs::create_dir_all(&path).unwrap();
        }
        let login = r#"{"token":{"access_token":"t","refresh_token":"synthetic-r","expiry":"2999-01-01T00:00:00Z"},"auth_method":"consumer"}"#;
        fs::write(operator_cli.join("antigravity-oauth-token"), login).unwrap();
        fs::write(home.join(".gemini/settings.json"), "{}").unwrap();
        fs::write(other.join("secret"), "other sandbox\n").unwrap();
        fs::write(
            home.join(".rsi-seed/jobs/scoped-test-rust-tools/.published/tool"),
            "t",
        )
        .unwrap();
        fs::write(
            home.join(".rsi-seed/jobs/scoped-test-rust-tools/.src/input"),
            "i",
        )
        .unwrap();
        fs::write(home.join(".rsi-seed/jobs/log"), "l").unwrap();
        let cli = root.join("bin/agy");
        fs::write(
            &cli,
            r#"#!/bin/sh
g="$HOME/.gemini/antigravity-cli"
cat "$g/antigravity-oauth-token" >/dev/null || exit 11
mkdir -p "$g/conversations" && echo t > "$g/conversations/c.db" || exit 12
cat "$GEMINI_SYSTEM_MD" >/dev/null || exit 13
(cat "$OPERATOR/.gemini/antigravity-cli/antigravity-oauth-token") >/dev/null 2>&1 && exit 14
(echo x > "$OPERATOR/.gemini/settings.json") 2>/dev/null && exit 15
(cat "$OTHER/secret") >/dev/null 2>&1 && exit 16
# #9025
cat "$SEED_HOME_DIR/jobs/scoped-test-rust-tools/.published/tool" >/dev/null || exit 17
(cat "$SEED_HOME_DIR/jobs/log") >/dev/null 2>&1 && exit 18
(cat "$SEED_HOME_DIR/jobs/scoped-test-rust-tools/.src/input") >/dev/null 2>&1 && exit 20
[ -z "$PTY_EXPECTED" ] || [ "$(ls /dev/pts)" = ptmx ] || exit 19
echo ok
"#,
        )
        .unwrap();
        fs::set_permissions(&cli, fs::Permissions::from_mode(0o755)).unwrap();
        let anchors = HostAnchors {
            home: home.clone(),
            data_dir: home.join(".rsi-seed"),
            sandbox_base: home.join(".rsi-seed/sandboxes"),
            xdg_runtime_dir: None,
            build_volume: None,
            target_pool_root: None,
            claude_config_dir: None,
            codex_home: None,
            daemon_state_dir: None,
        };
        let facts = SandboxFsFacts {
            working_dir: sandbox.clone(),
            tmpdir: Some(sandbox.join(".rsi-tmp")),
            ..SandboxFsFacts::default()
        };
        let mut config = launch_config_for_provider_test("q");
        config.working_dir = Some(sandbox.clone());
        let mut cmd = Command::new(&cli);
        cmd.current_dir(&sandbox)
            .env("HOME", &home)
            .env("OPERATOR", &home)
            .env("OTHER", &other)
            .env("PATH", "/usr/bin:/bin")
            // #9025: a runner's own data dir would point the child outside this fixture.
            .env_remove("SEED_HOME_DIR");

        let plan = enforce_agy(
            FenceProvider::AgyCli,
            &config,
            &cli,
            &mut cmd,
            anchors,
            facts,
            Arc::default(),
        )
        .unwrap();
        // #9025
        if private_devpts_supported() {
            cmd.env("PTY_EXPECTED", "1");
        }
        assert!(plan.confines());
        assert!(plan.place_agy_system_prompt(&mut cmd, "review it").unwrap());
        let agy_home = sandbox.join(".rsi-tmp/agy-home");
        let env: Vec<_> = cmd.as_std().get_envs().collect();
        assert!(
            env.contains(&(std::ffi::OsStr::new("HOME"), Some(agy_home.as_os_str()))),
            "{env:?}"
        );
        plan.apply(&mut cmd, None).unwrap();
        let output = cmd.output().await.unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stdout), "ok\n");
        assert_eq!(
            fs::read_to_string(agy_home.join("system.md")).unwrap(),
            "review it"
        );
        assert_eq!(
            fs::read_to_string(operator_cli.join("antigravity-oauth-token")).unwrap(),
            login
        );
    }

    /// hub #6679 smoke test: an enforced Claude launch runs on its own
    /// per-sandbox `CLAUDE_CONFIG_DIR`, seeded with the login. A stand-in CLI
    /// saves `.claude.json` by temp file and rename (as the real one does in
    /// `$HOME`), writes a transcript and completes, while the operator's
    /// shared config, login and another sandbox stay unwritable and
    /// unreadable. A planted symlink and a grant into another sandbox refuse
    /// the launch by name.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn an_enforced_claude_launch_runs_on_its_own_config_dir() {
        use crate::worker_isolation::{FenceProvider, enforce_claude};
        use rsi_common::worker_fs_isolation::{
            HostAnchors, REASON_LOGIN_EXPIRING, REASON_UNSUPPORTED,
        };
        use rsid_leaf::worker_fs_isolation::{host::SandboxFsFacts, landlock};
        use std::os::unix::fs::PermissionsExt;
        if landlock::kernel_abi().unwrap_or(0) < 3 {
            return;
        }
        let dir = tempfile::Builder::new()
            .prefix("rsi-6679")
            .tempdir_in("/tmp")
            .unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let home = root.join("home");
        let sandbox = home.join(".rsi-seed/sandboxes/aaaa");
        let other = home.join(".rsi-seed/sandboxes/bbbb");
        for path in [
            home.join(".claude"),
            sandbox.join(".rsi-tmp"),
            other.clone(),
            root.join("bin"),
        ] {
            fs::create_dir_all(&path).unwrap();
        }
        // Synthetic login; hub #6921: the sandbox copy keeps the access token
        // and its expiry only.
        let login = r#"{"claudeAiOauth":{"accessToken":"t","refreshToken":"synthetic-r","expiresAt":32503680000000}}"#;
        fs::write(home.join(".claude/.credentials.json"), login).unwrap();
        fs::write(home.join(".claude/settings.json"), r#"{"hooks":{}}"#).unwrap();
        fs::write(home.join(".claude.json"), r#"{"userID":"u"}"#).unwrap();
        fs::write(other.join("secret"), "other sandbox\n").unwrap();
        let cli = root.join("bin/claude");
        fs::write(
            &cli,
            r#"#!/bin/sh
c="$CLAUDE_CONFIG_DIR"
cat "$c/.credentials.json" >/dev/null || exit 11
printf '{"n":1}' > "$c/.claude.json.tmp.$$" && mv "$c/.claude.json.tmp.$$" "$c/.claude.json" || exit 12
mkdir -p "$c/projects/k" && echo t > "$c/projects/k/s.jsonl" || exit 13
(echo x > "$HOME/.claude/settings.json") 2>/dev/null && exit 14
(echo x > "$HOME/.claude.json.tmp.1") 2>/dev/null && exit 15
(cat "$HOME/.claude/.credentials.json") >/dev/null 2>&1 && exit 16
(echo x > "$OTHER/stolen") 2>/dev/null && exit 17
(cat "$OTHER/secret") >/dev/null 2>&1 && exit 18
echo ok
"#,
        )
        .unwrap();
        fs::set_permissions(&cli, fs::Permissions::from_mode(0o755)).unwrap();
        let anchors = HostAnchors {
            home: home.clone(),
            data_dir: home.join(".rsi-seed"),
            sandbox_base: home.join(".rsi-seed/sandboxes"),
            xdg_runtime_dir: None,
            build_volume: None,
            target_pool_root: None,
            claude_config_dir: None,
            codex_home: None,
            daemon_state_dir: None,
        };
        let pool = root.join("pool.rlib");
        fs::write(&pool, "pool library").unwrap();
        fs::create_dir_all(sandbox.join("target/debug")).unwrap();
        fs::hard_link(&pool, sandbox.join("target/debug/libfoo.rlib")).unwrap();
        let facts = SandboxFsFacts {
            working_dir: sandbox.clone(),
            tmpdir: Some(sandbox.join(".rsi-tmp")),
            cargo_target_dir: Some(sandbox.join("target")),
            ..SandboxFsFacts::default()
        };
        let mut config = launch_config_for_provider_test("q");
        config.working_dir = Some(sandbox.clone());
        let command = || {
            let mut cmd = Command::new(&cli);
            cmd.current_dir(&sandbox)
                .env("HOME", &home)
                .env("OTHER", &other)
                .env("PATH", "/usr/bin:/bin");
            cmd
        };

        let mut cmd = command();
        let plan = enforce_claude(
            FenceProvider::ClaudeCli,
            &config,
            &cli,
            &mut cmd,
            anchors.clone(),
            facts.clone(),
            Arc::default(),
        )
        .unwrap();
        let seeded = sandbox.join("target/debug/libfoo.rlib");
        assert_ne!(
            std::os::unix::fs::MetadataExt::ino(&fs::metadata(&seeded).unwrap()),
            std::os::unix::fs::MetadataExt::ino(&fs::metadata(&pool).unwrap())
        );
        assert_eq!(fs::read_to_string(&seeded).unwrap(), "pool library");
        let config_dir = sandbox.join(".rsi-tmp/claude-config");
        let env: Vec<_> = cmd.as_std().get_envs().collect();
        assert!(
            env.contains(&(
                std::ffi::OsStr::new("CLAUDE_CONFIG_DIR"),
                Some(config_dir.as_os_str())
            )),
            "{env:?}"
        );
        plan.apply(&mut cmd, None).unwrap();
        let output = cmd.output().await.unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(String::from_utf8_lossy(&output.stdout), "ok\n");
        assert_eq!(
            fs::read_to_string(config_dir.join(".claude.json")).unwrap(),
            "{\"n\":1}"
        );
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(
                &fs::read(config_dir.join(".credentials.json")).unwrap()
            )
            .unwrap(),
            serde_json::json!({"claudeAiOauth": {"accessToken": "t", "expiresAt": 32_503_680_000_000_i64}})
        );
        assert_eq!(
            fs::read_to_string(home.join(".claude/settings.json")).unwrap(),
            r#"{"hooks":{}}"#
        );
        assert_eq!(
            fs::read_to_string(home.join(".claude.json")).unwrap(),
            r#"{"userID":"u"}"#
        );
        assert!(!other.join("stolen").exists());

        // A grant into another sandbox refuses the launch before spawn.
        let mut cmd = command();
        let mut into_other = facts.clone();
        into_other.cargo_target_dir = Some(other.join("target"));
        fs::create_dir_all(other.join("target")).unwrap();
        let plan = enforce_claude(
            FenceProvider::ClaudeCli,
            &config,
            &cli,
            &mut cmd,
            anchors.clone(),
            into_other,
            Arc::default(),
        )
        .unwrap();
        let Err(DaemonError::StructuredRpc { message, .. }) = plan.apply(&mut cmd, None) else {
            panic!("a grant into another sandbox must refuse the launch");
        };
        assert!(message.starts_with(REASON_UNSUPPORTED), "{message}");
        assert!(
            message.contains("outside this launch's own sandbox"),
            "{message}"
        );

        // A symlink planted at the config dir refuses the launch by name and
        // nothing is written through it.
        fs::remove_dir_all(&config_dir).unwrap();
        std::os::unix::fs::symlink(home.join(".claude"), &config_dir).unwrap();
        let mut cmd = command();
        let Err(DaemonError::StructuredRpc { message, .. }) = enforce_claude(
            FenceProvider::ClaudeCli,
            &config,
            &cli,
            &mut cmd,
            anchors.clone(),
            facts.clone(),
            Arc::default(),
        ) else {
            panic!("a planted config-dir symlink must refuse the launch");
        };
        assert!(message.starts_with(REASON_UNSUPPORTED), "{message}");
        assert!(message.contains("not a directory"), "{message}");
        assert_eq!(
            fs::read_to_string(home.join(".claude/settings.json")).unwrap(),
            r#"{"hooks":{}}"#
        );

        // hub #6921, #6928: an operator token with less than the six-minute
        // floor left (here five minutes) refuses the launch by name before
        // the sandbox is touched.
        fs::remove_file(&config_dir).unwrap();
        let soon = chrono::Utc::now().timestamp_millis() + 5 * 60_000;
        fs::write(
            home.join(".claude/.credentials.json"),
            format!(r#"{{"claudeAiOauth":{{"accessToken":"t","expiresAt":{soon}}}}}"#),
        )
        .unwrap();
        let mut cmd = command();
        let Err(DaemonError::StructuredRpc { message, data, .. }) = enforce_claude(
            FenceProvider::ClaudeCli,
            &config,
            &cli,
            &mut cmd,
            anchors.clone(),
            facts.clone(),
            Arc::default(),
        ) else {
            panic!("an expiring operator login must refuse the launch");
        };
        assert!(message.starts_with(REASON_LOGIN_EXPIRING), "{message}");
        assert_eq!(data["code"], REASON_LOGIN_EXPIRING);
        assert!(!config_dir.exists());

        // hub #6928: seven minutes left is above the floor; the launch is
        // admitted and seeded with that token.
        let later = chrono::Utc::now().timestamp_millis() + 7 * 60_000;
        fs::write(
            home.join(".claude/.credentials.json"),
            format!(r#"{{"claudeAiOauth":{{"accessToken":"seven","expiresAt":{later}}}}}"#),
        )
        .unwrap();
        let mut cmd = command();
        let _plan = enforce_claude(
            FenceProvider::ClaudeCli,
            &config,
            &cli,
            &mut cmd,
            anchors,
            facts,
            Arc::default(),
        )
        .unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(
                &fs::read(config_dir.join(".credentials.json")).unwrap()
            )
            .unwrap()["claudeAiOauth"]["accessToken"],
            "seven"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn an_enforced_codex_launch_gets_the_grant_set_and_its_own_codex_home() {
        use crate::worker_isolation::{FenceProvider, enforce_codex};
        use base64::Engine as _;
        use rsi_common::worker_fs_isolation::HostAnchors;
        use rsid_leaf::worker_fs_isolation::{host::SandboxFsFacts, landlock};
        use std::os::unix::fs::PermissionsExt;
        if landlock::kernel_abi().unwrap_or(0) < 3 {
            return;
        }
        let dir = rsid_store::test_support::disk_backed_tempdir("rsi-7697");
        let root = fs::canonicalize(dir.path()).unwrap();
        let home = root.join("home");
        let sandbox = home.join(".rsi-seed/sandboxes/aaaa");
        let other = home.join(".rsi-seed/sandboxes/bbbb");
        for path in [
            home.join(".codex"),
            home.join(".aws"),
            sandbox.join(".rsi-tmp"),
            other.clone(),
            root.join("bin"),
        ] {
            fs::create_dir_all(&path).unwrap();
        }
        let claims =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(br#"{"exp":32503680000}"#);
        let login = serde_json::json!({
            "OPENAI_API_KEY": null,
            "tokens": {
                "id_token": "synthetic-id",
                "access_token": format!("h.{claims}.s"),
                "refresh_token": "synthetic-refresh",
                "account_id": "acct",
            },
            "last_refresh": "2026-11-01T00:00:00Z",
        })
        .to_string();
        fs::write(home.join(".codex/auth.json"), &login).unwrap();
        fs::write(home.join(".codex/config.toml"), "model = \"m\"\n").unwrap();
        fs::write(home.join(".npmrc"), "synthetic npm token\n").unwrap();
        fs::write(home.join(".aws/credentials"), "synthetic aws key\n").unwrap();
        fs::write(other.join("secret"), "other sandbox\n").unwrap();
        let cli = root.join("bin/codex");
        fs::write(
            &cli,
            r#"#!/bin/sh
h="$CODEX_HOME"
grep -q '"refresh_token": ""' "$h/auth.json" || exit 11
mkdir -p "$h/sessions/2026/11/24" && echo '{}' > "$h/sessions/2026/11/24/rollout-x.jsonl" || exit 12
echo built > "$PWD/built" || exit 13
(cat "$HOME/.codex/auth.json") >/dev/null 2>&1 && exit 14
(cat "$HOME/.npmrc") >/dev/null 2>&1 && exit 15
(cat "$HOME/.aws/credentials") >/dev/null 2>&1 && exit 16
(echo x > "$HOME/.codex/config.toml") 2>/dev/null && exit 17
(cat "$OTHER/secret") >/dev/null 2>&1 && exit 18
echo ok
"#,
        )
        .unwrap();
        fs::set_permissions(&cli, fs::Permissions::from_mode(0o755)).unwrap();
        let anchors = HostAnchors {
            home: home.clone(),
            data_dir: home.join(".rsi-seed"),
            sandbox_base: home.join(".rsi-seed/sandboxes"),
            xdg_runtime_dir: None,
            build_volume: None,
            target_pool_root: None,
            claude_config_dir: None,
            codex_home: None,
            daemon_state_dir: None,
        };
        let facts = SandboxFsFacts {
            working_dir: sandbox.clone(),
            tmpdir: Some(sandbox.join(".rsi-tmp")),
            ..SandboxFsFacts::default()
        };
        let mut config = launch_config_for_provider_test("q");
        config.working_dir = Some(sandbox.clone());
        for provider in [FenceProvider::CodexCli, FenceProvider::CodexAppServer] {
            let mut cmd = Command::new(&cli);
            cmd.current_dir(&sandbox)
                .env("HOME", &home)
                .env("CODEX_HOME", home.join(".codex"))
                .env("OTHER", &other)
                .env("PATH", "/usr/bin:/bin");
            let plan = enforce_codex(
                provider,
                &config,
                &cli,
                &mut cmd,
                anchors.clone(),
                facts.clone(),
                Arc::default(),
            )
            .unwrap();
            assert!(plan.confines());
            let codex_home = crate::worker_isolation::codex_home::launch_home_path(
                &anchors.data_dir.join("turns"),
                &sandbox.join(".rsi-tmp/codex-home"),
                false,
            );
            let env: Vec<_> = cmd.as_std().get_envs().collect();
            assert!(
                env.contains(&(
                    std::ffi::OsStr::new("CODEX_HOME"),
                    Some(codex_home.as_os_str())
                )),
                "{env:?}"
            );
            plan.apply(&mut cmd, None).unwrap();
            let output = cmd.output().await.unwrap();
            assert!(output.status.success(), "{provider:?} {output:?}");
            assert_eq!(String::from_utf8_lossy(&output.stdout), "ok\n");
            assert_eq!(
                fs::read_to_string(sandbox.join("built")).unwrap(),
                "built\n"
            );
            let copy: serde_json::Value =
                serde_json::from_slice(&fs::read(codex_home.join("auth.json")).unwrap()).unwrap();
            assert_eq!(copy["tokens"]["refresh_token"], "");
            assert_eq!(copy["tokens"]["access_token"], format!("h.{claims}.s"));
            assert_eq!(
                fs::read_to_string(home.join(".codex/auth.json")).unwrap(),
                login
            );
            assert_eq!(
                fs::read_to_string(home.join(".codex/config.toml")).unwrap(),
                "model = \"m\"\n"
            );
        }
    }

    fn execution_scratch_fixture() -> (TempDir, SandboxExecutionScratch) {
        let root = rsid_store::test_support::disk_backed_tempdir("scratch-");
        let scratch = SandboxExecutionScratch::prepare_for_test(root.path()).unwrap();
        (root, scratch)
    }

    fn command_environment(cmd: &Command) -> std::collections::BTreeMap<String, String> {
        cmd.as_std()
            .get_envs()
            .filter_map(|(key, value)| {
                value.map(|value| {
                    (
                        key.to_string_lossy().into_owned(),
                        value.to_string_lossy().into_owned(),
                    )
                })
            })
            .collect()
    }

    #[test]
    fn bedrock_claude_model_routes_claude_code_to_bedrock_with_vault_key() {
        temp_env::with_vars([("AWS_REGION", Some("us-east-2"))], || {
            let root = TempDir::new().unwrap();
            let vault = crate::vault::VaultHandleBuilder::new(Arc::new(
                crate::vault::VaultSettings::default(),
            ))
            .dir(root.path().join("vault"))
            .env(|_| None)
            .open()
            .unwrap();
            vault
                .set(
                    crate::vault::Slot::Bedrock,
                    "bedrock-api-key-test-claude-0001",
                )
                .unwrap();
            let mut config = launch_config_for_provider_test("bedrock");
            config.model = Some("us.anthropic.claude-sonnet-5-v1:0".to_string());
            let mut cmd = Command::new("true");
            apply_bedrock_launch_env(&mut cmd, &config, &vault).unwrap();
            stamp_execution_environment(&mut cmd, &config, uuid::Uuid::new_v4()).unwrap();
            let env = command_environment(&cmd);
            assert_eq!(
                env.get("CLAUDE_CODE_USE_BEDROCK").map(String::as_str),
                Some("1")
            );
            assert_eq!(env.get("AWS_REGION").map(String::as_str), Some("us-east-2"));
            assert_eq!(
                env.get(crate::bedrock::BEDROCK_ENV).map(String::as_str),
                Some("bedrock-api-key-test-claude-0001")
            );
            crate::vault::env_scrub::tests::assert_only_injected(
                &cmd,
                Some(crate::bedrock::BEDROCK_ENV),
            );
            // Claude Code takes no Codex `-c` shell-exclude argument.
            assert_eq!(cmd.as_std().get_args().count(), 0);

            // A first-party Claude model keeps the ordinary environment.
            let mut direct = launch_config_for_provider_test("direct");
            direct.model = Some("claude-sonnet-5".to_string());
            let mut cmd = Command::new("true");
            apply_bedrock_launch_env(&mut cmd, &direct, &vault).unwrap();
            let env = command_environment(&cmd);
            assert_eq!(env.get("CLAUDE_CODE_USE_BEDROCK"), None::<&String>);
        });
    }

    /// Hub #4702: every launch carries the project Python policy; a session
    /// with no project forbids whatever the shared snapshot holds.
    #[test]
    fn execution_environment_stamps_the_python_policy() {
        let mut config = launch_config_for_provider_test("policy");
        config.project_id = None;
        let mut cmd = Command::new("true");
        stamp_execution_environment(&mut cmd, &config, uuid::Uuid::new_v4()).unwrap();
        assert_eq!(
            command_environment(&cmd)
                .get(rsi_common::python_policy::ENV_PYTHON_POLICY)
                .map(String::as_str),
            Some("forbid")
        );
    }

    #[test]
    fn execution_environment_stamps_authenticated_scratch_and_identity() {
        use rsi_common::identity;

        let (_root, scratch) = execution_scratch_fixture();
        let session_id = uuid::Uuid::new_v4();
        let invocation_id = uuid::Uuid::new_v4();
        let mut config = launch_config_for_provider_test("scratch");
        config.rsi_session_id = Some(session_id);
        config.execution_scratch = Some(scratch.clone());
        let mut cmd = Command::new("true");
        stamp_execution_environment(&mut cmd, &config, invocation_id).unwrap();
        let env = command_environment(&cmd);

        assert_eq!(
            env.get(identity::ENV_CARGO_TARGET_DIR),
            Some(&scratch.target().display().to_string())
        );
        assert_eq!(
            env.get(identity::ENV_TMPDIR),
            Some(&scratch.temp().display().to_string())
        );
        assert_eq!(
            env.get(identity::ENV_SESSION_ID),
            Some(&session_id.to_string())
        );
        assert_eq!(
            env.get(identity::ENV_MODEL_INVOCATION_ID),
            Some(&invocation_id.to_string())
        );
        assert_eq!(
            env.get(identity::ENV_PROCESS_OWNERSHIP_NAMESPACE),
            Some(&identity::process_ownership_namespace())
        );
    }

    /// `git rev-parse --show-toplevel` in `cwd` under exactly the stamped
    /// discovery environment (no inherited `GIT_*` location override).
    fn stamped_git_toplevel(
        env: &std::collections::BTreeMap<String, String>,
        cwd: &Path,
    ) -> std::result::Result<PathBuf, String> {
        let mut git = std::process::Command::new("git");
        git.args(["rev-parse", "--show-toplevel"]).current_dir(cwd);
        for name in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_COMMON_DIR",
            "GIT_CEILING_DIRECTORIES",
            "GIT_DISCOVERY_ACROSS_FILESYSTEM",
        ] {
            git.env_remove(name);
        }
        for name in [rsi_common::identity::ENV_TMPDIR, "GIT_CEILING_DIRECTORIES"] {
            if let Some(value) = env.get(name) {
                git.env(name, value);
            }
        }
        let output = git.output().unwrap();
        if output.status.success() {
            let top = String::from_utf8(output.stdout).unwrap();
            return Ok(fs::canonicalize(top.trim()).unwrap());
        }
        Err(String::from_utf8_lossy(&output.stderr).into_owned())
    }

    /// #901: the session TMPDIR (`<sandbox>/.rsi-tmp`, #6091) lies inside the
    /// sandbox worktree. A temporary directory a test or tool takes as "a path
    /// that is not a repository" must be one: Git discovery from it stops at the
    /// temp root and never reaches the sandbox, its origin or its shared
    /// `refs/remotes/origin/*`. Discovery from the sandbox root and its
    /// subdirectories, and of a repository created inside the temp root, still
    /// works.
    #[test]
    fn a_temp_dir_under_the_stamped_scratch_is_no_repository_while_the_sandbox_is_901() {
        let (root, scratch) = execution_scratch_fixture();
        let sandbox = fs::canonicalize(root.path()).unwrap();
        let init = std::process::Command::new("git")
            .args(["init", "-q"])
            .arg(&sandbox)
            .status()
            .unwrap();
        assert!(init.success());
        let mut config = launch_config_for_provider_test("git ceiling");
        config.execution_scratch = Some(scratch.clone());
        let mut cmd = Command::new("true");
        stamp_execution_environment(&mut cmd, &config, uuid::Uuid::new_v4()).unwrap();
        let env = command_environment(&cmd);

        assert_eq!(
            env.get("GIT_CEILING_DIRECTORIES"),
            Some(&scratch.temp().display().to_string())
        );
        let plain = tempfile::Builder::new()
            .prefix("plain-")
            .tempdir_in(&env[rsi_common::identity::ENV_TMPDIR])
            .unwrap();
        let refused = stamped_git_toplevel(&env, plain.path()).unwrap_err();
        assert!(refused.contains("not a git repository"), "{refused}");

        assert_eq!(stamped_git_toplevel(&env, &sandbox), Ok(sandbox.clone()));
        let nested = sandbox.join("crates/inner");
        fs::create_dir_all(&nested).unwrap();
        assert_eq!(stamped_git_toplevel(&env, &nested), Ok(sandbox.clone()));
        let fixture = fs::canonicalize(plain.path()).unwrap();
        let init = std::process::Command::new("git")
            .args(["init", "-q"])
            .arg(&fixture)
            .status()
            .unwrap();
        assert!(init.success());
        let deep = fixture.join("sub");
        fs::create_dir(&deep).unwrap();
        assert_eq!(stamped_git_toplevel(&env, &deep), Ok(fixture));
    }

    #[test]
    fn resumed_execution_environment_has_writable_temp_after_scratch_and_target_removal_6091() {
        use rsi_common::identity;

        let (root, first) = execution_scratch_fixture();
        let mut config = launch_config_for_provider_test("scratch resume");
        config.execution_scratch = Some(first.clone());
        let mut first_command = Command::new("unused-provider");
        stamp_execution_environment(&mut first_command, &config, uuid::Uuid::new_v4()).unwrap();
        let first_env = command_environment(&first_command);
        let first_tmp = PathBuf::from(&first_env[identity::ENV_TMPDIR]);
        fs::remove_dir_all(first.target()).unwrap();
        // Scratch may also have been removed independently between turns.
        if first_tmp.exists() {
            fs::remove_dir_all(&first_tmp).unwrap();
        }

        // Continuation obtains a new descriptor from its ContextRead permit;
        // the fixture seam uses the same preparation and shared env funnel.
        let second = SandboxExecutionScratch::prepare_for_test(root.path()).unwrap();
        config.execution_scratch = Some(second.clone());
        config.resume_session_id = Some("previous-provider-turn".into());
        let mut resumed = Command::new("unused-provider");
        stamp_execution_environment(&mut resumed, &config, uuid::Uuid::new_v4()).unwrap();
        let env = command_environment(&resumed);
        let resumed_tmp = PathBuf::from(&env[identity::ENV_TMPDIR]);
        // #1642: compare against the descriptor's resolved temp root so both Linux and macOS match.
        assert_eq!(resumed_tmp.as_path(), second.temp());
        assert_eq!(resumed_tmp.as_path(), first_tmp.as_path());
        assert!(resumed_tmp.is_dir());
        let probe = tempfile::Builder::new().tempfile_in(&resumed_tmp).unwrap();
        fs::write(probe.path(), "resumed turn").unwrap();
        assert_eq!(fs::read_to_string(probe.path()).unwrap(), "resumed turn");
        // Reclaim after stamping the resumed env also leaves TMPDIR usable.
        fs::remove_dir_all(&env[identity::ENV_CARGO_TARGET_DIR]).unwrap();
        assert!(tempfile::Builder::new().tempfile_in(&resumed_tmp).is_ok());
        drop(probe);
        if identity::SESSION_TEMP_IS_EXTERNAL {
            let _ = fs::remove_dir_all(&resumed_tmp);
        }
    }

    /// #9736: the CLI keeps per-user files under `/tmp/claude-<uid>`, which the
    /// fence denies, unless `CLAUDE_CODE_TMPDIR` names another directory. A
    /// fenced Claude launch names a private one inside the session's own
    /// TMPDIR, whatever the caller set; another provider's launch names none.
    #[cfg(unix)]
    #[allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]
    #[test]
    fn an_enforced_claude_launch_keeps_cli_temp_files_in_the_session_tmpdir_9736() {
        use crate::worker_isolation::{FenceProvider, enforce_claude, enforce_codex};
        use base64::Engine as _;
        use rsi_common::identity::ENV_TMPDIR;
        use rsi_common::worker_fs_isolation::HostAnchors;
        use rsid_leaf::worker_fs_isolation::host::SandboxFsFacts;
        use std::os::unix::fs::PermissionsExt;
        const CLI_TMPDIR: &str = "CLAUDE_CODE_TMPDIR";

        let (root, scratch) = execution_scratch_fixture();
        let sandbox = fs::canonicalize(root.path()).unwrap();
        let session_tmp = fs::canonicalize(scratch.temp()).unwrap();
        let home_dir = rsid_store::test_support::disk_backed_tempdir("rsi-9736-home-");
        let home = fs::canonicalize(home_dir.path()).unwrap();
        fs::create_dir_all(home.join(".claude")).unwrap();
        fs::create_dir_all(home.join(".codex")).unwrap();
        let claims =
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(br#"{"exp":32503680000}"#);
        let login = serde_json::json!({
            "tokens": {
                "access_token": format!("h.{claims}.s"),
                "refresh_token": "synthetic-refresh",
            },
        });
        fs::write(home.join(".codex/auth.json"), login.to_string()).unwrap();
        let anchors = HostAnchors {
            home: home.clone(),
            data_dir: home.join(".rsi-seed"),
            sandbox_base: sandbox.parent().unwrap().to_path_buf(),
            xdg_runtime_dir: None,
            build_volume: None,
            target_pool_root: None,
            claude_config_dir: None,
            codex_home: None,
            daemon_state_dir: None,
        };
        let facts = SandboxFsFacts {
            working_dir: sandbox.clone(),
            tmpdir: Some(session_tmp.clone()),
            ..SandboxFsFacts::default()
        };
        let mut config = launch_config_for_provider_test("cli temp");
        config.working_dir = Some(sandbox);
        config.execution_scratch = Some(scratch.clone());
        let cli = Path::new("/bin/sh");
        let command = || {
            let mut cmd = Command::new(cli);
            stamp_execution_environment(&mut cmd, &config, uuid::Uuid::new_v4()).unwrap();
            cmd.env("HOME", &home)
                .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
                .env("CODEX_HOME", home.join(".codex"))
                // What a caller's environment might carry.
                .env(CLI_TMPDIR, "/tmp");
            cmd
        };
        let launch_claude = |cmd: &mut Command| {
            enforce_claude(
                FenceProvider::ClaudeCli,
                &config,
                cli,
                cmd,
                anchors.clone(),
                facts.clone(),
                Arc::default(),
            )
        };

        // `cc` is a C compiler's usual name: a build or the model may leave a
        // file of that name in TMPDIR, and it must neither refuse the launch
        // nor be touched.
        let compiler = session_tmp.join("cc");
        fs::write(&compiler, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&compiler, fs::Permissions::from_mode(0o755)).unwrap();

        let mut claude = command();
        launch_claude(&mut claude).unwrap();
        assert_eq!(fs::read_to_string(&compiler).unwrap(), "#!/bin/sh\n");
        assert_eq!(
            fs::symlink_metadata(&compiler)
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o755
        );
        let env = command_environment(&claude);
        let cli_tmp = PathBuf::from(&env[CLI_TMPDIR]);
        assert_eq!(cli_tmp.parent(), Some(session_tmp.as_path()), "{env:?}");
        assert_eq!(
            fs::canonicalize(&env[ENV_TMPDIR]).unwrap(),
            session_tmp,
            "TMPDIR itself is unchanged"
        );
        let mode = |path: &Path| fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777;
        assert!(fs::symlink_metadata(&cli_tmp).unwrap().is_dir());
        assert_eq!(mode(&cli_tmp), 0o700);
        // macOS holds a socket name in 104 bytes, its NUL included. The longest
        // the CLI appends is its daemon's, here with the widest uid.
        if cfg!(target_os = "macos") {
            let socket = cli_tmp.join("cc-daemon-4294967295/01234567/control.sock");
            assert!(socket.as_os_str().len() < 104, "{}", socket.display());
        }

        // A later turn finds the directory there, and closes it again.
        fs::set_permissions(&cli_tmp, fs::Permissions::from_mode(0o755)).unwrap();
        launch_claude(&mut command()).unwrap();
        assert_eq!(mode(&cli_tmp), 0o700);

        // A link an earlier turn planted there refuses the launch.
        fs::remove_dir_all(&cli_tmp).unwrap();
        std::os::unix::fs::symlink(&home, &cli_tmp).unwrap();
        let home_mode = mode(&home);
        assert!(launch_claude(&mut command()).is_err());
        assert_eq!(mode(&home), home_mode);
        fs::remove_file(&cli_tmp).unwrap();

        // So does anything else at that name that is not a directory.
        fs::write(&cli_tmp, "not a directory").unwrap();
        assert!(launch_claude(&mut command()).is_err());
        fs::remove_file(&cli_tmp).unwrap();

        let mut codex = command();
        codex.env_remove(CLI_TMPDIR);
        enforce_codex(
            FenceProvider::CodexCli,
            &config,
            cli,
            &mut codex,
            anchors.clone(),
            facts.clone(),
            Arc::default(),
        )
        .unwrap();
        assert!(!command_environment(&codex).contains_key(CLI_TMPDIR));
        assert!(!cli_tmp.exists());

        if rsi_common::identity::SESSION_TEMP_IS_EXTERNAL {
            let _ = fs::remove_dir_all(scratch.temp());
        }
    }

    #[allow(clippy::unwrap_used, clippy::expect_used)]
    #[test]
    fn claude_cli_environment_scrubs_every_provider_credential() {
        // Claude, AGY and Codex all build their child env through this
        // chokepoint; no slot or generic credential var may be inherited.
        let config = launch_config_for_provider_test("scrub");
        let mut cmd = Command::new("claude");
        stamp_execution_environment(&mut cmd, &config, uuid::Uuid::new_v4()).unwrap();
        crate::vault::env_scrub::tests::assert_only_injected(&cmd, None);
        // Identity stamping is unaffected by the scrub.
        assert!(
            command_environment(&cmd).contains_key(rsi_common::identity::ENV_MODEL_INVOCATION_ID)
        );
    }

    #[allow(clippy::unwrap_used, clippy::expect_used)]
    #[test]
    fn stamped_claude_child_suppresses_daemon_keys_and_keeps_ordinary_env() {
        let mut config = launch_config_for_provider_test("scrub-daemon-keys");
        config.rsi_session_id = Some(uuid::Uuid::new_v4());
        let mut cmd = Command::new("claude");
        stamp_execution_environment(&mut cmd, &config, uuid::Uuid::new_v4()).unwrap();
        crate::vault::env_scrub::tests::assert_child_env_suppresses_keys(&cmd, None);
        assert!(command_environment(&cmd).contains_key(rsi_common::identity::ENV_SESSION_ID));
    }

    #[test]
    fn ordinary_cli_environment_matches_pre_slice8_identity_without_scratch_ownership() {
        use rsi_common::identity;

        let config = launch_config_for_provider_test("ordinary");
        let mut cmd = Command::new("true");
        stamp_execution_environment(&mut cmd, &config, uuid::Uuid::new_v4()).unwrap();
        let env = command_environment(&cmd);
        assert!(!env.contains_key(identity::ENV_CARGO_TARGET_DIR));
        assert!(!env.contains_key(identity::ENV_TMPDIR));
        assert!(!env.contains_key(identity::ENV_PROCESS_OWNERSHIP_NAMESPACE));
    }

    #[test]
    fn agent_transport_bearer_launch_debug_redacts_and_env_stays_compatible() {
        let marker = format!("synthetic-bearer-{}", uuid::Uuid::new_v4());
        let mut config = launch_config_for_provider_test("transport privacy");
        config.rsi_session_token = Some(marker.clone().into());
        let diagnostic = format!("{:?}", Err::<(), _>(Some(config.clone())));
        assert!(
            !diagnostic.contains(&marker),
            "launch error diagnostics exposed a credential"
        );
        assert!(diagnostic.contains("AgentTransportBearer(<redacted>)"));
        let mut cmd = Command::new("provider");
        stamp_execution_environment(&mut cmd, &config, uuid::Uuid::new_v4()).unwrap();
        let env = command_environment(&cmd);
        assert!(
            env.get(rsi_common::identity::ENV_SESSION_TOKEN) == Some(&marker),
            "provider environment changed the transport credential"
        );
        assert!(
            cmd.as_std()
                .get_args()
                .all(|arg| !arg.to_string_lossy().contains(&marker)),
            "provider arguments exposed a credential"
        );
    }

    #[test]
    fn test_claude_agent_role_for_kind_maps_implementer_kinds() {
        use rsi_common::types::SessionKind;

        for kind in [
            SessionKind::Standard,
            SessionKind::TaskRabbit,
            SessionKind::Bug,
            SessionKind::Task,
            SessionKind::Feature,
            SessionKind::Refactor,
        ] {
            assert_eq!(
                claude_agent_role_for_kind(kind),
                Some("pipeline-implement"),
                "expected pipeline-implement for {kind:?}"
            );
        }
    }

    #[test]
    fn test_claude_agent_role_for_kind_non_implementers_are_none() {
        use rsi_common::types::SessionKind;

        assert_eq!(claude_agent_role_for_kind(SessionKind::Research), None);
        assert_eq!(claude_agent_role_for_kind(SessionKind::Story), None);

        // Container kinds never spawn a provider subprocess, so no role is
        // stamped for them.
        assert_eq!(claude_agent_role_for_kind(SessionKind::Group), None);
        assert_eq!(claude_agent_role_for_kind(SessionKind::Epic), None);
    }

    /// Build a client with no operator isolation configured — the state every
    /// pre-existing argv test was written against.
    fn test_client(binary_path: PathBuf) -> ClaudeClient {
        ClaudeClient {
            binary_path,
            runtime_config: None,
            agent_mcp_path: None,
            boundary_mail_hook_path: None,
        }
    }

    /// Build a client whose daemon-global setting selects `policy`.
    fn test_client_with_isolation(binary_path: PathBuf, policy: &str) -> ClaudeClient {
        let mut config = Config::default();
        config.claude_config_isolation = policy.to_string();
        let runtime = RuntimeConfig::from_config(&config);
        runtime
            .turn_detach_enabled
            .store(false, std::sync::atomic::Ordering::Relaxed);
        ClaudeClient {
            binary_path,
            runtime_config: Some(runtime),
            agent_mcp_path: None,
            boundary_mail_hook_path: None,
        }
    }

    /// Build a client whose daemon-global settings pin the subagent model and
    /// concurrency cap (#2763); `None` leaves the setting at its default.
    fn test_client_with_subagents(
        binary_path: PathBuf,
        model: Option<&str>,
        cap: Option<u64>,
    ) -> ClaudeClient {
        let runtime = RuntimeConfig::from_config(&Config::default());
        runtime
            .turn_detach_enabled
            .store(false, std::sync::atomic::Ordering::Relaxed);
        if let Some(model) = model {
            runtime
                .update_field("claude_subagent_model", &serde_json::json!(model))
                .expect("valid model");
        }
        if let Some(cap) = cap {
            runtime
                .update_field("claude_max_concurrent_subagents", &serde_json::json!(cap))
                .expect("valid cap");
        }
        ClaudeClient {
            binary_path,
            runtime_config: Some(runtime),
            agent_mcp_path: None,
            boundary_mail_hook_path: None,
        }
    }

    #[cfg(unix)]
    pub(super) fn install_fake_claude(dir: &Path) -> (PathBuf, PathBuf) {
        let binary_path = dir.join("claude");
        let args_path = dir.join("claude_args.bin");
        fs::write(
            &binary_path,
            r#"#!/usr/bin/env bash
set -euo pipefail
out="$(dirname "$0")/claude_args.bin"
: > "$out"
for arg in "$@"; do
  printf '%s\0' "$arg" >> "$out"
done
printf '%s|%s|%s|%s|%s' "${CARGO_TARGET_DIR:-}" "${TMPDIR:-}" "${SEED_PROCESS_OWNERSHIP_NAMESPACE:-}" "${SEED_SESSION_ID:-}" "${SEED_MODEL_INVOCATION_ID:-}" > "$(dirname "$0")/claude_exec_env.txt"
printf '%s' "${CLAUDE_CODE_DISABLE_BACKGROUND_TASKS:-}" > "$(dirname "$0")/claude_background_tasks_env.txt"
printf '%s' "${CLAUDE_CODE_TOTAL_TOKENS_REMINDER-UNSET}" > "$(dirname "$0")/claude_total_tokens_env.txt"
printf '%s' "${CLAUDE_CODE_PROMPT_CACHE_TTL-UNSET}" > "$(dirname "$0")/claude_prompt_cache_ttl_env.txt"
printf '%s' "${ENABLE_CLAUDEAI_MCP_SERVERS-UNSET}" > "$(dirname "$0")/claude_connectors_env.txt"
printf '%s' "${CLAUDE_CODE_DISABLE_BUNDLED_SKILLS-UNSET}" > "$(dirname "$0")/claude_bundled_skills_env.txt"
printf '%s|%s' "${CLAUDE_CODE_SUBAGENT_MODEL-UNSET}" "${CLAUDE_CODE_MAX_CONCURRENT_SUBAGENTS-UNSET}" > "$(dirname "$0")/claude_subagent_env.txt"
printf '{"type":"result","subtype":"turn_completed","usage":{"input_tokens":0,"output_tokens":0}}\n'
"#,
        )
        .expect("write fake claude");
        let mut perms = fs::metadata(&binary_path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&binary_path, perms).unwrap();
        (binary_path, args_path)
    }

    pub(super) fn read_nul_args(path: &Path) -> Vec<String> {
        let bytes = fs::read(path).expect("read captured args");
        bytes
            .split(|b| *b == 0)
            .filter(|arg| !arg.is_empty())
            .map(|arg| String::from_utf8(arg.to_vec()).expect("utf8 arg"))
            .collect()
    }

    /// [`read_nul_args`] that keeps an empty argument (`--setting-sources ""`).
    #[cfg(unix)]
    fn read_nul_args_keeping_empty(path: &Path) -> Vec<String> {
        let bytes = fs::read(path).expect("read captured args");
        let mut args: Vec<String> = bytes
            .split(|b| *b == 0)
            .map(|arg| String::from_utf8(arg.to_vec()).expect("utf8 arg"))
            .collect();
        // Every argument ends in a NUL, so the split leaves one empty tail.
        args.pop();
        args
    }

    #[cfg(unix)]
    pub(super) fn install_native_claude_fixture(path: &Path, mode: &str) {
        let exe =
            rsi_common::spill::shell_quote(std::env::current_exe().unwrap().to_str().unwrap());
        // Keep libtest's preamble and result out of the provider stream.
        fs::write(path, format!("#!/bin/sh\nSEED_CLAUDE_FIXTURE={mode} exec {exe} --exact claude::tests::native_claude_fixture --nocapture --quiet -- \"$@\" 3>&1 >/dev/null\n")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn native_claude_fixture() {
        use std::io::Write;
        use std::os::unix::process::ExitStatusExt;
        use std::process::{Command, Stdio};
        let Ok(mode) = rsi_common::identity::env_var("SEED_CLAUDE_FIXTURE") else {
            return;
        };
        assert!(matches!(
            mode.as_str(),
            "prompt" | "shim" | "live-spool" | "unpublished-spool"
        ));
        // FD 3 is the provider stream saved by our shell launcher before libtest.
        assert_eq!(unsafe { nix::libc::dup2(3, 1) }, 1);
        unsafe { nix::libc::close(3) };
        let args: Vec<String> = std::env::args().skip_while(|a| a != "--").skip(1).collect();
        if mode == "prompt" {
            fs::write(&args[1], args[0].as_bytes()).unwrap();
            println!(
                "{}",
                serde_json::json!({"type":"assistant","session_id":"prompt-parser","message":{"role":"assistant","content":[{"type":"text","text":args[0]}]}})
            );
            std::io::stdout().flush().unwrap();
        } else {
            let shim = mode == "shim";
            let dir = Path::new(&args[if shim { 1 } else { 0 }]);
            let lock = fs::File::create(dir.join("alive.lock")).unwrap();
            lock.lock().unwrap();
            for name in ["stdout", "stderr"] {
                fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(dir.join(name))
                    .unwrap();
            }
            if mode != "unpublished-spool" {
                fs::write(
                    dir.join(".shim.json.tmp"),
                    serde_json::to_vec(&serde_json::json!({"pid":std::process::id()})).unwrap(),
                )
                .unwrap();
                fs::rename(dir.join(".shim.json.tmp"), dir.join("shim.json")).unwrap();
            }
            if shim {
                let append = |name| {
                    fs::OpenOptions::new()
                        .append(true)
                        .open(dir.join(name))
                        .unwrap()
                };
                let status = Command::new(&args[3])
                    .args(&args[4..])
                    .stdin(Stdio::null())
                    .stdout(append("stdout"))
                    .stderr(append("stderr"))
                    .status()
                    .unwrap();
                fs::write(
                    dir.join(".exit.json.tmp"),
                    serde_json::to_vec(
                        &serde_json::json!({"exit_code":status.code().unwrap_or_else(|| -status.signal().unwrap()),"error":null,"signal":null}),
                    )
                    .unwrap(),
                )
                .unwrap();
                fs::rename(dir.join(".exit.json.tmp"), dir.join("exit.json")).unwrap();
            } else {
                fs::write(dir.join("ready"), b"").unwrap();
                loop {
                    std::thread::sleep(std::time::Duration::from_secs(1));
                }
            }
        }
        std::process::exit(0);
    }

    #[cfg(unix)]
    fn install_prompt_parsing_claude(dir: &std::path::Path) -> (PathBuf, PathBuf) {
        install_native_claude_fixture(&dir.join("prompt-event"), "prompt");
        let binary_path = dir.join("claude-prompt-parser");
        let output_path = dir.join("claude_prompt_output.txt");
        fs::write(
            &binary_path,
            r#"#!/usr/bin/env bash
set -euo pipefail
while [[ "$#" -gt 0 ]]; do
  case "$1" in
    --) shift; break ;;
    -p|--verbose) ;;
    --output-format|--permission-mode)
      [[ "$#" -ge 2 ]] || { echo "missing option value" >&2; exit 2; }
      shift
      ;;
    --*=*) ;;
    -*) echo "unknown option: $1" >&2; exit 2 ;;
  esac
  shift
done
[[ "$#" -eq 1 ]] || { echo "expected exactly one prompt after --" >&2; exit 2; }
# Serialize the stream event rather than hand-escaping prompt text. Passing the
# prompt as argv preserves leading dashes and trailing newlines on BSD and GNU.
exec "$(dirname "$0")/prompt-event" "$1" "$(dirname "$0")/claude_prompt_output.txt"
"#,
        )
        .expect("write prompt-parsing fake claude");
        let mut perms = fs::metadata(&binary_path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&binary_path, perms).unwrap();
        (binary_path, output_path)
    }

    fn assert_arg_pair(args: &[String], flag: &str, expected_value: &str) {
        let pos = args
            .iter()
            .position(|arg| arg == flag)
            .unwrap_or_else(|| panic!("missing {flag} in args: {args:?}"));
        assert_eq!(
            args.get(pos + 1).map(String::as_str),
            Some(expected_value),
            "wrong value for {flag}; args: {args:?}"
        );
    }

    fn assert_prompt_is_final_verbatim(args: &[String], prompt: &str) {
        assert!(
            args.iter().any(|arg| arg == "-p"),
            "print mode must remain a flag: {args:?}"
        );
        assert!(
            args.iter().any(|arg| arg == "--"),
            "end-of-options separator must be present: {args:?}"
        );
        assert_eq!(
            args.last().map(String::as_str),
            Some(prompt),
            "prompt must be final argv, byte-for-byte: {args:?}"
        );
        assert_eq!(
            args.iter().filter(|arg| arg.as_str() == prompt).count(),
            1,
            "prompt must not appear before its final position: {args:?}"
        );
        assert_eq!(
            args.get(args.len() - 2).map(String::as_str),
            Some("--"),
            "end-of-options separator must immediately precede prompt: {args:?}"
        );
    }

    #[test]
    fn test_claude_client_availability() {
        // This test documents behavior, doesn't assert (Claude may or may not be installed)
        let available = ClaudeClient::is_available();
        println!("Claude CLI available: {}", available);
    }

    #[test]
    fn test_stream_event_parsing() {
        let json = r#"{"type":"system","subtype":"init","session_id":"abc123"}"#;
        let event: StreamEvent = serde_json::from_str(json).unwrap();
        assert_eq!(event.event_type, "system");
        assert_eq!(event.data.get("subtype").unwrap(), "init");
    }

    #[test]
    fn test_stream_event_with_content() {
        let json = r#"{"type":"assistant","session_id":"abc","message":{"role":"assistant","content":[{"type":"text","text":"Hello"}]}}"#;
        let event: StreamEvent = serde_json::from_str(json).unwrap();
        assert_eq!(event.event_type, "assistant");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn launch_sends_query_and_system_prompt_as_separate_cli_args() {
        let block = "<docregblock>\n\
/spawn_child kind=Bug tags=e2e\n\
QUERY:\n\
worker prompt body\n\
</docregblock>";
        let directive = rsid_ops::spawn_directive::SpawnDirective::parse(block)
            .unwrap()
            .unwrap();

        let tmp = TempDir::new().expect("tempdir");
        let (binary_path, args_path) = install_fake_claude(tmp.path());
        let client = test_client(binary_path);

        let mut config = launch_config_for_provider_test(&directive.query);
        config.system_prompt = Some("assembled worker preamble".to_string());

        let (mut process, _rx) = client
            .launch(
                &config,
                CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
            )
            .expect("launch fake claude");
        let status = process.wait().await.expect("wait fake claude");
        assert!(status.success(), "fake claude failed: {status}");

        let args = read_nul_args(&args_path);
        assert_prompt_is_final_verbatim(&args, "worker prompt body");
        assert!(args.contains(&"--system-prompt=assembled worker preamble".to_string()));
        assert!(
            !args
                .iter()
                .any(|arg| arg.contains("<docregblock>") || arg.contains("/spawn_child")),
            "docregblock wrapper leaked into Claude argv: {args:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn claude_launch_passes_leading_dash_prompts_after_options() {
        let tmp = TempDir::new().expect("tempdir");
        let (binary_path, output_path) = install_prompt_parsing_claude(tmp.path());
        let client = test_client(binary_path);

        for prompt in [
            "---\ndate: test\n---\n# Handoff",
            "-x",
            "--help",
            "--",
            "--quoted \"text\" and \\path\\file\nnext line\n\n",
            "-controls\twith CR\r\nand backspace\u{0008}\u{000c}",
            "-Unicode: café, 日本語, 🦀\n",
            "",
        ] {
            let mut config = launch_config_for_provider_test(prompt);
            config.system_prompt = Some("-leading-dash-free-text".to_string());
            let (mut process, mut rx) = client
                .launch(
                    &config,
                    CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
                )
                .expect("launch prompt-parsing fake claude");
            let status = process
                .wait()
                .await
                .expect("wait prompt-parsing fake claude");
            assert!(status.success(), "prompt {prompt:?} failed: {status}");
            let event = rx.recv().await.expect("assistant event");
            assert_eq!(
                event.data["message"]["content"][0]["text"],
                serde_json::Value::String(prompt.to_string())
            );
            assert_eq!(
                fs::read(&output_path).expect("read captured prompt"),
                prompt.as_bytes(),
                "prompt argv must survive byte-for-byte: {prompt:?}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn claude_launch_stamps_authenticated_execution_environment() {
        let tmp = TempDir::new().unwrap();
        let (binary_path, _) = install_fake_claude(tmp.path());
        let client = test_client(binary_path);
        let (_root, scratch) = execution_scratch_fixture();
        let session_id = uuid::Uuid::new_v4();
        let mut config = launch_config_for_provider_test("scratch");
        config.execution_scratch = Some(scratch.clone());
        config.rsi_session_id = Some(session_id);
        let (mut process, _) = client
            .launch(
                &config,
                CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
            )
            .unwrap();
        assert!(process.wait().await.unwrap().success());
        let values = fs::read_to_string(tmp.path().join("claude_exec_env.txt")).unwrap();
        let parts: Vec<_> = values.split('|').collect();
        assert_eq!(parts[0], scratch.target().display().to_string());
        assert_eq!(parts[1], scratch.temp().display().to_string());
        assert_eq!(
            parts[2],
            rsi_common::identity::process_ownership_namespace()
        );
        assert_eq!(parts[3], session_id.to_string());
        assert!(!parts[4].is_empty());
    }

    #[test]
    fn test_launch_config() {
        let config = LaunchConfig {
            completion_gates: None,
            query: "Hello".to_string(),
            title: None,
            agent_role: None,
            epic_spawn_ordinal: None,
            working_dir: Some(PathBuf::from("/tmp")),
            provider: None,
            model: Some("sonnet".to_string()),
            configured_context_window: None,
            max_turns: Some(5),
            system_prompt: None,
            resume_session_id: None,
            session_kind: None,
            project_id: None,
            rsi_session_id: None,
            rsi_socket: None,
            rsi_session_token: None,
            continued_from: None,
            openai_base_url: None,
            openai_api_key: None,
            disable_deferred_tool_loading: false,
            conversation_history: None,
            workflow_id: None,
            workflow_id_override: None,
            max_retries: None,
            group_id: None,
            parent_id: None,
            effort: None,
            issue_identifier: None,
            issue_url: None,
            issue_tracker_id: None,
            scheduled_job_id: None,
            model_invocation_owner: None,
            model_invocation_dedup_key: None,
            model_invocation_request_fingerprint: None,
            skip_project_model_default: false,
            tool_policy: None,
            model_invocation_purpose: ModelInvocationPurpose::SessionLaunchFresh,
            sandbox: None,
            cargo_target_dir: None,
            execution_scratch: None,
            is_eval: false,
            skip_context_pipeline: false,
            capability_class: None,
            tags: vec![],
            topology_node_id: None,
            topology_iteration: 0,
            structured_handoff: false,
            exec_target: rsi_common::exec_target::ExecTarget::Host,
            bench_profile: None,
            loop_knobs: rsi_common::bench_profile::LoopKnobs::default(),
            inject_harness_preamble: true,
            seed_agent_tools: false,
            session_profile: rsi_common::session_profile::SessionProfileId::Default,
        };
        assert_eq!(config.query, "Hello");
        assert_eq!(config.max_turns, Some(5));
    }

    /// F-155: this used to rebuild the argv by hand with a local
    /// `std::process::Command` and assert on its `Debug` string, so it passed
    /// no matter what `launch()` actually emitted. It now runs the real
    /// builder against the fake `claude` binary.
    #[cfg(unix)]
    #[tokio::test]
    async fn launch_includes_permission_and_verbose_flags() {
        let tmp = TempDir::new().expect("tempdir");
        let (binary_path, args_path) = install_fake_claude(tmp.path());
        let client = test_client(binary_path);

        let config = launch_config_for_provider_test("test query");
        let (mut process, _rx) = client
            .launch(
                &config,
                CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
            )
            .expect("launch fake claude");
        let status = process.wait().await.expect("wait fake claude");
        assert!(status.success(), "fake claude failed: {status}");

        let args = read_nul_args(&args_path);
        assert!(
            args.iter().any(|arg| arg == "--verbose"),
            "argv should include --verbose: {args:?}"
        );
        assert_arg_pair(&args, "--permission-mode", "bypassPermissions");
        assert_arg_pair(&args, "--output-format", "stream-json");
        assert_prompt_is_final_verbatim(&args, "test query");
    }

    /// #6807: a resume prompt larger than the kernel's single-argument limit
    /// (Linux `MAX_ARG_STRLEN`, 128 KiB) used to fail the spawn with E2BIG
    /// ("Argument list too long") and start no turn. It now reaches the CLI
    /// byte-for-byte on stdin, with nothing after `--`; a small prompt keeps
    /// its argv form.
    #[cfg(unix)]
    #[tokio::test]
    async fn oversized_prompt_reaches_claude_on_stdin_not_argv_6807() {
        let tmp = TempDir::new().expect("tempdir");
        let binary_path = tmp.path().join("claude");
        fs::write(
            &binary_path,
            r#"#!/usr/bin/env bash
set -euo pipefail
dir="$(dirname "$0")"
: > "$dir/claude_args.bin"
for arg in "$@"; do
  printf '%s\0' "$arg" >> "$dir/claude_args.bin"
done
if [[ "${*: -1}" == "--" ]]; then
  cat > "$dir/claude_stdin.bin"
fi
printf '{"type":"result","subtype":"turn_completed","usage":{"input_tokens":0,"output_tokens":0}}\n'
"#,
        )
        .expect("write stdin-capturing fake claude");
        fs::set_permissions(&binary_path, fs::Permissions::from_mode(0o755)).unwrap();
        let client = test_client(binary_path);

        let prompt = format!("-job result {}\nreceipt tail: done", "r".repeat(200 * 1024));
        assert!(prompt.len() > 128 * 1024);
        let mut config = launch_config_for_provider_test(&prompt);
        config.resume_session_id = Some("previous-turn".to_string());
        let (mut process, _rx) = client
            .launch(
                &config,
                CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
            )
            .expect("an oversized prompt must not fail the launch (E2BIG)");
        assert!(process.wait().await.expect("wait fake claude").success());

        let args = read_nul_args(&tmp.path().join("claude_args.bin"));
        assert_eq!(args.last().map(String::as_str), Some("--"), "{args:?}");
        assert!(args.iter().all(|arg| arg.len() < 4096), "no prompt in argv");
        assert!(args.contains(&"--resume=previous-turn".to_string()));
        assert_eq!(
            fs::read(tmp.path().join("claude_stdin.bin")).expect("captured stdin"),
            prompt.as_bytes(),
            "the prompt must reach stdin byte-for-byte"
        );

        // A small prompt keeps today's argv shape exactly.
        let config = launch_config_for_provider_test("small prompt");
        let (mut process, _rx) = client
            .launch(
                &config,
                CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
            )
            .unwrap();
        assert!(process.wait().await.unwrap().success());
        let args = read_nul_args(&tmp.path().join("claude_args.bin"));
        assert_prompt_is_final_verbatim(&args, "small prompt");
    }

    // #1662: verify argv-prompt Claude launches detach stdin when caller stdin is an open pipe.
    #[cfg(unix)]
    #[tokio::test]
    async fn claude_launch_without_stdin_prompt_uses_null_stdin_when_caller_stdin_is_open_pipe_1662()
     {
        const CHILD_ENV: &str = "SEED_CLAUDE_OPEN_PIPE_STDIN_CHILD";
        const TEST_FILTER: &str = "claude::tests::claude_launch_without_stdin_prompt_uses_null_stdin_when_caller_stdin_is_open_pipe_1662";

        if rsi_common::identity::env_var(CHILD_ENV).ok().as_deref() != Some("1") {
            let mut child = Command::new(std::env::current_exe().expect("current test exe"))
                .args(["--exact", TEST_FILTER, "--nocapture"])
                .env(CHILD_ENV, "1")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn child test with open stdin pipe");
            // #1662: hold the pipe write end open until child exit so inherited stdin would block.
            let keep_stdin_open = child.stdin.take().expect("child piped stdin");
            let mut stdout = child.stdout.take().expect("child stdout");
            let mut stderr = child.stderr.take().expect("child stderr");
            let stdout_task = tokio::spawn(async move {
                use tokio::io::AsyncReadExt;
                let mut buf = Vec::new();
                let _ = stdout.read_to_end(&mut buf).await;
                String::from_utf8_lossy(&buf).into_owned()
            });
            let stderr_task = tokio::spawn(async move {
                use tokio::io::AsyncReadExt;
                let mut buf = Vec::new();
                let _ = stderr.read_to_end(&mut buf).await;
                String::from_utf8_lossy(&buf).into_owned()
            });
            let status = match tokio::time::timeout(
                std::time::Duration::from_secs(10),
                child.wait(),
            )
            .await
            {
                Ok(result) => result.expect("wait child test"),
                Err(_) => {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    drop(keep_stdin_open);
                    let out = stdout_task.await.unwrap_or_default();
                    let err = stderr_task.await.unwrap_or_default();
                    panic!("child test hung with open stdin pipe\nstdout:\n{out}\nstderr:\n{err}");
                }
            };
            drop(keep_stdin_open);
            let out = stdout_task.await.unwrap_or_default();
            let err = stderr_task.await.unwrap_or_default();
            assert!(
                status.success(),
                "child test failed ({status})\nstdout:\n{out}\nstderr:\n{err}"
            );
            return;
        }

        // #1662: confirm the child process itself sees an open, readable-blocked pipe on fd 0.
        let mut stat: nix::libc::stat = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { nix::libc::fstat(0, &mut stat) }, 0);
        assert_eq!(
            stat.st_mode & nix::libc::S_IFMT,
            nix::libc::S_IFIFO,
            "child stdin must be a pipe"
        );
        let mut pfd = nix::libc::pollfd {
            fd: 0,
            events: nix::libc::POLLIN,
            revents: 0,
        };
        assert_eq!(
            unsafe { nix::libc::poll(&mut pfd, 1, 0) },
            0,
            "child stdin pipe must remain open without data or EOF (revents={:#x})",
            pfd.revents
        );

        let tmp = TempDir::new().expect("tempdir");
        let binary_path = tmp.path().join("fake-claude-stdin-eof");
        fs::write(
            &binary_path,
            r#"#!/bin/sh
bytes=$(wc -c | tr -d '[:space:]')
printf '{"type":"result","subtype":"turn_completed","stdin_bytes":%s,"stdin_eof":true,"usage":{"input_tokens":0,"output_tokens":0}}\n' "$bytes"
"#,
        )
        .expect("write fake claude");
        fs::set_permissions(&binary_path, fs::Permissions::from_mode(0o755)).unwrap();

        let client = test_client(binary_path);
        let cfg = launch_config_for_provider_test("argv prompt");
        let (mut process, mut rx) = client
            .launch(
                &cfg,
                CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
            )
            .expect("launch argv-prompt claude with open caller stdin");

        let mut observed_stdin_bytes = None;
        let mut observed_stdin_eof = false;
        let read_result = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(event) = rx.recv().await {
                if event.event_type == "result" {
                    observed_stdin_bytes = event.data["stdin_bytes"].as_u64();
                    observed_stdin_eof = event.data["stdin_eof"].as_bool().unwrap_or(false);
                }
            }
        })
        .await;
        if read_result.is_err() {
            let _ = process.kill().await;
            panic!("fake claude hung reading stdin while caller stdin was an open pipe");
        }
        assert!(process.wait().await.expect("wait fake claude").success());
        assert_eq!(observed_stdin_bytes, Some(0));
        assert!(observed_stdin_eof);

        // #1662: keep the oversized-prompt piped stdin path intact while caller stdin is an open pipe.
        let large_prompt = format!("piped-head-{}", "x".repeat(128 * 1024));
        let large_cfg = launch_config_for_provider_test(&large_prompt);
        let (mut large_process, mut large_rx) = client
            .launch(
                &large_cfg,
                CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
            )
            .expect("launch oversized-prompt claude with piped stdin");
        let mut large_stdin_bytes = None;
        let large_read = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(event) = large_rx.recv().await {
                if event.event_type == "result" {
                    large_stdin_bytes = event.data["stdin_bytes"].as_u64();
                }
            }
        })
        .await;
        if large_read.is_err() {
            let _ = large_process.kill().await;
            panic!("oversized-prompt claude hung reading piped stdin");
        }
        assert!(
            large_process
                .wait()
                .await
                .expect("wait large claude")
                .success()
        );
        assert_eq!(large_stdin_bytes, Some(large_prompt.len() as u64));
    }

    /// #6816: a system prompt larger than the kernel's single-argument limit
    /// (Linux `MAX_ARG_STRLEN`, 128 KiB) used to fail the spawn with E2BIG, as
    /// an oversized prompt did (#6807). It now reaches the CLI byte-for-byte
    /// through `--system-prompt-file`, with no `--system-prompt=` in argv; a
    /// small system prompt keeps its exact argv.
    #[cfg(unix)]
    #[tokio::test]
    async fn oversized_system_prompt_reaches_claude_in_a_file_not_argv_6816() {
        let tmp = TempDir::new().expect("tempdir");
        let binary_path = tmp.path().join("claude");
        fs::write(
            &binary_path,
            r#"#!/usr/bin/env bash
set -euo pipefail
dir="$(dirname "$0")"
: > "$dir/claude_args.bin"
rm -f "$dir/claude_system_prompt.bin"
for arg in "$@"; do
  printf '%s\0' "$arg" >> "$dir/claude_args.bin"
  case "$arg" in
    --system-prompt-file=*) cp "${arg#--system-prompt-file=}" "$dir/claude_system_prompt.bin" ;;
  esac
done
printf '{"type":"result","subtype":"turn_completed","usage":{"input_tokens":0,"output_tokens":0}}\n'
"#,
        )
        .expect("write system-prompt-capturing fake claude");
        fs::set_permissions(&binary_path, fs::Permissions::from_mode(0o755)).unwrap();
        let client = test_client(binary_path);
        let args_path = tmp.path().join("claude_args.bin");
        let captured_path = tmp.path().join("claude_system_prompt.bin");

        let system = format!("-preamble {}\ntail marker", "s".repeat(200 * 1024));
        assert!(system.len() > 128 * 1024);
        let (_root, scratch) = execution_scratch_fixture();
        let mut config = launch_config_for_provider_test("the prompt");
        config.system_prompt = Some(system.clone());
        config.execution_scratch = Some(scratch);
        let (mut process, _rx) = client
            .launch(
                &config,
                CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
            )
            .expect("an oversized system prompt must not fail the launch (E2BIG)");
        assert!(process.wait().await.expect("wait fake claude").success());

        let args = read_nul_args(&args_path);
        assert!(
            args.iter().all(|arg| arg.len() < 4096),
            "no oversized system prompt in argv"
        );
        assert!(
            !args.iter().any(|arg| arg.starts_with("--system-prompt=")),
            "{args:?}"
        );
        assert!(
            args.iter()
                .any(|arg| arg.starts_with("--system-prompt-file=")),
            "{args:?}"
        );
        assert_prompt_is_final_verbatim(&args, "the prompt");
        assert_eq!(
            fs::read(&captured_path).expect("the CLI read the system prompt file"),
            system.as_bytes(),
            "the system prompt must reach the CLI byte-for-byte"
        );

        // A small system prompt keeps today's argv shape exactly.
        let mut config = launch_config_for_provider_test("the prompt");
        config.system_prompt = Some("small system prompt".to_string());
        let (mut process, _rx) = client
            .launch(
                &config,
                CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
            )
            .unwrap();
        assert!(process.wait().await.unwrap().success());
        let args = read_nul_args(&args_path);
        assert!(args.contains(&"--system-prompt=small system prompt".to_string()));
        assert!(
            !args
                .iter()
                .any(|arg| arg.starts_with("--system-prompt-file")),
            "{args:?}"
        );
        assert!(!captured_path.exists());
    }

    /// #1549: headless sessions must not be offered Claude Code's native
    /// wake/cron tools, which never fire under `claude -p`.
    #[cfg(unix)]
    #[tokio::test]
    async fn launch_denies_native_wake_and_cron_tools() {
        let tmp = TempDir::new().expect("tempdir");
        let (binary_path, args_path) = install_fake_claude(tmp.path());
        let client = test_client(binary_path);
        let mut config = launch_config_for_provider_test("test query");
        config.resume_session_id = Some("previous-turn".to_string());
        let (mut process, _rx) = client
            .launch(
                &config,
                CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
            )
            .expect("launch fake claude");
        process.wait().await.expect("wait fake claude");

        let args = read_nul_args(&args_path);
        let denied = args
            .iter()
            .find_map(|arg| arg.strip_prefix("--disallowedTools="))
            .unwrap_or_else(|| panic!("no --disallowedTools in {args:?}"));
        for tool in [
            "ScheduleWakeup",
            "CronCreate",
            "CronDelete",
            "CronList",
            // #6170: results that only arrive as a later in-session
            // notification strand a headless turn that waits on them.
            "Monitor",
            "TaskOutput",
            "TaskStop",
        ] {
            assert!(
                denied.split(',').any(|t| t == tool),
                "{tool} not denied: {denied}"
            );
        }
        assert_prompt_is_final_verbatim(&args, "test query");
    }

    /// #1206: fresh and resumed print-mode turns must keep Claude tasks in the
    /// foreground so a stopped background task cannot abort the next prompt.
    #[cfg(unix)]
    #[tokio::test]
    async fn claude_launch_disables_background_tasks_for_fresh_and_resumed_turns() {
        let tmp = TempDir::new().expect("tempdir");
        let (binary_path, args_path) = install_fake_claude(tmp.path());
        let client = test_client(binary_path);

        for resume_session_id in [None, Some("previous-turn".to_string())] {
            let mut config = launch_config_for_provider_test("How is it now?");
            config.resume_session_id = resume_session_id;
            let (mut process, mut rx) = client
                .launch(
                    &config,
                    CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
                )
                .expect("launch fake claude");
            assert!(process.wait().await.expect("wait fake claude").success());
            assert_eq!(
                fs::read_to_string(tmp.path().join("claude_background_tasks_env.txt"))
                    .expect("read background task environment"),
                "1",
                "background tasks must be disabled for resume {:?}",
                config.resume_session_id
            );
            assert_prompt_is_final_verbatim(&read_nul_args(&args_path), "How is it now?");
            let event = rx.recv().await.expect("terminal result");
            assert_eq!(event.event_type, "result");
            assert_eq!(event.data["subtype"], "turn_completed");
        }
    }

    /// #3565: every managed Claude launch (fresh and resumed) carries the CLI's
    /// own switch that turns the per-tool-call `<total_tokens>` reminder off.
    /// #7689: and the operator's prompt-cache TTL, `1h` by default.
    #[cfg(unix)]
    #[tokio::test]
    async fn claude_launch_turns_the_total_tokens_reminder_off() {
        let tmp = TempDir::new().expect("tempdir");
        let (binary_path, _args_path) = install_fake_claude(tmp.path());
        let client = test_client_with_subagents(binary_path, None, None);

        for resume_session_id in [None, Some("previous-turn".to_string())] {
            let mut config = launch_config_for_provider_test("How is it now?");
            config.resume_session_id = resume_session_id;
            let (mut process, _rx) = client
                .launch(
                    &config,
                    CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
                )
                .expect("launch fake claude");
            assert!(process.wait().await.expect("wait fake claude").success());
            assert_eq!(
                fs::read_to_string(tmp.path().join("claude_total_tokens_env.txt"))
                    .expect("read total tokens environment"),
                "off",
                "the reminder must be off for resume {:?}",
                config.resume_session_id
            );
            assert_eq!(
                fs::read_to_string(tmp.path().join("claude_prompt_cache_ttl_env.txt"))
                    .expect("read prompt cache ttl environment"),
                "1h",
                "the default prompt-cache TTL for resume {:?}",
                config.resume_session_id
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn claude_launch_sets_the_operator_prompt_cache_ttl_7689() {
        for (setting, expected) in [("1h", "1h"), ("5m", "5m"), ("cli_default", "UNSET")] {
            for resume_session_id in [None, Some("previous-turn".to_string())] {
                let tmp = TempDir::new().expect("tempdir");
                let (binary_path, _args_path) = install_fake_claude(tmp.path());
                let client = test_client_with_subagents(binary_path, None, None);
                client
                    .runtime_config
                    .as_ref()
                    .expect("runtime config")
                    .update_field("claude_prompt_cache_ttl", &serde_json::json!(setting))
                    .expect("valid ttl");
                let mut config = launch_config_for_provider_test("How is it now?");
                config.resume_session_id = resume_session_id.clone();
                let (mut process, _rx) = client
                    .launch(
                        &config,
                        CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
                    )
                    .expect("launch fake claude");
                assert!(process.wait().await.expect("wait fake claude").success());
                assert_eq!(
                    fs::read_to_string(tmp.path().join("claude_prompt_cache_ttl_env.txt"))
                        .expect("read prompt cache ttl environment"),
                    expected,
                    "setting {setting} resume {resume_session_id:?}"
                );
            }
        }
    }

    /// #7548: an agent launch (fresh and resumed) turns the claude.ai
    /// connectors off with the CLI's own variable, so the account's connector
    /// tools and instructions never reach an agent's prompt; the operator's
    /// own session (checked as no agent, or never checked) gets exactly the
    /// environment the daemon has.
    #[cfg(unix)]
    #[tokio::test]
    async fn claude_launch_turns_claude_ai_connectors_off_for_agents_only() {
        let tmp = TempDir::new().expect("tempdir");
        let (binary_path, _args_path) = install_fake_claude(tmp.path());
        let client = test_client(binary_path);
        let operator_env = rsi_common::identity::env_var(CLAUDE_CLAUDEAI_CONNECTORS_ENV)
            .unwrap_or_else(|_| "UNSET".to_string());

        for (verdict, expected) in [
            (Some(true), CLAUDE_CLAUDEAI_CONNECTORS_OFF.to_string()),
            (Some(false), operator_env.clone()),
            (None, operator_env),
        ] {
            let session_id = uuid::Uuid::new_v4();
            if let Some(managed_agent) = verdict {
                record_managed_agent_dispatch(session_id, managed_agent);
            }
            for resume_session_id in [None, Some("previous-turn".to_string())] {
                let mut config = launch_config_for_provider_test("How is it now?");
                config.rsi_session_id = Some(session_id);
                config.resume_session_id = resume_session_id;
                let (mut process, _rx) = client
                    .launch(
                        &config,
                        CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
                    )
                    .expect("launch fake claude");
                assert!(process.wait().await.expect("wait fake claude").success());
                assert_eq!(
                    fs::read_to_string(tmp.path().join("claude_connectors_env.txt"))
                        .expect("read connectors environment"),
                    expected,
                    "dispatch verdict {verdict:?}, resume {:?}",
                    config.resume_session_id
                );
            }
        }
    }

    /// #8784: a managed agent's launch denies the delegation tools, names the project setting source and turns bundled skills off.
    #[cfg(unix)]
    #[tokio::test]
    async fn claude_launch_gives_a_managed_agent_only_rsi_tools_and_skills() {
        async fn launch(
            isolation: &str,
            managed_agent: bool,
            working_dir: &Path,
        ) -> (Vec<String>, String) {
            let tmp = TempDir::new().expect("tempdir");
            let (binary_path, args_path) = install_fake_claude(tmp.path());
            let client = test_client_with_isolation(binary_path, isolation);
            let session_id = uuid::Uuid::new_v4();
            record_managed_agent_dispatch(session_id, managed_agent);
            let mut config = launch_config_for_provider_test("q");
            config.rsi_session_id = Some(session_id);
            config.working_dir = Some(working_dir.to_path_buf());
            let (mut process, _rx) = client
                .launch(
                    &config,
                    CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
                )
                .expect("launch fake claude");
            assert!(process.wait().await.expect("wait fake claude").success());
            let bundled = fs::read_to_string(tmp.path().join("claude_bundled_skills_env.txt"))
                .expect("read bundled skills environment");
            (read_nul_args_keeping_empty(&args_path), bundled)
        }
        let source_pairs = |args: &[String]| -> Vec<String> {
            args.windows(2)
                .filter(|pair| pair[0] == "--setting-sources")
                .map(|pair| pair[1].clone())
                .collect()
        };
        let denied = |args: &[String]| -> Vec<String> {
            args.iter()
                .find_map(|arg| arg.strip_prefix("--disallowedTools="))
                .expect("--disallowedTools")
                .split(',')
                .map(str::to_string)
                .collect()
        };
        let repo = rsid_ops::skill_delivery::test_seam::repo_with_skills(
            rsi_common::provider_skill_delivery::CLAUDE_SKILLS_DIR,
            &["alpha"],
        );

        let (agent, bundled) = launch("off", true, repo.path()).await;
        let denied_agent = denied(&agent);
        for tool in [
            "ScheduleWakeup",
            "Monitor",
            "Agent",
            "Workflow",
            "ListAgents",
            "ReportFindings",
        ] {
            assert!(
                denied_agent.iter().any(|t| t == tool),
                "{tool} must be denied: {denied_agent:?}"
            );
        }
        assert_eq!(
            source_pairs(&agent),
            vec!["project".to_string()],
            "{agent:?}"
        );
        assert!(!agent.iter().any(|arg| arg == "--plugin-dir"), "{agent:?}");
        assert_eq!(bundled, CLAUDE_BUNDLED_SKILLS_OFF);

        let (isolated, bundled) = launch("settings", true, repo.path()).await;
        assert_eq!(
            source_pairs(&isolated),
            vec!["user".to_string(), String::new()],
            "{isolated:?}"
        );
        assert!(
            isolated.iter().any(|arg| arg == "--plugin-dir"),
            "{isolated:?}"
        );
        assert_eq!(bundled, CLAUDE_BUNDLED_SKILLS_OFF);

        let operator_env = rsi_common::identity::env_var(CLAUDE_BUNDLED_SKILLS_ENV)
            .unwrap_or_else(|_| "UNSET".to_string());
        let (operator, bundled) = launch("off", false, repo.path()).await;
        assert_eq!(
            denied(&operator),
            CLAUDE_DISALLOWED_TOOLS_ARG
                .strip_prefix("--disallowedTools=")
                .expect("prefix")
                .split(',')
                .map(str::to_string)
                .collect::<Vec<_>>()
        );
        assert_eq!(
            source_pairs(&operator),
            Vec::<String>::new(),
            "{operator:?}"
        );
        assert_eq!(bundled, operator_env);
    }

    /// #2763: subagent governance reaches the Claude process as environment.
    /// The defaults add nothing (the child sees exactly the environment the
    /// daemon had, and the argv is the historical one); a chosen model and cap
    /// become `CLAUDE_CODE_SUBAGENT_MODEL` and
    /// `CLAUDE_CODE_MAX_CONCURRENT_SUBAGENTS` on fresh and resumed turns.
    #[cfg(unix)]
    #[tokio::test]
    async fn claude_launch_passes_subagent_governance_only_when_set() {
        let ambient = |name: &str| {
            rsi_common::identity::env_var(name).unwrap_or_else(|_| "UNSET".to_string())
        };
        let default_env = format!(
            "{}|{}",
            ambient("CLAUDE_CODE_SUBAGENT_MODEL"),
            ambient("CLAUDE_CODE_MAX_CONCURRENT_SUBAGENTS")
        );
        let cases: [(Option<&str>, Option<u64>, String); 4] = [
            (None, None, default_env.clone()),
            (
                Some("haiku"),
                None,
                format!("haiku|{}", ambient("CLAUDE_CODE_MAX_CONCURRENT_SUBAGENTS")),
            ),
            (
                None,
                Some(4),
                format!("{}|4", ambient("CLAUDE_CODE_SUBAGENT_MODEL")),
            ),
            (
                Some("claude-haiku-4-5"),
                Some(2),
                "claude-haiku-4-5|2".to_string(),
            ),
        ];
        let mut baseline_args = None;
        for (model, cap, expected) in cases {
            for resume_session_id in [None, Some("previous-turn".to_string())] {
                let tmp = TempDir::new().expect("tempdir");
                let (binary_path, args_path) = install_fake_claude(tmp.path());
                let client = test_client_with_subagents(binary_path, model, cap);
                let mut config = launch_config_for_provider_test("test query");
                config.resume_session_id = resume_session_id.clone();
                let (mut process, _rx) = client
                    .launch(
                        &config,
                        CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
                    )
                    .expect("launch fake claude");
                assert!(process.wait().await.expect("wait fake claude").success());
                assert_eq!(
                    fs::read_to_string(tmp.path().join("claude_subagent_env.txt"))
                        .expect("read subagent environment"),
                    expected,
                    "model {model:?} cap {cap:?} resume {resume_session_id:?}"
                );
                // Environment only: the argv never changes.
                if resume_session_id.is_none() {
                    let args = read_nul_args(&args_path);
                    assert_eq!(
                        baseline_args.get_or_insert_with(|| args.clone()),
                        &args,
                        "subagent governance must not touch argv"
                    );
                }
            }
        }
    }

    /// #2763: the pure env mapping. Defaults map to nothing.
    #[test]
    fn claude_subagent_env_maps_only_chosen_values() {
        use rsid_store::store_support::provider_settings::SubagentCaps;
        assert!(claude_subagent_env(&SubagentCaps::default()).is_empty());
        assert!(claude_subagent_env(&SubagentCaps::from_settings("", 0)).is_empty());
        assert_eq!(
            claude_subagent_env(&SubagentCaps::from_settings("haiku", 4)),
            vec![
                ("CLAUDE_CODE_SUBAGENT_MODEL", "haiku".to_string()),
                ("CLAUDE_CODE_MAX_CONCURRENT_SUBAGENTS", "4".to_string()),
            ]
        );
    }

    /// #1049: an rsid-launched session (it carries its own attribution token)
    /// gets the per-session PostToolUse boundary-mail hook; a launch without
    /// one keeps the argv it always had, and the token itself is never in argv.
    #[cfg(unix)]
    #[tokio::test]
    async fn launch_installs_the_boundary_mail_hook_only_for_rsid_launched_sessions() {
        async fn argv(token: Option<&str>) -> Vec<String> {
            let tmp = TempDir::new().expect("tempdir");
            let (binary_path, args_path) = install_fake_claude(tmp.path());
            let mut client = test_client(binary_path);
            let rsi_rpc = tmp.path().join("seed-rpc");
            std::fs::write(&rsi_rpc, b"").expect("fake seed-rpc");
            client.boundary_mail_hook_path = Some(rsi_rpc);
            let mut config = launch_config_for_provider_test("q");
            config.rsi_session_token = token.map(Into::into);
            let (mut process, _rx) = client
                .launch(
                    &config,
                    CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
                )
                .expect("launch fake claude");
            process.wait().await.expect("wait fake claude");
            read_nul_args(&args_path)
        }

        let without = argv(None).await;
        assert!(
            !without.iter().any(|arg| arg == "--settings"),
            "{without:?}"
        );

        let with = argv(Some("s3cr3t-token-value")).await;
        let position = with
            .iter()
            .position(|arg| arg == "--settings")
            .expect("--settings present");
        let settings: serde_json::Value =
            serde_json::from_str(&with[position + 1]).expect("settings json");
        let hook = &settings["hooks"]["PostToolUse"][0]["hooks"][0];
        assert_eq!(hook["type"], "command");
        let command = hook["command"].as_str().unwrap();
        // #1183 review: the trusted absolute sibling, single-quoted.
        assert!(command.starts_with("'/"), "{hook}");
        assert!(command.ends_with("/seed-rpc' boundary-mail-hook"), "{hook}");
        // #1097: the same hook also routes heavy Bash commands through the
        // spill wrapper at PreToolUse.
        let pre = &settings["hooks"]["PreToolUse"][0];
        assert_eq!(pre["matcher"], "Bash");
        assert!(
            pre["hooks"][0]["command"]
                .as_str()
                .unwrap()
                .ends_with("boundary-mail-hook"),
            "{pre}"
        );
        // Hub #1161: and answers a headless AskUserQuestion with the typed
        // undeliverable notice at PreToolUse.
        let ask = &settings["hooks"]["PreToolUse"][1];
        assert_eq!(ask["matcher"], "AskUserQuestion");
        assert_eq!(ask["hooks"][0]["command"], hook["command"]);
        assert!(
            !with.iter().any(|arg| arg.contains("s3cr3t-token-value")),
            "the session token must never be in argv"
        );
        assert_prompt_is_final_verbatim(&with, "q");
    }

    /// #2766: the default (empty) lifecycle set leaves the `--settings`
    /// byte-identical to the custody and mail hooks; enabled events add their
    /// groups running the same command.
    #[cfg(unix)]
    #[tokio::test]
    async fn launch_installs_exactly_the_enabled_lifecycle_hooks() {
        async fn settings(lifecycle: Option<&str>) -> (String, String) {
            let tmp = TempDir::new().expect("tempdir");
            let (binary_path, args_path) = install_fake_claude(tmp.path());
            let mut client = test_client_with_isolation(binary_path, "off");
            if let Some(value) = lifecycle {
                client
                    .runtime_config
                    .as_ref()
                    .expect("runtime config")
                    .update_field("provider_lifecycle_hooks", &serde_json::json!(value))
                    .expect("valid lifecycle set");
            }
            let rsi_rpc = tmp.path().join("seed-rpc");
            std::fs::write(&rsi_rpc, b"").expect("fake seed-rpc");
            client.boundary_mail_hook_path = Some(rsi_rpc.clone());
            let mut config = launch_config_for_provider_test("q");
            config.rsi_session_token = Some("token".into());
            let (mut process, _rx) = client
                .launch(
                    &config,
                    CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
                )
                .expect("launch fake claude");
            process.wait().await.expect("wait fake claude");
            let args = read_nul_args(&args_path);
            let position = args
                .iter()
                .position(|arg| arg == "--settings")
                .expect("--settings present");
            let command = boundary_mail_hook_command(Some(&rsi_rpc), &[]).expect("hook command");
            (args[position + 1].clone(), command)
        }

        let (default, command) = settings(None).await;
        assert_eq!(
            default,
            rsi_common::boundary_mail_hook::claude_settings_json(&command),
            "empty set: byte-identical to the custody and mail hooks"
        );
        let (none, command) = settings(Some("none")).await;
        assert_eq!(
            none,
            rsi_common::boundary_mail_hook::claude_settings_json(&command)
        );

        let (both, command) = settings(Some("StopFailure,PreCompact")).await;
        let value: serde_json::Value = serde_json::from_str(&both).expect("settings json");
        for event in ["StopFailure", "PreCompact"] {
            let handler = &value["hooks"][event][0]["hooks"][0];
            assert_eq!(handler["command"], command.as_str(), "{event}");
            assert!(handler.get("onFailure").is_none(), "{event}");
        }
        assert_eq!(value["hooks"]["PreToolUse"][0]["matcher"], "Bash");
        assert_eq!(value["hooks"]["PostToolUse"][0]["matcher"], "*");
    }

    /// hub #2919: one fake-Claude launch of a tokened session in a project
    /// that ships a router and a worker preamble; returns its argv and the
    /// startup preamble a fresh launch composes for that project.
    #[cfg(unix)]
    async fn session_start_launch(
        lifecycle: Option<&str>,
        sibling: bool,
        session_id: uuid::Uuid,
        project_preamble: &str,
        system_prompt: impl FnOnce(&str) -> Option<String>,
    ) -> (Vec<String>, String) {
        let tmp = TempDir::new().expect("tempdir");
        let (binary_path, args_path) = install_fake_claude(tmp.path());
        let mut client = test_client_with_isolation(binary_path, "off");
        if let Some(value) = lifecycle {
            client
                .runtime_config
                .as_ref()
                .expect("runtime config")
                .update_field("provider_lifecycle_hooks", &serde_json::json!(value))
                .expect("valid lifecycle set");
        }
        let rsi_rpc = tmp.path().join("seed-rpc");
        std::fs::write(&rsi_rpc, b"").expect("fake seed-rpc");
        client.boundary_mail_hook_path = sibling.then_some(rsi_rpc);
        let project = tmp.path().join("project");
        let shared = project.join(".claude/commands/_shared");
        std::fs::create_dir_all(&shared).expect("commands dir");
        std::fs::create_dir_all(project.join(".git")).expect("git marker");
        std::fs::write(
            project.join(".claude/commands/orchestration_router.md"),
            "ROUTER",
        )
        .expect("router");
        std::fs::write(shared.join("worker_preamble.md"), project_preamble).expect("preamble");
        let preamble = crate::provider_preamble::startup_parts(
            rsi_common::types::SessionKind::Standard,
            &project,
        )
        .join("\n\n");
        let mut config = launch_config_for_provider_test("q");
        config.rsi_session_token = Some("token".into());
        config.rsi_session_id = Some(session_id);
        config.working_dir = Some(project);
        config.system_prompt = system_prompt(&preamble);
        let (mut process, _rx) = client
            .launch(
                &config,
                CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
            )
            .expect("launch fake claude");
        process.wait().await.expect("wait fake claude");
        (read_nul_args(&args_path), preamble)
    }

    #[cfg(unix)]
    fn system_prompt_arg(args: &[String]) -> Option<String> {
        args.iter()
            .find_map(|arg| arg.strip_prefix("--system-prompt="))
            .map(str::to_string)
    }

    /// hub #2919: with `SessionStart` on, the fresh launch's system prompt no
    /// longer starts with the preamble, the `SessionStart` hook is installed,
    /// and the hook's daemon claim returns exactly the preamble left out.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_session_start_launch_moves_the_preamble_from_the_system_prompt_to_the_hook() {
        let session = uuid::Uuid::new_v4();
        let rest = "## RSI session identity\nYou are running as provider `Claude`.";
        let (args, preamble) = session_start_launch(
            Some("SessionStart"),
            true,
            session,
            "WORKER PREAMBLE",
            |p| Some(format!("{p}\n\n{rest}")),
        )
        .await;
        assert!(
            preamble.starts_with("ROUTER\n\nWORKER PREAMBLE"),
            "{preamble}"
        );
        assert_eq!(system_prompt_arg(&args).as_deref(), Some(rest));
        let position = args.iter().position(|arg| arg == "--settings").unwrap();
        let settings: serde_json::Value = serde_json::from_str(&args[position + 1]).unwrap();
        let handler = &settings["hooks"]["SessionStart"][0]["hooks"][0];
        assert!(
            handler["command"]
                .as_str()
                .unwrap()
                .ends_with("boundary-mail-hook"),
            "{settings}"
        );
        assert_eq!(
            crate::session_start_preamble::claim_for_hook(session, "startup"),
            Some(preamble)
        );
        assert_prompt_is_final_verbatim(&args, "q");
        crate::session_start_preamble::forget(session);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn long_preambles_use_numbered_hooks_unless_a_part_exceeds_the_cap() {
        use crate::session_start_preamble::{claim_part_for_hook, forget};
        use rsi_common::provider_lifecycle_hooks::MAX_SESSION_START_CONTEXT_CHARS;
        for project_chars in [7000, MAX_SESSION_START_CONTEXT_CHARS + 1] {
            let session = uuid::Uuid::new_v4();
            let (args, preamble) = session_start_launch(
                Some("SessionStart"),
                true,
                session,
                &"P".repeat(project_chars),
                |p| Some(format!("{p}\n\nREST")),
            )
            .await;
            assert!(preamble.chars().count() > MAX_SESSION_START_CONTEXT_CHARS);
            if project_chars > MAX_SESSION_START_CONTEXT_CHARS {
                assert_eq!(
                    system_prompt_arg(&args),
                    Some(format!("{preamble}\n\nREST"))
                );
                assert!(claim_part_for_hook(session, "startup", Some(1)).is_none());
            } else {
                assert_eq!(system_prompt_arg(&args).as_deref(), Some("REST"));
                let position = args.iter().position(|arg| arg == "--settings").unwrap();
                let settings: serde_json::Value =
                    serde_json::from_str(&args[position + 1]).unwrap();
                let handlers = settings["hooks"]["SessionStart"][0]["hooks"]
                    .as_array()
                    .unwrap();
                assert_eq!(handlers.len(), 2);
                let mut bodies = Vec::new();
                for (index, handler) in handlers.iter().enumerate() {
                    assert!(
                        handler["command"]
                            .as_str()
                            .unwrap()
                            .ends_with(&format!("--session-start-part={}", index + 1))
                    );
                    let claim = claim_part_for_hook(session, "startup", Some(index + 1)).unwrap();
                    assert!(claim.text.chars().count() <= MAX_SESSION_START_CONTEXT_CHARS);
                    bodies.push(claim.text.split_once("\n\n").unwrap().1.to_string());
                }
                assert_eq!(bodies.join("\n\n"), preamble);
            }
            forget(session);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn verified_node_preamble_is_deferred_to_session_start_hooks() {
        use crate::session_start_preamble::{claim_for_hook, claim_part_for_hook, forget};
        use rsi_common::provider_lifecycle_hooks::MAX_SESSION_START_CONTEXT_CHARS;

        let worker_preamble = format!(
            "Finish the assigned deliverable, verify it, commit scoped changes.\n\n\
             ## Verification\n\n\
             <!-- manager-worker-verification:start -->\n{}\n\
             <!-- manager-worker-verification:end -->\n\n\
             Language policy: AGENTS.md.\n",
            "V".repeat(MAX_SESSION_START_CONTEXT_CHARS)
        );
        assert!(
            worker_preamble.chars().count() > MAX_SESSION_START_CONTEXT_CHARS,
            "unrendered worker preamble should exceed the SessionStart cap"
        );

        let raw_session = uuid::Uuid::new_v4();
        let (raw_args, raw_preamble) = session_start_launch(
            Some("SessionStart"),
            true,
            raw_session,
            &worker_preamble,
            |p| Some(format!("{p}\n\nREST")),
        )
        .await;
        assert_eq!(
            system_prompt_arg(&raw_args),
            Some(format!("{raw_preamble}\n\nREST"))
        );
        assert!(claim_part_for_hook(raw_session, "startup", Some(1)).is_none());
        forget(raw_session);

        let verified_session = uuid::Uuid::new_v4();
        let mut rendered_preamble = String::new();
        let (verified_args, _) = session_start_launch(
            Some("SessionStart"),
            true,
            verified_session,
            &worker_preamble,
            |raw| {
                let mut parts = vec![raw.to_string()];
                assert!(crate::provider_preamble::render_verified_node_preamble(
                    &mut parts
                ));
                rendered_preamble = parts.pop().expect("rendered preamble");
                Some(format!("{rendered_preamble}\n\nREST"))
            },
        )
        .await;
        assert_eq!(system_prompt_arg(&verified_args).as_deref(), Some("REST"));
        let position = verified_args
            .iter()
            .position(|arg| arg == "--settings")
            .unwrap();
        let settings: serde_json::Value =
            serde_json::from_str(&verified_args[position + 1]).unwrap();
        let handlers = settings["hooks"]["SessionStart"][0]["hooks"]
            .as_array()
            .unwrap();
        assert!(!handlers.is_empty());
        let claimed = if handlers.len() == 1 {
            claim_for_hook(verified_session, "startup").expect("single deferred part")
        } else {
            let mut bodies = Vec::new();
            for (index, handler) in handlers.iter().enumerate() {
                assert!(
                    handler["command"]
                        .as_str()
                        .unwrap()
                        .ends_with(&format!("--session-start-part={}", index + 1))
                );
                let claim =
                    claim_part_for_hook(verified_session, "startup", Some(index + 1)).unwrap();
                assert!(claim.text.chars().count() <= MAX_SESSION_START_CONTEXT_CHARS);
                bodies.push(claim.text.split_once("\n\n").unwrap().1.to_string());
            }
            bodies.join("\n\n")
        };
        assert_eq!(claimed, rendered_preamble);
        forget(verified_session);
    }

    /// hub #2919: a preamble the hook never claimed goes back in front of the
    /// next turn's system prompt, once.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_missed_claude_session_start_hook_falls_back_to_the_system_prompt() {
        let session = uuid::Uuid::new_v4();
        let (first, preamble) = session_start_launch(
            Some("SessionStart"),
            true,
            session,
            "WORKER PREAMBLE",
            |p| Some(p.to_string()),
        )
        .await;
        assert_eq!(
            system_prompt_arg(&first),
            None,
            "the whole prompt was the preamble"
        );
        let (resumed, _) = session_start_launch(
            Some("SessionStart"),
            true,
            session,
            "WORKER PREAMBLE",
            |_| Some("CONTEXT".to_string()),
        )
        .await;
        assert_eq!(
            system_prompt_arg(&resumed),
            Some(format!("{preamble}\n\nCONTEXT"))
        );
        assert_eq!(
            crate::session_start_preamble::claim_for_hook(session, "resume"),
            None
        );
        let (again, _) = session_start_launch(
            Some("SessionStart"),
            true,
            session,
            "WORKER PREAMBLE",
            |_| Some("CONTEXT".to_string()),
        )
        .await;
        assert_eq!(system_prompt_arg(&again).as_deref(), Some("CONTEXT"));
    }

    /// hub #2919: without SessionStart enabled the system prompt is unchanged.
    #[cfg(unix)]
    #[tokio::test]
    async fn without_a_session_start_hook_the_system_prompt_is_unchanged() {
        for (lifecycle, sibling) in [
            (None, true),
            (Some("none"), true),
            (Some("StopFailure,PreCompact"), true),
        ] {
            let session = uuid::Uuid::new_v4();
            let mut composed = String::new();
            let (args, _) =
                session_start_launch(lifecycle, sibling, session, "WORKER PREAMBLE", |p| {
                    composed = format!("{p}\n\nREST");
                    Some(composed.clone())
                })
                .await;
            assert_eq!(system_prompt_arg(&args), Some(composed), "{lifecycle:?}");
            assert!(
                args.iter().all(|arg| !arg.contains("\"SessionStart\"")),
                "{lifecycle:?}: {args:?}"
            );
            assert_eq!(
                crate::session_start_preamble::claim_for_hook(session, "startup"),
                None
            );
        }
    }

    /// Agent launches must not proceed without the trusted shell guard.
    #[cfg(unix)]
    #[tokio::test]
    async fn launch_without_a_trusted_rsi_rpc_is_refused() {
        for path in [
            None,
            Some(PathBuf::from("seed-rpc")),
            Some(PathBuf::from("/nonexistent/seed-rpc")),
        ] {
            let tmp = TempDir::new().expect("tempdir");
            let (binary_path, args_path) = install_fake_claude(tmp.path());
            let mut client = test_client(binary_path);
            client.boundary_mail_hook_path = path.clone();
            let mut config = launch_config_for_provider_test("q");
            config.rsi_session_token = Some("tok".into());
            let error = match client.launch(
                &config,
                CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
            ) {
                Err(error) => error.to_string(),
                Ok(_) => panic!("launch must be refused: {path:?}"),
            };
            assert!(
                error.contains("seed-rpc") && error.contains("install"),
                "{error}"
            );
            assert!(!args_path.exists());
        }
        assert_eq!(boundary_mail_hook_command(None, &[]), None);
    }

    #[cfg(unix)]
    async fn hook_ask_launch_argv(
        dir: &Path,
        agent: bool,
        read_only: bool,
        proof: Option<std::result::Result<(), &'static str>>,
    ) -> (Vec<String>, Option<&'static str>) {
        use rsi_common::harness_tool_policy::{CliAccessMode, HarnessToolPolicy};
        let (binary_path, args_path) = install_fake_claude(dir);
        let cli = binary_path.clone();
        let mut client = test_client(binary_path);
        let rsi_rpc = dir.join("seed-rpc");
        std::fs::write(&rsi_rpc, b"").expect("fake seed-rpc");
        let mcp = dir.join("seed-agent-mcp");
        std::fs::write(&mcp, b"").expect("fake seed-agent-mcp");
        client.boundary_mail_hook_path = Some(rsi_rpc);
        if let Some(proof) = proof {
            crate::hook_ask_gate::seed_for_test(&mcp, &cli, proof);
        }
        client.agent_mcp_path = Some(mcp);
        let mut config = launch_config_for_provider_test("q");
        if agent {
            config.rsi_session_id = Some(uuid::Uuid::new_v4());
            config.rsi_session_token = Some("tok".into());
        }
        config.tool_policy = read_only.then(|| HarnessToolPolicy {
            cli_access: Some(CliAccessMode::ReadOnly),
            ..HarnessToolPolicy::default()
        });
        let (mut process, _rx) = client
            .launch(
                &config,
                CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
            )
            .expect("launch fake claude");
        process.wait().await.expect("the CLI starts and exits");
        (
            read_nul_args(&args_path),
            config
                .rsi_session_id
                .and_then(crate::hook_ask_gate::take_unavailable),
        )
    }

    #[cfg(unix)]
    fn gateway_args(argv: &[String]) -> serde_json::Value {
        let at = argv
            .iter()
            .position(|arg| arg == "--mcp-config")
            .expect("mcp config");
        let payload: serde_json::Value =
            serde_json::from_str(&argv[at + 1]).expect("mcp config is JSON");
        payload["mcpServers"][AGENT_MCP_SERVER_NAME]["args"].clone()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_launch_without_proof_keeps_todays_arguments_starts_and_records_why_8739() {
        let flag = rsi_common::hook_ask::PERMISSION_PROMPT_FLAG;
        let hook_events = rsi_common::hook_ask::HOOK_EVENTS_FLAG;
        let as_before = |argv: &[String]| {
            assert!(
                !argv.iter().any(|arg| arg == flag
                    || arg == hook_events
                    || arg.contains(rsi_common::hook_ask::PERMISSION_TOOL)
                    || arg.contains(rsi_common::hook_ask::GATEWAY_ARG)),
                "{argv:?}"
            );
            assert_eq!(gateway_args(argv), serde_json::json!([]));
            assert_arg_pair(argv, "--permission-mode", "bypassPermissions");
            assert_prompt_is_final_verbatim(argv, "q");
        };

        let tmp = TempDir::new().expect("tempdir");
        let (never_probed, reason) = hook_ask_launch_argv(tmp.path(), true, false, None).await;
        as_before(&never_probed);
        assert_eq!(reason, Some(crate::hook_ask_gate::PROBE_PENDING));

        for unproven in [
            crate::hook_ask_gate::GATEWAY_DOES_NOT_LIST_TOOL,
            crate::hook_ask_gate::GATEWAY_NOT_RUNNABLE,
            crate::hook_ask_gate::CLI_FLAG_UNKNOWN,
        ] {
            let tmp = TempDir::new().expect("tempdir");
            let (argv, reason) =
                hook_ask_launch_argv(tmp.path(), true, false, Some(Err(unproven))).await;
            as_before(&argv);
            assert_eq!(reason, Some(unproven));
            assert_eq!(
                argv.len(),
                never_probed.len(),
                "every unproven launch has the same arguments"
            );
        }

        let tmp = TempDir::new().expect("tempdir");
        let (proven, reason) = hook_ask_launch_argv(tmp.path(), true, false, Some(Ok(()))).await;
        assert_arg_pair(&proven, flag, "mcp__rsi-agent__rsi_hook_ask");
        assert_eq!(reason, None);
        assert_eq!(
            proven.len(),
            never_probed.len() + 3,
            "proof adds exactly the tool flag, its value and the hook events flag"
        );

        let tmp = TempDir::new().expect("tempdir");
        let (read_only, reason) = hook_ask_launch_argv(
            tmp.path(),
            true,
            true,
            Some(Err(crate::hook_ask_gate::GATEWAY_DOES_NOT_LIST_TOOL)),
        )
        .await;
        assert!(!read_only.iter().any(|arg| arg == flag));
        assert_eq!(
            reason, None,
            "a read-only launch never prompts, so it records nothing"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn only_a_headless_agent_launch_names_the_permission_prompt_tool_8739() {
        async fn argv(dir: &Path, agent: bool, read_only: bool) -> Vec<String> {
            hook_ask_launch_argv(dir, agent, read_only, Some(Ok(())))
                .await
                .0
        }
        let flag = rsi_common::hook_ask::PERMISSION_PROMPT_FLAG;
        let hook_events = rsi_common::hook_ask::HOOK_EVENTS_FLAG;
        assert!(CLAUDE_LAUNCH_FLAGS.contains(&flag));
        assert!(CLAUDE_LAUNCH_FLAGS.contains(&hook_events));

        let tmp = TempDir::new().expect("tempdir");
        let agent = argv(tmp.path(), true, false).await;
        assert_arg_pair(&agent, flag, "mcp__rsi-agent__rsi_hook_ask");
        assert_arg_pair(&agent, "--permission-mode", "bypassPermissions");
        let mcp_config = agent
            .iter()
            .position(|arg| arg == "--mcp-config")
            .expect("the tool's server is configured");
        assert_eq!(agent[mcp_config + 2], flag);
        assert_eq!(agent[mcp_config + 4], hook_events);
        assert_eq!(gateway_args(&agent), serde_json::json!(["--hook-ask-tool"]));
        assert_prompt_is_final_verbatim(&agent, "q");

        let tmp = TempDir::new().expect("tempdir");
        let unmanaged = argv(tmp.path(), false, false).await;
        assert!(
            !unmanaged
                .iter()
                .any(|arg| arg == flag || arg == hook_events || arg == "--mcp-config"),
            "a launch RSI does not manage keeps the CLI's own prompt handling: {unmanaged:?}"
        );

        let tmp = TempDir::new().expect("tempdir");
        let read_only = argv(tmp.path(), true, true).await;
        assert_arg_pair(&read_only, "--permission-mode", "dontAsk");
        assert!(
            !read_only
                .iter()
                .any(|arg| arg == flag || arg == hook_events),
            "{read_only:?}"
        );
        assert_eq!(gateway_args(&read_only), serde_json::json!([]));
    }

    /// #2758: a read-only policy swaps `bypassPermissions` for `dontAsk` with an
    /// explicit read-only tool allowlist, keeps the `rsi-agent` MCP server and
    /// its allow rule and the custody/mail `--settings` hooks, and a launch with
    /// no policy keeps the historical permission flags.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_read_only_policy_maps_to_dont_ask_with_a_read_only_tool_allowlist() {
        use rsi_common::harness_tool_policy::{CliAccessMode, HarnessToolPolicy};
        async fn argv(dir: &Path, policy: Option<HarnessToolPolicy>) -> Vec<String> {
            let (binary_path, args_path) = install_fake_claude(dir);
            let mut client = test_client(binary_path);
            let rsi_rpc = dir.join("seed-rpc");
            std::fs::write(&rsi_rpc, b"").expect("fake seed-rpc");
            let mcp = dir.join("seed-agent-mcp");
            std::fs::write(&mcp, b"").expect("fake seed-agent-mcp");
            client.boundary_mail_hook_path = Some(rsi_rpc);
            client.agent_mcp_path = Some(mcp);
            let mut config = launch_config_for_provider_test("q");
            config.rsi_session_id = Some(uuid::Uuid::new_v4());
            config.rsi_session_token = Some("tok".into());
            config.tool_policy = policy;
            let (mut process, _rx) = client
                .launch(
                    &config,
                    CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
                )
                .expect("launch fake claude");
            process.wait().await.expect("wait fake claude");
            read_nul_args(&args_path)
        }

        let tmp = TempDir::new().expect("tempdir");
        let plain = argv(tmp.path(), None).await;
        assert_arg_pair(&plain, "--permission-mode", "bypassPermissions");
        assert!(
            !plain
                .iter()
                .any(|arg| arg.starts_with("--tools") || arg.starts_with("--allowedTools")),
            "{plain:?}"
        );
        // A policy that sets no CLI access is also today's argv.
        assert_eq!(
            argv(tmp.path(), Some(HarnessToolPolicy::default())).await,
            plain
        );

        let read_only = argv(
            tmp.path(),
            Some(HarnessToolPolicy {
                cli_access: Some(CliAccessMode::ReadOnly),
                ..HarnessToolPolicy::default()
            }),
        )
        .await;
        assert_arg_pair(&read_only, "--permission-mode", "dontAsk");
        assert!(
            !read_only.iter().any(|arg| arg == "bypassPermissions"),
            "{read_only:?}"
        );
        assert!(
            read_only.iter().any(|arg| arg == "--tools=Read,Grep,Glob"),
            "{read_only:?}"
        );
        assert!(
            read_only
                .iter()
                .any(|arg| arg == "--allowedTools=Read,Grep,Glob,mcp__rsi-agent"),
            "{read_only:?}"
        );
        assert!(
            !read_only.iter().any(|arg| arg.contains("Bash")
                && (arg.starts_with("--tools") || arg.starts_with("--allowedTools"))),
            "a read-only session has no shell: {read_only:?}"
        );
        // The wake/cron denial, the rsi-agent MCP server and both hooks stay.
        assert!(
            read_only
                .iter()
                .any(|arg| arg == CLAUDE_DISALLOWED_TOOLS_ARG)
        );
        let mcp_at = read_only
            .iter()
            .position(|arg| arg == "--mcp-config")
            .expect("rsi-agent MCP config kept");
        assert!(read_only[mcp_at + 1].contains(AGENT_MCP_SERVER_NAME));
        let settings_at = read_only
            .iter()
            .position(|arg| arg == "--settings")
            .expect("hook settings kept");
        let settings: serde_json::Value =
            serde_json::from_str(&read_only[settings_at + 1]).expect("settings json");
        assert_eq!(settings["hooks"]["PreToolUse"][0]["matcher"], "Bash");
        assert!(settings["hooks"]["PostToolUse"][0]["hooks"][0]["command"].is_string());
        assert_prompt_is_final_verbatim(&read_only, "q");
        // Everything outside the permission flags is unchanged.
        let strip = |args: &[String]| -> Vec<String> {
            args.iter()
                .filter(|arg| {
                    !arg.starts_with("--tools")
                        && !arg.starts_with("--allowedTools")
                        && *arg != "dontAsk"
                        && *arg != "bypassPermissions"
                        && *arg != rsi_common::hook_ask::PERMISSION_PROMPT_FLAG
                        && *arg != "mcp__rsi-agent__rsi_hook_ask"
                        && *arg != rsi_common::hook_ask::HOOK_EVENTS_FLAG
                })
                .map(|arg| arg.replace(r#""args":["--hook-ask-tool"]"#, r#""args":[]"#))
                .collect()
        };
        assert_eq!(strip(&read_only), strip(&plain));
    }

    /// Capture the argv `launch()` actually emits for `policy`.
    #[cfg(unix)]
    async fn argv_for_isolation(policy: Option<&str>) -> Vec<String> {
        let tmp = TempDir::new().expect("tempdir");
        let (binary_path, args_path) = install_fake_claude(tmp.path());
        let client = match policy {
            Some(p) => test_client_with_isolation(binary_path, p),
            None => test_client(binary_path),
        };
        let config = launch_config_for_provider_test("test query");
        let (mut process, _rx) = client
            .launch(
                &config,
                CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
            )
            .expect("launch fake claude");
        let status = process.wait().await.expect("wait fake claude");
        assert!(status.success(), "fake claude failed: {status}");
        read_nul_args(&args_path)
    }

    /// #6582: a multi-paragraph prompt reaches the Claude CLI as one argv
    /// element, byte-identical (newlines, blank-line runs, inner spaces).
    #[cfg(unix)]
    #[tokio::test]
    async fn multi_paragraph_query_reaches_claude_argv_byte_identical() {
        let query = "First paragraph,\nsecond line.\n\nSecond  paragraph.\n\n\n  Third.";
        let tmp = TempDir::new().expect("tempdir");
        let (binary_path, args_path) = install_fake_claude(tmp.path());
        let client = test_client(binary_path);
        let config = launch_config_for_provider_test(query);
        let (mut process, _rx) = client
            .launch(
                &config,
                CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
            )
            .expect("launch fake claude");
        let status = process.wait().await.expect("wait fake claude");
        assert!(status.success(), "fake claude failed: {status}");
        let argv = read_nul_args(&args_path);
        assert_eq!(argv.last().map(String::as_str), Some(query));
    }

    /// BINDING CONSTRAINT: an operator who sets nothing must get the argv this
    /// launch path emitted before config isolation existed.
    ///
    /// This is a byte-for-byte equality assertion against the historical argv,
    /// not a spot check, so ANY future flag added unconditionally to `launch()`
    /// trips it and forces a deliberate decision about the default.
    #[cfg(unix)]
    #[tokio::test]
    async fn default_launch_argv_is_unchanged_by_config_isolation() {
        // The exact argv `launch()` built before this feature, for a config
        // whose optional fields are all `None`.
        let historical = vec![
            "-p".to_string(),
            "--output-format".to_string(),
            "stream-json".to_string(),
            "--verbose".to_string(),
            "--permission-mode".to_string(),
            "bypassPermissions".to_string(),
            "--disallowedTools=ScheduleWakeup,CronCreate,CronDelete,CronList,Monitor,TaskOutput,TaskStop"
                .to_string(),
            "--".to_string(),
            "test query".to_string(),
        ];

        // A daemon with no runtime config at all (e.g. a discovery client).
        assert_eq!(
            argv_for_isolation(None).await,
            historical,
            "absent runtime config must reproduce the historical argv"
        );

        // And the shipped default value of the new setting.
        assert_eq!(
            argv_for_isolation(Some("off")).await,
            historical,
            "the default `off` policy must reproduce the historical argv"
        );
    }

    /// The opt-in policies must actually reach the CLI.
    ///
    /// `[observed]` against claude 2.1.259 in a fixture repo carrying a
    /// `SessionStart` hook and a `.mcp.json`: the default argv ran the hook and
    /// connected the server; adding these flags blocked both while leaving
    /// `permissionMode: bypassPermissions` and ambient OAuth intact.
    #[cfg(unix)]
    #[tokio::test]
    async fn opt_in_config_isolation_passes_isolation_flags() {
        let settings = argv_for_isolation(Some("settings")).await;
        // Drops the repo-controlled `project` and `local` settings sources,
        // which is what carries its hooks.
        assert_arg_pair(&settings, "--setting-sources", "user");
        assert!(
            !settings.iter().any(|a| a == "--strict-mcp-config"),
            "`settings` must leave MCP discovery alone: {settings:?}"
        );

        let strict = argv_for_isolation(Some("strict")).await;
        assert_arg_pair(&strict, "--setting-sources", "user");
        assert!(
            strict.iter().any(|a| a == "--strict-mcp-config"),
            "`strict` must also isolate MCP servers: {strict:?}"
        );

        // Both levels must keep the permission mode on the CLI flag: a
        // `defaultMode` of `bypassPermissions` is ignored when it comes from a
        // settings file, so isolation must never push it into one.
        for args in [&settings, &strict] {
            assert_arg_pair(args, "--permission-mode", "bypassPermissions");
            assert_prompt_is_final_verbatim(args, "test query");
        }
    }

    /// A tokened session gets the daemon's `seed-agent-mcp` gateway as its
    /// typed `rsi_control_*` tool surface; the token itself stays in the
    /// environment and never reaches argv.
    #[cfg(unix)]
    #[tokio::test]
    async fn tokened_launch_connects_agent_mcp_gateway_without_token_in_argv() {
        let tmp = TempDir::new().expect("tempdir");
        let (binary_path, args_path) = install_fake_claude(tmp.path());
        let gateway = tmp.path().join("seed-agent-mcp");
        fs::write(&gateway, "#!/bin/sh\n").expect("write fake gateway");
        let mut client = test_client_with_isolation(binary_path, "strict");
        client.agent_mcp_path = Some(gateway.clone());
        client.boundary_mail_hook_path = Some(gateway.clone());

        let mut config = launch_config_for_provider_test("test query");
        config.rsi_session_id = Some(uuid::Uuid::new_v4());
        config.rsi_session_token = Some("tok-secret-sentinel".into());
        let (mut process, _rx) = client
            .launch(
                &config,
                CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
            )
            .expect("launch fake claude");
        assert!(process.wait().await.expect("wait").success());
        let args = read_nul_args(&args_path);

        let pos = args
            .iter()
            .position(|arg| arg == "--mcp-config")
            .unwrap_or_else(|| panic!("missing --mcp-config: {args:?}"));
        let payload: serde_json::Value =
            serde_json::from_str(&args[pos + 1]).expect("mcp config is JSON");
        let server = &payload["mcpServers"][AGENT_MCP_SERVER_NAME];
        assert_eq!(server["type"], "stdio");
        assert_eq!(server["command"], gateway.to_str().expect("utf8 path"));
        assert!(args.iter().any(|arg| arg == "--strict-mcp-config"));
        assert!(
            args.iter().all(|arg| !arg.contains("tok-secret-sentinel")),
            "token must stay transport-only: {args:?}"
        );
        assert_prompt_is_final_verbatim(&args, "test query");

        // Without a token the gateway could authorize nothing: the argv keeps
        // its historical shape.
        let untokened_dir = tmp.path().join("untokened");
        fs::create_dir(&untokened_dir).expect("create untokened dir");
        let (untokened_binary, untokened_args) = install_fake_claude(&untokened_dir);
        let mut client = test_client(untokened_binary);
        client.agent_mcp_path = Some(gateway);
        let config = launch_config_for_provider_test("test query");
        let (mut process, _rx) = client
            .launch(
                &config,
                CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
            )
            .expect("launch fake claude");
        assert!(process.wait().await.expect("wait").success());
        assert_eq!(
            read_nul_args(&untokened_args).first().map(String::as_str),
            Some("-p")
        );
        assert_eq!(
            read_nul_args(&untokened_args).len(),
            9,
            "untokened argv must be the historical eight arguments plus the #1549 tool denial"
        );
    }

    /// The setting is validated on write, and the default is `off`.
    #[test]
    fn config_isolation_policy_parses_and_defaults_to_off() {
        assert_eq!(
            ClaudeConfigIsolation::parse("off"),
            Some(ClaudeConfigIsolation::Off)
        );
        assert_eq!(
            ClaudeConfigIsolation::parse("settings"),
            Some(ClaudeConfigIsolation::Settings)
        );
        assert_eq!(
            ClaudeConfigIsolation::parse("strict"),
            Some(ClaudeConfigIsolation::Strict)
        );
        // Tolerant of the underscore spelling, like `CodexSandboxMode`.
        assert_eq!(
            ClaudeConfigIsolation::parse("  STRICT  "),
            Some(ClaudeConfigIsolation::Strict)
        );
        assert_eq!(ClaudeConfigIsolation::parse("bare"), None);
        assert_eq!(ClaudeConfigIsolation::parse(""), None);

        assert_eq!(Config::default().claude_config_isolation, "off");
        assert!(ClaudeConfigIsolation::Off.cli_flags().is_empty());
    }

    /// F-155 companion: same rewrite for the `--resume` argv test.
    #[cfg(unix)]
    #[tokio::test]
    async fn launch_with_resume_passes_session_id() {
        let tmp = TempDir::new().expect("tempdir");
        let (binary_path, args_path) = install_fake_claude(tmp.path());
        let client = test_client(binary_path);

        let mut config = launch_config_for_provider_test("follow up");
        config.resume_session_id = Some("abc-123-session".to_string());

        let (mut process, _rx) = client
            .launch(
                &config,
                CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
            )
            .expect("launch fake claude");
        let status = process.wait().await.expect("wait fake claude");
        assert!(status.success(), "fake claude failed: {status}");

        let args = read_nul_args(&args_path);
        assert!(args.contains(&"--resume=abc-123-session".to_string()));
        assert_prompt_is_final_verbatim(&args, "follow up");
    }

    /// #1038: a model the CLI does not recognize under its bare id is launched
    /// with the `[1m]` variant tag so the session really has a 1M window.
    #[cfg(unix)]
    #[tokio::test]
    async fn launch_tags_unrecognized_one_million_model_with_variant() {
        let tmp = TempDir::new().expect("tempdir");
        let (binary_path, args_path) = install_fake_claude(tmp.path());
        let client = test_client(binary_path);

        let mut config = launch_config_for_provider_test("window probe");
        config.model = Some("claude-sonnet-5-5".to_string());

        let (mut process, _rx) = client
            .launch(
                &config,
                CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
            )
            .expect("launch fake claude");
        let status = process.wait().await.expect("wait fake claude");
        assert!(status.success(), "fake claude failed: {status}");

        let args = read_nul_args(&args_path);
        assert!(args.contains(&"--model=claude-sonnet-5-5[1m]".to_string()));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn managed_turn_detach_toggle_keeps_direct_pipe_argv_and_events() {
        let dir = TempDir::new().unwrap();
        let (binary, args) = install_fake_claude(dir.path());
        let mut client = test_client(binary);
        let runtime = RuntimeConfig::from_config(&Config::default());
        runtime
            .update_field("turn_detach_enabled", &serde_json::json!(false))
            .unwrap();
        client.runtime_config = Some(runtime);
        let mut config = launch_config_for_provider_test("literal prompt");
        config.rsi_session_id = Some(uuid::Uuid::new_v4());
        let (mut process, mut rx) = client
            .launch(
                &config,
                CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
            )
            .unwrap();
        assert!(process.detached.is_none());
        assert_eq!(rx.recv().await.unwrap().event_type, "result");
        assert!(process.wait().await.unwrap().success());
        let expected = read_nul_args(&args);
        client.runtime_config = None;
        let (mut process, mut rx) = client
            .launch(
                &config,
                CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
            )
            .unwrap();
        assert_eq!(rx.recv().await.unwrap().event_type, "result");
        assert!(process.wait().await.unwrap().success());
        assert_eq!(read_nul_args(&args), expected);
    }

    /// #7558: the CLI's notice that it ignored an untrusted sandbox's project
    /// allow rules states the result every launch intends, so the launch
    /// reports no diagnostic for it; a real stderr line beside it is reported
    /// alone.
    #[cfg(unix)]
    #[tokio::test]
    async fn untrusted_sandbox_allow_notice_is_not_a_provider_diagnostic() {
        let dir = TempDir::new().unwrap();
        let binary = dir.path().join("claude");
        fs::write(
            &binary,
            format!(
                "#!/usr/bin/env bash\n\
                 if [ -e \"$(dirname \"$0\")/diagnose\" ]; then echo 'real diagnostic' >&2; fi\n\
                 echo '{}' >&2\n\
                 printf '{{\"type\":\"result\",\"subtype\":\"turn_completed\"}}\\n'\n",
                stderr_notice::tests::OBSERVED
            ),
        )
        .unwrap();
        let mut perms = fs::metadata(&binary).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&binary, perms).unwrap();
        let client = test_client(binary);
        let config = launch_config_for_provider_test("literal prompt");
        let mut reported = Vec::new();
        for diagnose in [false, true] {
            if diagnose {
                fs::write(dir.path().join("diagnose"), "").unwrap();
            }
            let (mut process, mut rx) = client
                .launch(
                    &config,
                    CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
                )
                .unwrap();
            assert!(process.wait().await.unwrap().success());
            let mut events = Vec::new();
            while let Some(event) =
                tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
                    .await
                    .expect("the event stream closes after the CLI exits")
            {
                events.push((event.event_type, event.data["error"].clone()));
            }
            events.sort_by(|a, b| a.0.cmp(&b.0));
            reported.push(events);
        }
        let result = ("result".to_string(), serde_json::Value::Null);
        assert_eq!(reported[0], vec![result.clone()]);
        assert_eq!(
            reported[1],
            vec![
                (
                    "process_error".to_string(),
                    serde_json::json!("real diagnostic")
                ),
                result
            ]
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn managed_turn_missing_or_non_executable_shim_falls_back_to_direct_pipes() {
        #[derive(Clone, Default)]
        struct LogBuffer(Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for LogBuffer {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let dir = TempDir::new().unwrap();
        let (binary, args) = install_fake_claude(dir.path());
        let mut client = test_client(binary);
        let mut config = launch_config_for_provider_test("literal $HOME and `prompt`");
        config.rsi_session_id = Some(uuid::Uuid::new_v4());
        config.rsi_socket = Some(dir.path().join("daemon.sock"));
        let (mut direct, mut direct_rx) = client
            .launch(
                &config,
                CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
            )
            .unwrap();
        let expected_event = direct_rx.recv().await.unwrap();
        assert!(direct.wait().await.unwrap().success());
        let expected_args = read_nul_args(&args);

        let runtime = RuntimeConfig::from_config(&Config::default());
        runtime
            .update_field("turn_detach_enabled", &serde_json::json!(true))
            .unwrap();
        client.runtime_config = Some(runtime);
        let missing = dir.path().join("missing-shim");
        let non_executable = dir.path().join("non-executable-shim");
        fs::write(&non_executable, "#!/bin/sh\nexit 99\n").unwrap();
        fs::set_permissions(&non_executable, fs::Permissions::from_mode(0o644)).unwrap();

        for shim in [&missing, &non_executable] {
            let logs = LogBuffer::default();
            let writer = logs.clone();
            let subscriber = tracing_subscriber::fmt()
                .without_time()
                .with_ansi(false)
                .with_writer(move || writer.clone())
                .finish();
            let (mut process, mut rx) = rsid_core::test_tracing::with_default(subscriber, || {
                client.launch_inner(
                    &config,
                    CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
                    Some(shim),
                )
            })
            .unwrap();
            assert!(process.detached.is_none());
            let event = rx.recv().await.unwrap();
            assert_eq!(event.event_type, expected_event.event_type);
            assert_eq!(event.data, expected_event.data);
            assert!(process.wait().await.unwrap().success());
            assert_eq!(read_nul_args(&args), expected_args);
            let captured = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
            assert!(captured.contains("the turn shim is missing or not executable; falling back to direct Claude pipes"), "{captured}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn managed_turn_detach_launches_shim_with_literal_provider_argv_and_spools() {
        let dir = TempDir::new().unwrap();
        let (binary, args) = install_fake_claude(dir.path());
        let shim = dir.path().join("shim-fixture");
        install_native_claude_fixture(&shim, "shim");
        let mut client = test_client(binary);
        let runtime = RuntimeConfig::from_config(&Config::default());
        runtime
            .update_field("turn_detach_enabled", &serde_json::json!(true))
            .unwrap();
        client.runtime_config = Some(runtime);
        let mut config = launch_config_for_provider_test("literal $HOME and `prompt`");
        config.rsi_session_id = Some(uuid::Uuid::new_v4());
        config.rsi_socket = Some(dir.path().join("daemon.sock"));
        let (mut process, mut rx) = client
            .launch_inner(
                &config,
                CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
                Some(&shim),
            )
            .unwrap();
        let turn = process.detached.clone().unwrap();
        let boot = uuid::Uuid::new_v4();
        let row = turn
            .custody(config.rsi_session_id.unwrap(), boot)
            .await
            .unwrap();
        assert_eq!(
            row.spool_dir,
            dir.path().join("turns").join(uuid::Uuid::nil().to_string())
        );
        turn.start(Ok(boot));
        let event = tokio::time::timeout(std::time::Duration::from_secs(3), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(event.event_type, "result");
        let receipt = turn.next_receipt().unwrap();
        assert_eq!(receipt.expected_offset, 0);
        assert_eq!(
            receipt.next_offset,
            fs::metadata(row.spool_dir.join("stdout")).unwrap().len()
        );
        assert!(process.wait().await.unwrap().success());
        assert_eq!(
            read_nul_args(&args).last().map(String::as_str),
            Some(config.query.as_str())
        );
        assert!(rx.recv().await.is_none());
        assert!(turn.complete.load(std::sync::atomic::Ordering::Acquire));
    }

    /// V-006: a supported effort reaches the CLI verbatim.
    #[cfg(unix)]
    #[tokio::test]
    async fn launch_passes_supported_effort_to_cli() {
        let tmp = TempDir::new().expect("tempdir");
        let (binary_path, args_path) = install_fake_claude(tmp.path());
        let client = test_client(binary_path);

        let mut config = launch_config_for_provider_test("effort probe");
        config.effort = Some("xhigh".to_string());
        config.model = Some("claude-opus-5".to_string());
        config.max_turns = Some(7);

        let (mut process, _rx) = client
            .launch(
                &config,
                CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
            )
            .expect("launch fake claude");
        let status = process.wait().await.expect("wait fake claude");
        assert!(status.success(), "fake claude failed: {status}");

        let args = read_nul_args(&args_path);
        assert!(args.contains(&"--effort=xhigh".to_string()));
        assert!(args.contains(&"--model=claude-opus-5".to_string()));
        assert!(args.contains(&"--max-turns=7".to_string()));
    }

    /// #2755: every flag a full Claude launch passes is in
    /// [`CLAUDE_LAUNCH_FLAGS`] (so the contract canary asks the installed CLI
    /// about it), and `--bare` is never passed: RSI authenticates through the
    /// ambient OAuth login and keeps its hooks and CLAUDE.md, which `--bare`
    /// drops.
    /// hub #2765: golden argv. An empty override list leaves the launch argv
    /// exactly as it was; allowlisted Claude overrides are appended as
    /// `--flag=value`, in order, after every RSI flag and before `--`, and the
    /// launch notes what it applied for the session record.
    #[cfg(unix)]
    #[tokio::test]
    async fn operator_launch_overrides_render_golden_argv_and_empty_changes_nothing() {
        let tmp = TempDir::new().expect("tempdir");
        let (binary_path, args_path) = install_fake_claude(tmp.path());
        let client = test_client_with_isolation(binary_path, "off");
        let session_id = uuid::Uuid::new_v4();
        let mut config = launch_config_for_provider_test("q");
        config.rsi_session_id = Some(session_id);
        config.model = Some("claude-opus-5".into());
        config.effort = Some("high".into());
        async fn launch_args(
            client: &ClaudeClient,
            config: &LaunchConfig,
            args_path: &Path,
        ) -> Vec<String> {
            let (mut process, _rx) = client
                .launch(
                    config,
                    CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
                )
                .expect("launch fake claude");
            process.wait().await.expect("wait fake claude");
            read_nul_args(args_path)
        }

        let baseline = launch_args(&client, &config, &args_path).await;
        assert_eq!(
            crate::provider_launch_overrides::take_applied(session_id),
            None,
            "an empty list records nothing"
        );
        let runtime = client.runtime_config.as_deref().expect("runtime config");
        runtime
            .update_field(
                rsi_common::provider_launch_overrides::FIELD,
                &serde_json::json!({
                    "claude": ["--append-system-prompt=Be terse.", "--betas=b1,b2"],
                    "codex": ["model_verbosity=low"],
                }),
            )
            .expect("allowed overrides");
        let with = launch_args(&client, &config, &args_path).await;
        let separator = with.iter().position(|arg| arg == "--").expect("--");
        assert_eq!(
            with[separator - 2..separator],
            ["--append-system-prompt=Be terse.", "--betas=b1,b2"]
        );
        let mut without: Vec<String> = with.clone();
        without.drain(separator - 2..separator);
        assert_eq!(without, baseline, "only the overrides were added");
        let applied =
            crate::provider_launch_overrides::take_applied(session_id).expect("applied note");
        assert_eq!(
            applied.entries,
            vec!["--append-system-prompt=Be terse.", "--betas=b1,b2"]
        );

        runtime
            .update_field(
                rsi_common::provider_launch_overrides::FIELD,
                &serde_json::json!("clear"),
            )
            .expect("clear");
        assert_eq!(launch_args(&client, &config, &args_path).await, baseline);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn launch_flag_list_covers_every_flag_a_full_launch_passes_and_never_bare() {
        for policy in ["off", "settings", "strict"] {
            let tmp = TempDir::new().expect("tempdir");
            let (binary_path, args_path) = install_fake_claude(tmp.path());
            let mut client = test_client_with_isolation(binary_path, policy);
            let rsi_rpc = tmp.path().join("seed-rpc");
            std::fs::write(&rsi_rpc, b"").expect("fake seed-rpc");
            client.boundary_mail_hook_path = Some(rsi_rpc);
            let mcp = tmp.path().join("seed-agent-mcp");
            std::fs::write(&mcp, b"").expect("fake mcp");
            client.agent_mcp_path = Some(mcp);
            let mut config = launch_config_for_provider_test("q");
            config.rsi_session_token = Some("token-value".into());
            config.rsi_session_id = Some(uuid::Uuid::new_v4());
            config.model = Some("claude-opus-5".into());
            config.max_turns = Some(3);
            config.system_prompt = Some("system".into());
            config.resume_session_id = Some("resume-id".into());
            config.effort = Some("high".into());
            client
                .runtime_config
                .as_ref()
                .expect("runtime config")
                .update_field(
                    "claude_fallback_models",
                    &serde_json::json!("claude-sonnet-5-5"),
                )
                .expect("fallback chain");
            client
                .runtime_config
                .as_ref()
                .expect("runtime config")
                .update_field("claude_max_budget_usd", &serde_json::json!(5))
                .expect("budget cap");
            client
                .runtime_config
                .as_ref()
                .expect("runtime config")
                .update_field("claude_billing_mode", &serde_json::json!("metered_api"))
                .expect("metered fixture");
            let (mut process, _rx) = client
                .launch(
                    &config,
                    CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
                )
                .expect("launch fake claude");
            process.wait().await.expect("wait fake claude");
            let args = read_nul_args(&args_path);
            let flags: Vec<&str> = args
                .iter()
                .take_while(|arg| arg.as_str() != "--")
                .filter(|arg| arg.starts_with('-'))
                .map(|arg| arg.split('=').next().unwrap_or(arg))
                .collect();
            for flag in &flags {
                assert!(
                    CLAUDE_LAUNCH_FLAGS.contains(flag),
                    "{policy}: launch passes {flag}, which CLAUDE_LAUNCH_FLAGS does not list: {args:?}"
                );
            }
            for expected in [
                "--max-turns",
                "--mcp-config",
                "--settings",
                "--effort",
                "--fallback-model",
                "--max-budget-usd",
            ] {
                assert!(
                    flags.contains(&expected),
                    "{policy}: {expected} in {args:?}"
                );
            }
            assert!(!flags.contains(&"--bare"), "{policy}: {args:?}");
        }
        // The probe's own argv and the isolation flags are covered too.
        for flag in crate::claude::model_discovery::PROBE_ARGS
            .iter()
            .filter(|arg| arg.starts_with('-'))
        {
            assert!(CLAUDE_LAUNCH_FLAGS.contains(flag), "probe flag {flag}");
            assert_ne!(*flag, "--bare");
        }
        assert!(
            CLAUDE_LAUNCH_FLAGS.contains(
                &CLAUDE_DISALLOWED_TOOLS_ARG
                    .split('=')
                    .next()
                    .expect("flag name")
            )
        );
        for policy in [
            ClaudeConfigIsolation::Off,
            ClaudeConfigIsolation::Settings,
            ClaudeConfigIsolation::Strict,
        ] {
            for flag in policy.cli_flags().iter().filter(|f| f.starts_with('-')) {
                assert!(CLAUDE_LAUNCH_FLAGS.contains(flag), "isolation flag {flag}");
            }
        }
        assert!(!CLAUDE_LAUNCH_FLAGS.contains(&"--bare"));
    }

    /// #2759: the handoff turn of a `structured_handoff` node passes
    /// `--json-schema=<the handoff schema>` before the `--` separator, once;
    /// every other launch passes no such flag.
    #[cfg(unix)]
    #[tokio::test]
    async fn structured_handoff_turn_passes_json_schema_and_no_other_turn_does() {
        for structured in [false, true] {
            let tmp = TempDir::new().expect("tempdir");
            let (binary_path, args_path) = install_fake_claude(tmp.path());
            let client = test_client(binary_path);
            let mut config = launch_config_for_provider_test("repeat your handoff");
            config.resume_session_id = Some("resume-id".into());
            config.structured_handoff = structured;
            let (mut process, _rx) = client
                .launch(
                    &config,
                    CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
                )
                .expect("launch fake claude");
            process.wait().await.expect("wait fake claude");
            let args = read_nul_args(&args_path);
            let separator = args.iter().position(|arg| arg == "--").expect("separator");
            let schema_args: Vec<&String> = args[..separator]
                .iter()
                .filter(|arg| arg.starts_with("--json-schema"))
                .collect();
            if structured {
                assert_eq!(schema_args.len(), 1, "{args:?}");
                let schema: serde_json::Value =
                    serde_json::from_str(&schema_args[0]["--json-schema=".len()..])
                        .expect("schema argument is JSON");
                assert_eq!(
                    schema,
                    rsi_common::structured_handoff::structured_handoff_schema()
                );
                assert_eq!(args[separator + 1], "repeat your handoff");
            } else {
                assert!(schema_args.is_empty(), "{args:?}");
            }
        }
    }

    // #8871: the chain is operator-only; a metered launch always carries a cap.
    #[cfg(unix)]
    #[tokio::test]
    async fn launch_passes_configured_fallback_chain_and_always_a_metered_budget_cap() {
        async fn argv(model: &str, chain: &str, budget: serde_json::Value) -> Vec<String> {
            let tmp = TempDir::new().expect("tempdir");
            let (binary_path, args_path) = install_fake_claude(tmp.path());
            let client = test_client_with_isolation(binary_path, "off");
            let runtime = client.runtime_config.as_ref().expect("runtime config");
            runtime
                .update_field("claude_fallback_models", &serde_json::json!(chain))
                .expect("chain");
            runtime
                .update_field("claude_max_budget_usd", &budget)
                .expect("budget");
            runtime
                .update_field("claude_billing_mode", &serde_json::json!("metered_api"))
                .expect("metered fixture");
            let mut config = launch_config_for_provider_test("q");
            config.model = Some(model.to_string());
            let (mut process, _rx) = client
                .launch(
                    &config,
                    CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
                )
                .expect("launch fake claude");
            process.wait().await.expect("wait fake claude");
            read_nul_args(&args_path)
        }
        let flag = |args: &[String], prefix: &str| {
            args.iter().find(|arg| arg.starts_with(prefix)).cloned()
        };

        let off = argv("claude-opus-5", "", serde_json::json!(0)).await;
        assert_eq!(flag(&off, "--fallback-model"), None, "{off:?}");
        assert_eq!(
            flag(&off, "--max-budget-usd").as_deref(),
            Some("--max-budget-usd=50")
        );

        let on = argv(
            "claude-opus-5",
            "claude-sonnet-5-5, claude-haiku-4-5",
            serde_json::json!(2.5),
        )
        .await;
        assert_eq!(
            flag(&on, "--fallback-model").as_deref(),
            Some("--fallback-model=claude-sonnet-5-5,claude-haiku-4-5")
        );
        assert_eq!(
            flag(&on, "--max-budget-usd").as_deref(),
            Some("--max-budget-usd=2.5")
        );

        // The session's own model is not a fallback for itself.
        let own = argv(
            "claude-opus-5",
            "claude-opus-5[1m],claude-haiku-4-5",
            serde_json::json!(5),
        )
        .await;
        assert_eq!(
            flag(&own, "--fallback-model").as_deref(),
            Some("--fallback-model=claude-haiku-4-5")
        );
        assert_eq!(
            flag(&own, "--max-budget-usd").as_deref(),
            Some("--max-budget-usd=5")
        );

        // A Bedrock-routed model takes no chain.
        let bedrock = claude_fallback_chain_for(
            Some("us.anthropic.claude-opus-5-5-v1:0"),
            &["claude-haiku-4-5".to_string()],
        );
        assert!(bedrock.is_empty());
    }

    #[test]
    fn a_metered_launch_with_no_operator_setting_still_carries_a_dollar_cap() {
        use rsi_common::provider_login::ProviderLoginMethod;
        let runtime = crate::config::RuntimeConfig::from_config(&crate::config::Config::default());
        let cap = claude_billing_cap(&runtime, Some("claude-opus-5"), ProviderLoginMethod::ApiKey);
        assert!(cap.is_some_and(|usd| usd > 0.0), "metered cap: {cap:?}");
    }

    #[test]
    fn subscription_launches_use_plan_limits_and_metered_launches_keep_dollar_caps() {
        use rsi_common::provider_login::ProviderLoginMethod;
        let runtime = crate::config::RuntimeConfig::from_config(&crate::config::Config::default());
        runtime
            .update_field("claude_max_budget_usd", &serde_json::json!(5))
            .unwrap();
        assert_eq!(
            claude_billing_cap(
                &runtime,
                Some("claude-opus-5"),
                ProviderLoginMethod::ClaudeAi
            ),
            None
        );
        assert_eq!(
            claude_billing_cap(&runtime, Some("claude-opus-5"), ProviderLoginMethod::ApiKey),
            Some(5.0)
        );
        runtime
            .update_field("claude_billing_mode", &serde_json::json!("subscription"))
            .unwrap();
        assert_eq!(
            claude_billing_cap(
                &runtime,
                Some("us.anthropic.claude-opus-5-v1:0"),
                ProviderLoginMethod::ClaudeAi
            ),
            Some(5.0)
        );
        runtime
            .update_field("claude_billing_mode", &serde_json::json!("metered_api"))
            .unwrap();
        assert_eq!(
            claude_billing_cap(
                &runtime,
                Some("claude-opus-5"),
                ProviderLoginMethod::ClaudeAi
            ),
            Some(5.0)
        );
    }

    /// #2767 golden argv: `ambient` (the default) passes no `--plugin-dir`;
    /// `explicit` passes exactly one, naming the content-addressed `rsi-skills`
    /// plugin built from the repository's `.claude/skills`; two sandboxes with
    /// the same skills get the same plugin directory; a repository with no
    /// skills passes none.
    #[cfg(unix)]
    #[tokio::test]
    async fn launch_passes_the_skill_plugin_only_with_explicit_delivery() {
        async fn argv(mode: &str, working_dir: &Path) -> Vec<String> {
            let tmp = TempDir::new().expect("tempdir");
            let (binary_path, args_path) = install_fake_claude(tmp.path());
            let client = test_client_with_isolation(binary_path, "off");
            client
                .runtime_config
                .as_ref()
                .expect("runtime config")
                .update_field("provider_skill_delivery", &serde_json::json!(mode))
                .expect("mode");
            let mut config = launch_config_for_provider_test("q");
            config.working_dir = Some(working_dir.to_path_buf());
            let (mut process, _rx) = client
                .launch(
                    &config,
                    CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
                )
                .expect("launch fake claude");
            process.wait().await.expect("wait fake claude");
            read_nul_args_keeping_empty(&args_path)
        }
        let plugin_dirs = |args: &[String]| -> Vec<String> {
            args.windows(2)
                .filter(|pair| pair[0] == "--plugin-dir")
                .map(|pair| pair[1].clone())
                .collect()
        };
        let one = rsid_ops::skill_delivery::test_seam::repo_with_skills(
            rsi_common::provider_skill_delivery::CLAUDE_SKILLS_DIR,
            &["alpha", "beta"],
        );
        let two = rsid_ops::skill_delivery::test_seam::repo_with_skills(
            rsi_common::provider_skill_delivery::CLAUDE_SKILLS_DIR,
            &["beta", "alpha"],
        );

        let ambient = argv("ambient", one.path()).await;
        assert!(plugin_dirs(&ambient).is_empty(), "{ambient:?}");

        let explicit = argv("explicit", one.path()).await;
        let delivered = plugin_dirs(&explicit);
        assert_eq!(delivered.len(), 1, "{explicit:?}");
        let plugin = Path::new(&delivered[0]);
        assert!(plugin.starts_with(rsid_ops::skill_delivery::plugin_store_dir()));
        assert!(plugin.join(".claude-plugin/plugin.json").is_file());
        assert!(plugin.join("skills/alpha/SKILL.md").is_file());
        // #2923: explicit delivery also suppresses every ambient source with an
        // empty `--setting-sources`; the plugin flag and that pair are the only
        // differences from the ambient argv, and the ambient argv has neither.
        let has_suppress = |args: &[String]| {
            args.windows(2)
                .any(|pair| pair[0] == "--setting-sources" && pair[1].is_empty())
        };
        assert!(!has_suppress(&ambient), "{ambient:?}");
        assert!(has_suppress(&explicit), "{explicit:?}");
        let mut without = Vec::new();
        let mut index = 0;
        while index < explicit.len() {
            let pair_is_ours = explicit[index] == "--plugin-dir"
                || (explicit[index] == "--setting-sources"
                    && explicit.get(index + 1).is_some_and(String::is_empty));
            if pair_is_ours {
                index += 2;
            } else {
                without.push(explicit[index].clone());
                index += 1;
            }
        }
        assert_eq!(without, ambient);

        // The same skills in another sandbox: the same delivered plugin.
        assert_eq!(plugin_dirs(&argv("explicit", two.path()).await), delivered);

        let bare = rsid_ops::skill_delivery::test_seam::repo_with_skills(
            rsi_common::provider_skill_delivery::CLAUDE_SKILLS_DIR,
            &[],
        );
        let bare_argv = argv("explicit", bare.path()).await;
        assert!(plugin_dirs(&bare_argv).is_empty());
        // Nothing to deliver still means no ambient skills.
        assert!(has_suppress(&bare_argv), "{bare_argv:?}");
    }

    /// V-006: `ultra` is in RSI's vocabulary but not the CLI's. The CLI would
    /// warn and silently run at the DEFAULT effort while RSI kept recording
    /// `ultra`, so the launch is rejected instead — the same treatment the
    /// Codex path already gives an unsupported effort.
    #[cfg(unix)]
    #[tokio::test]
    async fn launch_rejects_effort_the_cli_would_silently_downgrade() {
        let tmp = TempDir::new().expect("tempdir");
        let (binary_path, args_path) = install_fake_claude(tmp.path());
        let client = test_client(binary_path);

        let mut config = launch_config_for_provider_test("ultra probe");
        config.effort = Some("ultra".to_string());

        let Err(error) = client.launch(
            &config,
            CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
        ) else {
            panic!("unsupported effort must not launch");
        };
        assert!(
            matches!(error, DaemonError::InvalidParam(ref message) if message.contains("ultra")
                && message.contains("xhigh")),
            "expected an InvalidParam naming the rejected value and the valid set, got: {error}"
        );
        assert!(
            !args_path.exists(),
            "no provider process may be spawned for a rejected effort"
        );
    }

    /// Seed the ladder index for `binary_path` from a stub `initialize`
    /// reply listing `models`, through the real probe cache.
    #[cfg(unix)]
    async fn seed_stub_ladders(binary_path: &Path, models: serde_json::Value) {
        let stdout = serde_json::json!({
            "type": "control_response",
            "response": {"subtype": "success", "request_id": model_discovery::PROBE_REQUEST_ID,
                         "response": {"models": models}}
        })
        .to_string();
        let catalog =
            model_discovery::parse_initialize_models(stdout.as_bytes()).expect("stub parses");
        let seeded = model_discovery::cached_or_probe(binary_path, || async { Ok(catalog) }).await;
        assert!(!seeded.efforts.is_empty(), "stub ladders are cached");
    }

    /// Launch `model` at `effort` against the fake CLI; the argv on success.
    #[cfg(unix)]
    async fn launch_with_effort(
        client: &ClaudeClient,
        args_path: &Path,
        model: Option<&str>,
        effort: &str,
    ) -> Result<Vec<String>> {
        let _ = std::fs::remove_file(args_path);
        let mut config = launch_config_for_provider_test("ladder probe");
        config.model = model.map(str::to_string);
        config.effort = Some(effort.to_string());
        let (mut process, _rx) = client.launch(
            &config,
            CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
        )?;
        let status = process.wait().await.expect("wait fake claude");
        assert!(status.success(), "fake claude failed: {status}");
        Ok(read_nul_args(args_path))
    }

    /// #4509: the effort RSI pins on a manager launch that names none reaches
    /// the CLI as `--effort`, fresh and resumed, so no CLI default or
    /// operator setting can raise it. #4512: a versioned model whose live
    /// ladder lists `ultracode` passes this launch validation, the same
    /// ladder manager admission now reads.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_effort_pinned_under_a_ceiling_reaches_the_cli_fresh_and_resumed() {
        let tmp = TempDir::new().expect("tempdir");
        let (binary_path, args_path) = install_fake_claude(tmp.path());
        seed_stub_ladders(
            &binary_path,
            serde_json::json!([
                {"value":"opus","resolvedModel":"claude-opus-5-5","displayName":"Opus 5.5",
                 "supportedEffortLevels":["low","medium","high","xhigh","max","ultracode"]}
            ]),
        )
        .await;
        let client = test_client(binary_path);
        let pinned = rsi_common::harness_manager_v2::ManagerLaunchChoiceV2 {
            provider: rsi_common::types::SessionProvider::Claude,
            model: "claude-opus-5-5".into(),
            effort: None,
        }
        .pinned_under(Some("high"));
        assert_eq!(pinned.effort.as_deref(), Some("high"));
        for resume in [None, Some(uuid::Uuid::new_v4().to_string())] {
            let _ = std::fs::remove_file(&args_path);
            let mut config = launch_config_for_provider_test("pinned effort");
            config.model = Some(pinned.model.clone());
            config.effort.clone_from(&pinned.effort);
            config.resume_session_id.clone_from(&resume);
            let (mut process, _rx) = client
                .launch(
                    &config,
                    CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
                )
                .expect("launch fake claude");
            assert!(process.wait().await.expect("wait fake claude").success());
            let args = read_nul_args(&args_path);
            assert!(
                args.contains(&"--effort=high".to_string()),
                "resume={resume:?}: {args:?}"
            );
        }
        let args = launch_with_effort(&client, &args_path, Some("claude-opus-5-5"), "ultracode")
            .await
            .expect("the live ladder lists ultracode for the versioned model");
        assert!(args.contains(&"--effort=ultracode".to_string()), "{args:?}");
    }

    /// #2768: a model whose live ladder stops at `xhigh` refuses `max` (which
    /// the compiled list would pass) and still passes the levels it lists; a
    /// model whose ladder includes `max` passes it.
    #[cfg(unix)]
    #[tokio::test]
    async fn live_ladder_decides_max_per_model() {
        let tmp = TempDir::new().expect("tempdir");
        let (binary_path, args_path) = install_fake_claude(tmp.path());
        seed_stub_ladders(
            &binary_path,
            serde_json::json!([
                {"value":"sonnet","resolvedModel":"claude-sonnet-9","displayName":"Sonnet 9",
                 "supportedEffortLevels":["low","medium","high","xhigh"]},
                {"value":"opus","resolvedModel":"claude-opus-9","displayName":"Opus 9",
                 "supportedEffortLevels":["low","medium","high","xhigh","max"]}
            ]),
        )
        .await;
        let client = test_client(binary_path);

        let refused = launch_with_effort(&client, &args_path, Some("claude-sonnet-9"), "max")
            .await
            .expect_err("max is not on this model's ladder");
        assert!(
            matches!(refused, DaemonError::InvalidParam(ref message)
                if message.contains("'max'") && message.contains("low, medium, high, xhigh")),
            "expected the model's own ladder in the refusal, got: {refused}"
        );
        let args = launch_with_effort(&client, &args_path, Some("claude-sonnet-9"), "xhigh")
            .await
            .expect("xhigh is on the ladder");
        assert!(args.contains(&"--effort=xhigh".to_string()), "{args:?}");
        let args = launch_with_effort(&client, &args_path, Some("claude-opus-9[1m]"), "max")
            .await
            .expect("max is on opus's ladder");
        assert!(args.contains(&"--effort=max".to_string()), "{args:?}");
        let args = launch_with_effort(&client, &args_path, Some("opus"), "max")
            .await
            .expect("the alias finds the ladder of the model it resolves to");
        assert!(args.contains(&"--effort=max".to_string()), "{args:?}");
    }

    /// #2768: `ultracode` reaches the CLI only for a model whose live ladder
    /// lists it, including the default model when no model is named.
    #[cfg(unix)]
    #[tokio::test]
    async fn ultracode_is_accepted_only_when_the_cli_reports_it() {
        let tmp = TempDir::new().expect("tempdir");
        let (binary_path, args_path) = install_fake_claude(tmp.path());
        seed_stub_ladders(
            &binary_path,
            serde_json::json!([
                {"value":"default","resolvedModel":"claude-opus-9","displayName":"Default (recommended)",
                 "supportedEffortLevels":["low","medium","high","xhigh","max","ultracode"]},
                {"value":"sonnet","resolvedModel":"claude-sonnet-9","displayName":"Sonnet 9",
                 "supportedEffortLevels":["low","medium","high","xhigh","max"]}
            ]),
        )
        .await;
        let client = test_client(binary_path);

        let args = launch_with_effort(&client, &args_path, Some("claude-opus-9"), "ultracode")
            .await
            .expect("the CLI reports ultracode for opus");
        assert!(args.contains(&"--effort=ultracode".to_string()), "{args:?}");
        let args = launch_with_effort(&client, &args_path, None, "ultracode")
            .await
            .expect("the default model's ladder lists ultracode");
        assert!(args.contains(&"--effort=ultracode".to_string()), "{args:?}");

        let refused = launch_with_effort(&client, &args_path, Some("claude-sonnet-9"), "ultracode")
            .await
            .expect_err("sonnet's ladder does not list ultracode");
        assert!(
            matches!(refused, DaemonError::InvalidParam(ref message)
                if message.contains("'ultracode'") && message.contains("xhigh, max")),
            "got: {refused}"
        );
    }

    /// #2768: after a restart no probe has run, so the launch path reads the
    /// ladders once before an `ultracode` launch and the CLI's report decides.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_unprobed_binary_is_probed_once_before_an_ultracode_launch() {
        let tmp = TempDir::new().expect("tempdir");
        let binary_path = tmp.path().join("claude");
        let args_path = tmp.path().join("claude_args.bin");
        let reply = serde_json::json!({
            "type": "control_response",
            "response": {"subtype": "success", "request_id": model_discovery::PROBE_REQUEST_ID,
                         "response": {"models": [
                {"value":"default","resolvedModel":"claude-opus-9","displayName":"Default",
                 "supportedEffortLevels":["low","high","ultracode"]}
            ]}}
        });
        fs::write(
            &binary_path,
            format!(
                r#"#!/usr/bin/env bash
d="$(dirname "$0")"
case " $* " in
  *" --disable-slash-commands "*) echo probe >> "$d/probes"; cat > /dev/null; printf '%s\n' '{reply}'; exit 0 ;;
esac
: > "$d/claude_args.bin"
for arg in "$@"; do printf '%s\0' "$arg" >> "$d/claude_args.bin"; done
printf '{{"type":"result","subtype":"turn_completed","usage":{{"input_tokens":0,"output_tokens":0}}}}\n'
"#
            ),
        )
        .expect("write fake claude");
        fs::set_permissions(&binary_path, fs::Permissions::from_mode(0o755)).unwrap();
        let client = test_client(binary_path.clone());
        let probes = || {
            fs::read_to_string(tmp.path().join("probes"))
                .map(|text| text.lines().count())
                .unwrap_or(0)
        };

        client.ensure_effort_ladders_for(Some("high")).await;
        assert_eq!(probes(), 0, "a compiled-list effort needs no probe");
        client.ensure_effort_ladders_for(Some("ultracode")).await;
        assert_eq!(probes(), 1);
        client.ensure_effort_ladders_for(Some("ultracode")).await;
        assert_eq!(probes(), 1, "a probed binary is not probed again");

        let args = launch_with_effort(&client, &args_path, None, "ultracode")
            .await
            .expect("the default model reports ultracode");
        assert!(args.contains(&"--effort=ultracode".to_string()), "{args:?}");
    }

    /// #2768: a model no probe described falls back to the compiled
    /// `low..max` list, which passes `max` and refuses `ultracode`.
    #[cfg(unix)]
    #[tokio::test]
    async fn unknown_model_falls_back_to_the_compiled_effort_list() {
        let tmp = TempDir::new().expect("tempdir");
        let (binary_path, args_path) = install_fake_claude(tmp.path());
        seed_stub_ladders(
            &binary_path,
            serde_json::json!([
                {"value":"opus","resolvedModel":"claude-opus-9","displayName":"Opus 9",
                 "supportedEffortLevels":["low","ultracode"]}
            ]),
        )
        .await;
        let client = test_client(binary_path);

        let args = launch_with_effort(&client, &args_path, Some("claude-fable-9"), "max")
            .await
            .expect("the compiled list passes max for an undescribed model");
        assert!(args.contains(&"--effort=max".to_string()), "{args:?}");
        let refused = launch_with_effort(&client, &args_path, Some("claude-fable-9"), "ultracode")
            .await
            .expect_err("ultracode is not reported for this model");
        assert!(
            matches!(refused, DaemonError::InvalidParam(ref message)
                if message.contains("'ultracode'") && message.contains("low, medium, high, xhigh, max")),
            "got: {refused}"
        );
    }

    #[test]
    fn claude_effort_level_accepts_exactly_the_cli_vocabulary() {
        for accepted in ["low", "medium", "high", "xhigh", "max"] {
            assert_eq!(
                claude_effort_level(Some(accepted)),
                Some(accepted),
                "{accepted} is accepted by the CLI"
            );
        }
        for rejected in ["ultra", "Max", "highest", "", " high"] {
            assert_eq!(
                claude_effort_level(Some(rejected)),
                None,
                "{rejected:?} is not a CLI effort value"
            );
        }
        assert_eq!(claude_effort_level(None), None);
    }
}

#[cfg(test)]
mod model_discovery_tests {
    use super::*;

    /// When the CLI cannot be probed, the daemon-side picker list is exactly
    /// the canonical catalog — same models, same display names, same order.
    ///
    /// Half of the divergence guard for V-002/F-124/F-158: the daemon's
    /// fallback and the TUI's `CLAUDE_MODELS` both project from
    /// `rsi_common::claude_catalog`; this test pins the daemon side and
    /// `crates/rsi/src/app/mod.rs::tui_claude_models_are_the_canonical_catalog`
    /// pins the client side. The binary path does not exist, so the probe
    /// fails and the fallback path is what is exercised.
    #[tokio::test]
    async fn discover_models_returns_the_canonical_catalog() {
        let client = ClaudeClient {
            binary_path: PathBuf::from("/nonexistent/claude"),
            runtime_config: None,
            agent_mcp_path: None,
            boundary_mail_hook_path: None,
        };
        let discovered = client
            .discover_models()
            .await
            .expect("a failed probe falls back instead of erroring")
            .models;

        let expected: Vec<(String, String)> = rsi_common::claude_catalog::CLAUDE_MODEL_MENU
            .iter()
            .map(|(id, name)| (id.to_string(), name.to_string()))
            .collect();
        assert_eq!(discovered, expected);
    }

    /// Live probe against the installed CLI. Ignored by default: it needs a
    /// logged-in `claude` on PATH. Run with
    /// `cargo test -p rsid --lib live_claude_cli_probe -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore = "needs a logged-in claude CLI on PATH"]
    async fn live_claude_cli_probe_lists_resolved_claude_ids() {
        let client = ClaudeClient::for_discovery().expect("claude on PATH");
        let models = client
            .probe_cli_model_catalog()
            .await
            .expect("live initialize probe succeeds");
        println!("{models:#?}");
        assert!(!models.models.is_empty());
        assert!(
            models
                .models
                .iter()
                .all(|(id, _)| id.starts_with("claude-"))
        );
    }
}
#[cfg(test)]
#[path = "claude_part7_tests.rs"]
mod part7_tests;

#[cfg(test)]
mod seed_instruction_tests {
    use super::*;
    use rsid_ops::seed_instructions::{
        GROWN_DIR_NAME, SeedInstructionEditRequest, SeedInstructionScope, SeedInstructionSlot,
        apply_slot_edit, load_effective_instructions,
    };

    #[test]
    fn claude_tokenless_seed_launch_delivers_grown_instructions_and_keeps_empty_unchanged_9599() {
        let seed_home = tempfile::tempdir().unwrap();
        let project_id = uuid::Uuid::new_v4();
        let mut cfg = LaunchConfig {
            rsi_session_id: Some(uuid::Uuid::new_v4()),
            rsi_socket: Some(seed_home.path().join(rsi_common::identity::SOCKET_FILENAME)),
            project_id: Some(project_id),
            inject_harness_preamble: false,
            ..LaunchConfig::for_query("hello")
        };

        // #9599: absent grown/instructions keeps system prompt byte-for-byte unchanged.
        assert_eq!(
            claude_launch_system_prompt_checked(&cfg, false).unwrap(),
            None
        );
        cfg.system_prompt = Some("explicit system".into());
        assert_eq!(
            claude_launch_system_prompt_checked(&cfg, false)
                .unwrap()
                .as_deref(),
            Some("explicit system")
        );

        // #9599: populate personal + project slots.
        apply_slot_edit(
            seed_home.path(),
            &SeedInstructionEditRequest {
                scope: SeedInstructionScope::Personal,
                slot: SeedInstructionSlot::BaseRules,
                content: "Keep edits minimal.\n".into(),
                reason: "seed personal".into(),
                motivation: Some("issue:#9599".into()),
            },
            &[],
        )
        .unwrap();
        apply_slot_edit(
            seed_home.path(),
            &SeedInstructionEditRequest {
                scope: SeedInstructionScope::Project { project_id },
                slot: SeedInstructionSlot::Verifiers,
                content: "Run cargo test.\n".into(),
                reason: "seed project".into(),
                motivation: Some("issue:#9599".into()),
            },
            &[],
        )
        .unwrap();
        let expected = load_effective_instructions(seed_home.path(), Some(project_id))
            .unwrap()
            .expect("effective instructions");

        cfg.system_prompt = None;
        let rendered = claude_launch_system_prompt_checked(&cfg, false)
            .unwrap()
            .expect("grown system prompt");
        assert_eq!(rendered, expected.rendered);
        assert!(rendered.contains(&expected.digest));
        for forbidden in [
            "AGENT_CONTROL_FRAME",
            "AgentGetAuthorityCatalog",
            "RSI orchestration backend policy",
            "/spawn_child",
        ] {
            assert!(!rendered.contains(forbidden), "{forbidden} in {rendered}");
        }

        cfg.system_prompt = Some("explicit system".into());
        assert_eq!(
            claude_launch_system_prompt_checked(&cfg, false)
                .unwrap()
                .as_deref(),
            Some(format!("{}\n\nexplicit system", expected.rendered).as_str())
        );

        // #9599: tokened launch does not load tokenless Seed grown instructions.
        cfg.rsi_session_token = Some("tok-1".into());
        assert_eq!(
            claude_launch_system_prompt_checked(&cfg, false)
                .unwrap()
                .as_deref(),
            Some("explicit system")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn claude_launch_refuses_symlinked_grown_instructions_fail_closed_9599() {
        let dir = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(target.path(), dir.path().join(GROWN_DIR_NAME)).unwrap();
        let client = ClaudeClient {
            binary_path: dir.path().join("nonexistent-claude"),
            runtime_config: None,
            agent_mcp_path: None,
            boundary_mail_hook_path: None,
        };
        let cfg = LaunchConfig {
            rsi_session_id: Some(uuid::Uuid::new_v4()),
            rsi_socket: Some(dir.path().join(rsi_common::identity::SOCKET_FILENAME)),
            inject_harness_preamble: false,
            ..LaunchConfig::for_query("hello")
        };
        let err = client
            .launch(
                &cfg,
                CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
            )
            .err()
            .expect("symlinked grown dir must fail closed")
            .to_string();
        assert!(
            err.contains(rsid_ops::seed_instructions::CODE_SYMLINK_REFUSED),
            "{err}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn claude_launch_passes_grown_instructions_via_system_prompt_flag_and_omits_when_empty_9599()
     {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let seed_home = tempfile::tempdir().unwrap();
        let script = dir.path().join("claude-seed-9599");
        std::fs::write(
            &script,
            "#!/bin/sh\n\
             printf '%s\\n' \"$@\" > \"$(dirname \"$0\")/argv.txt\"\n\
             echo '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"cl-9599\",\"claude_code_version\":\"0.0.0\"}'\n\
             echo '{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"ok\"}]}}'\n\
             echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"session_id\":\"cl-9599\"}'\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let client = ClaudeClient {
            binary_path: script,
            runtime_config: None,
            agent_mcp_path: None,
            boundary_mail_hook_path: None,
        };
        let cfg = LaunchConfig {
            working_dir: Some(dir.path().to_path_buf()),
            rsi_session_id: Some(uuid::Uuid::new_v4()),
            rsi_socket: Some(seed_home.path().join(rsi_common::identity::SOCKET_FILENAME)),
            inject_harness_preamble: false,
            ..LaunchConfig::for_query("hello claude")
        };

        // #9599: absent grown instructions -> no --system-prompt flag.
        let (mut p1, mut rx1) = client
            .launch(
                &cfg,
                CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
            )
            .unwrap();
        while rx1.recv().await.is_some() {}
        assert!(p1.wait().await.unwrap().success());
        let argv1 = std::fs::read_to_string(dir.path().join("argv.txt")).unwrap();
        assert!(!argv1.contains("--system-prompt="), "{argv1}");

        // #9599: populated grown instructions -> exact deterministic --system-prompt=<rendered>.
        let receipt = apply_slot_edit(
            seed_home.path(),
            &SeedInstructionEditRequest {
                scope: SeedInstructionScope::Personal,
                slot: SeedInstructionSlot::BaseRules,
                content: "Keep responses concise.\n".into(),
                reason: "seed".into(),
                motivation: None,
            },
            &[],
        )
        .unwrap();
        let expected = load_effective_instructions(seed_home.path(), None)
            .unwrap()
            .expect("effective");
        let (mut p2, mut rx2) = client
            .launch(
                &cfg,
                CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
            )
            .unwrap();
        while rx2.recv().await.is_some() {}
        assert!(p2.wait().await.unwrap().success());
        let argv2 = std::fs::read_to_string(dir.path().join("argv.txt")).unwrap();
        assert!(
            argv2.contains(&format!("--system-prompt={}", expected.rendered)),
            "{argv2}"
        );

        // #9599: unlogged off-ledger edit fails closed before spawning Claude.
        std::fs::write(&receipt.slot_path, "unlogged tamper\n").unwrap();
        let tamper_err = client
            .launch(
                &cfg,
                CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
            )
            .err()
            .expect("unlogged edit must fail closed")
            .to_string();
        assert!(
            tamper_err.contains(rsid_ops::seed_instructions::CODE_LEDGER_INTEGRITY_MISMATCH),
            "{tamper_err}"
        );
    }

    // #9635: Verify Claude `seed_agent_tools: true` registers `seed-agent` MCP with `--seed`,
    // #9635: uses `mcp__seed-agent` in read-only `--allowedTools`, and skips `rsi_hook_ask` and mail hook.
    #[cfg(unix)]
    #[tokio::test]
    async fn claude_seed_agent_tools_wires_seed_mcp_and_skips_hook_ask_and_mail_hook_9635() {
        let tmp = tempfile::tempdir().unwrap();
        let (binary_path, args_path) = super::tests::install_fake_claude(tmp.path());
        let gateway = tmp.path().join(rsi_common::identity::HELPER_AGENT_MCP);
        std::fs::write(&gateway, "#!/bin/sh\n").unwrap();
        let mut client = ClaudeClient::with_binary_path_for_test(binary_path);
        client.agent_mcp_path = Some(gateway.clone());
        client.boundary_mail_hook_path = None;

        let mut cfg = LaunchConfig {
            provider: Some(rsi_common::types::SessionProvider::Claude),
            rsi_session_id: Some(uuid::Uuid::new_v4()),
            rsi_session_token: Some(
                "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into(),
            ),
            inject_harness_preamble: false,
            seed_agent_tools: true,
            tool_policy: Some(rsi_common::harness_tool_policy::HarnessToolPolicy {
                cli_access: Some(rsi_common::harness_tool_policy::CliAccessMode::ReadOnly),
                ..Default::default()
            }),
            ..LaunchConfig::for_query("seed claude query")
        };

        let (mut proc, mut rx) = client
            .launch(
                &cfg,
                CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
            )
            .unwrap();
        while rx.recv().await.is_some() {}
        assert!(proc.wait().await.unwrap().success());
        let args = super::tests::read_nul_args(&args_path);

        let pos = args
            .iter()
            .position(|a| a == "--mcp-config")
            .unwrap_or_else(|| panic!("missing --mcp-config: {args:?}"));
        let payload: serde_json::Value = serde_json::from_str(&args[pos + 1]).unwrap();
        let server = &payload["mcpServers"][rsi_common::identity::MCP_SERVER_NAME];
        assert_eq!(server["type"], "stdio");
        assert_eq!(server["command"], gateway.to_str().unwrap());
        assert_eq!(server["args"], serde_json::json!(["--seed"]));
        assert!(payload["mcpServers"].get(AGENT_MCP_SERVER_NAME).is_none());
        assert!(
            args.iter()
                .any(|a| a == "--allowedTools=Read,Grep,Glob,mcp__seed-agent"),
            "{args:?}"
        );
        assert!(
            args.iter()
                .all(|a| a != "--settings" && a != rsi_common::hook_ask::PERMISSION_PROMPT_FLAG),
            "{args:?}"
        );

        // #9635: Tokenless launch registers no MCP server even when `seed_agent_tools` is true.
        cfg.rsi_session_token = None;
        let (mut proc2, mut rx2) = client
            .launch(
                &cfg,
                CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
            )
            .unwrap();
        while rx2.recv().await.is_some() {}
        assert!(proc2.wait().await.unwrap().success());
        let args2 = super::tests::read_nul_args(&args_path);
        assert!(args2.iter().all(|a| a != "--mcp-config"), "{args2:?}");
    }

    // #9635: Verify `serde_json::Error` messages quoting a live bearer are redacted in `parse_error`.
    #[cfg(unix)]
    #[tokio::test]
    async fn claude_parse_error_redacts_live_session_bearer_in_error_and_raw_line() {
        use std::os::unix::fs::PermissionsExt;

        let bearer = "11223344556677889900aabbccddeeff11223344556677889900aabbccddeeff";
        let verifier = rsi_common::session_token_redaction::transport_verifier(bearer).unwrap();
        rsi_common::session_token_redaction::track_live_verifier(verifier);

        let tmp = tempfile::tempdir().unwrap();
        let binary_path = tmp.path().join("fake-claude-parse-err");
        // #9635: A bare JSON string causes `serde_json::from_str::<StreamEvent>` to quote the bearer in `e.to_string()`.
        std::fs::write(
            &binary_path,
            format!("#!/bin/sh\ncat >/dev/null\nprintf '\"{bearer}\"\\n'\n"),
        )
        .unwrap();
        std::fs::set_permissions(&binary_path, std::fs::Permissions::from_mode(0o755)).unwrap();

        let client = ClaudeClient::with_binary_path_for_test(binary_path);
        let cfg = LaunchConfig {
            working_dir: Some(tmp.path().to_path_buf()),
            provider: Some(rsi_common::types::SessionProvider::Claude),
            rsi_session_id: Some(uuid::Uuid::new_v4()),
            rsi_session_token: Some(bearer.into()),
            inject_harness_preamble: false,
            seed_agent_tools: true,
            ..LaunchConfig::for_query("claude parse error redaction")
        };

        let (mut proc, mut rx) = client
            .launch(
                &cfg,
                CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
            )
            .unwrap();
        let mut saw_parse_error = false;
        while let Some(ev) = rx.recv().await {
            if ev.event_type == "parse_error" {
                saw_parse_error = true;
                let err_msg = ev.data["error"].as_str().unwrap_or("");
                let raw_line = ev.data["raw_line"].as_str().unwrap_or("");
                assert!(err_msg.contains("[REDACTED]"), "error: {err_msg}");
                assert!(!err_msg.contains(bearer), "error leaked bearer: {err_msg}");
                assert!(raw_line.contains("[REDACTED]"), "raw_line: {raw_line}");
                assert!(
                    !raw_line.contains(bearer),
                    "raw_line leaked bearer: {raw_line}"
                );
            }
        }
        let _ = proc.wait().await;
        rsi_common::session_token_redaction::untrack_live_verifier(&verifier);
        assert!(saw_parse_error, "expected parse_error event");
    }

    // #9658: Verify Seed Claude (`--no-spill`) and Codex (`--mail-only`) hook command resolvers
    // #9658: enforce canonical `0700`/non-group-world-writable parent dirs, executable non-setuid
    // #9658: regular non-symlink binaries, uid ownership, and `$HOME`/`$SEED_HOME`/old-harness fences.
    #[test]
    fn seed_boundary_mail_hook_command_validates_non_symlink_regular_paths_9658() {
        let make_dir = |path: &Path, mode: u32| {
            std::fs::create_dir_all(path).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
            }
            #[cfg(not(unix))]
            let _ = mode;
        };
        let write_helper = |path: &Path, mode: u32| {
            std::fs::write(path, "#!/bin/sh\n").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
            }
            #[cfg(not(unix))]
            let _ = mode;
        };

        let tmp = tempfile::Builder::new()
            .prefix("seed-claude-hook-cmd")
            .tempdir_in("/tmp")
            .or_else(|_| tempfile::tempdir())
            .unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let bin_dir = root.join("bin");
        make_dir(&bin_dir, 0o700);
        let regular = bin_dir.join(rsi_common::identity::HELPER_RPC);
        write_helper(&regular, 0o755);

        assert_eq!(
            seed_claude_boundary_mail_hook_command(Some(&regular)),
            Some(format!(
                "'{}' --seed boundary-mail-hook --no-spill",
                regular.display()
            ))
        );
        assert_eq!(
            seed_codex_boundary_mail_hook_command(Some(&regular)),
            Some(format!(
                "'{}' --seed boundary-mail-hook --mail-only",
                regular.display()
            ))
        );

        let spaced_dir = root.join("dir with spaces");
        make_dir(&spaced_dir, 0o700);
        let spaced = spaced_dir.join(rsi_common::identity::HELPER_RPC);
        write_helper(&spaced, 0o700);
        assert_eq!(
            seed_claude_boundary_mail_hook_command(Some(&spaced)),
            Some(format!(
                "'{}' --seed boundary-mail-hook --no-spill",
                spaced.display()
            ))
        );

        let quoted = bin_dir.join("seed'rpc");
        write_helper(&quoted, 0o755);
        assert_eq!(seed_claude_boundary_mail_hook_command(Some(&quoted)), None);
        assert_eq!(seed_codex_boundary_mail_hook_command(Some(&quoted)), None);

        assert_eq!(seed_claude_boundary_mail_hook_command(None), None);
        assert_eq!(
            seed_claude_boundary_mail_hook_command(Some(Path::new("seed-rpc"))),
            None
        );
        assert_eq!(
            seed_claude_boundary_mail_hook_command(Some(&bin_dir.join("missing-seed-rpc"))),
            None
        );
        assert_eq!(seed_claude_boundary_mail_hook_command(Some(&bin_dir)), None);

        // #9658: Reject parent dirs holding `daemon.operator-key`, `$HOME`, `$SEED_HOME`, or old harness.
        let key_dir = root.join("with-key");
        make_dir(&key_dir, 0o700);
        let key_rpc = key_dir.join(rsi_common::identity::HELPER_RPC);
        write_helper(&key_rpc, 0o755);
        std::fs::write(
            key_dir.join(rsi_common::identity::OPERATOR_KEY_FILENAME),
            "secret",
        )
        .unwrap();
        assert_eq!(seed_claude_boundary_mail_hook_command(Some(&key_rpc)), None);

        let fake_home = root.join("fake-home");
        let fake_seed_home = root.join("fake-seed-home");
        let fake_sandbox_base = root.join("fake-sandboxes");
        let old_root = root.join("fake-old-harness");
        for dir in [&fake_home, &fake_seed_home, &fake_sandbox_base, &old_root] {
            make_dir(dir, 0o700);
            write_helper(&dir.join(rsi_common::identity::HELPER_RPC), 0o755);
        }
        let prop = rsi_common::identity::old_harness::Property::none().with_root(&old_root);
        let euid = crate::worker_isolation::current_effective_uid();
        assert_eq!(
            crate::worker_isolation::trusted_seed_helper_executable_with_euid(
                &regular,
                euid,
                std::slice::from_ref(&fake_home),
                Some(&fake_seed_home),
                Some(&fake_sandbox_base),
                None,
                &prop,
            ),
            Some(regular.clone())
        );
        for rejected in [
            fake_home.join(rsi_common::identity::HELPER_RPC),
            fake_seed_home.join(rsi_common::identity::HELPER_RPC),
            fake_sandbox_base.join(rsi_common::identity::HELPER_RPC),
            old_root.join(rsi_common::identity::HELPER_RPC),
        ] {
            assert_eq!(
                crate::worker_isolation::trusted_seed_helper_executable_with_euid(
                    &rejected,
                    euid,
                    std::slice::from_ref(&fake_home),
                    Some(&fake_seed_home),
                    Some(&fake_sandbox_base),
                    None,
                    &prop,
                ),
                None,
                "anchor/old-harness overlap must be refused: {}",
                rejected.display()
            );
        }

        // #1661: run pure helper UID/mode predicate assertions unconditionally outside cfg(unix).
        assert!(crate::worker_isolation::is_trusted_seed_helper_uid_mode(
            1000, 0o100755, 1000
        ));
        assert!(!crate::worker_isolation::is_trusted_seed_helper_uid_mode(
            2000, 0o100755, 1000
        ));
        assert!(!crate::worker_isolation::is_trusted_seed_helper_uid_mode(
            1000, 0o0644, 1000
        ));
        assert!(!crate::worker_isolation::is_trusted_seed_helper_uid_mode(
            1000, 0o0777, 1000
        ));
        assert!(!crate::worker_isolation::is_trusted_seed_helper_uid_mode(
            1000, 0o4755, 1000
        ));
        assert!(!crate::worker_isolation::is_trusted_seed_helper_uid_mode(
            1000, 0o2755, 1000
        ));
        assert!(!crate::worker_isolation::is_trusted_seed_helper_uid_mode(
            1000, 0o104755, 1000
        ));
        assert!(!crate::worker_isolation::is_trusted_seed_helper_uid_mode(
            1000, 0o102755, 1000
        ));

        #[cfg(unix)]
        {
            let link = bin_dir.join("seed-rpc-link");
            std::os::unix::fs::symlink(&regular, &link).unwrap();
            assert_eq!(seed_claude_boundary_mail_hook_command(Some(&link)), None);

            let dangling = bin_dir.join("seed-rpc-dangling");
            std::os::unix::fs::symlink(bin_dir.join("nope"), &dangling).unwrap();
            assert_eq!(
                seed_claude_boundary_mail_hook_command(Some(&dangling)),
                None
            );

            let newline = bin_dir.join("seed\nrpc");
            write_helper(&newline, 0o755);
            assert_eq!(seed_claude_boundary_mail_hook_command(Some(&newline)), None);

            // #9658: Reject symlinked ancestor directory.
            let link_parent = root.join("bin-link");
            std::os::unix::fs::symlink(&bin_dir, &link_parent).unwrap();
            assert_eq!(
                seed_claude_boundary_mail_hook_command(Some(
                    &link_parent.join(rsi_common::identity::HELPER_RPC)
                )),
                None
            );

            // #9658: Reject group/world-writable parent dirs (`0o775`, `0o777`).
            for (name, dir_mode) in [("dir-0775", 0o775), ("dir-0777", 0o777)] {
                let d = root.join(name);
                make_dir(&d, dir_mode);
                let h = d.join(rsi_common::identity::HELPER_RPC);
                write_helper(&h, 0o755);
                assert_eq!(
                    seed_claude_boundary_mail_hook_command(Some(&h)),
                    None,
                    "writable parent dir {name} must be refused"
                );
            }

            // #9658: Reject non-executable, group/world-writable, and setuid/setgid binaries.
            for (name, file_mode) in [
                ("nonexec-0644", 0o644),
                ("nonexec-0600", 0o600),
                ("group-write-0775", 0o775),
                ("world-write-0777", 0o777),
                ("setuid-4755", 0o4755),
                ("setgid-2755", 0o2755),
            ] {
                use std::os::unix::fs::PermissionsExt as _;

                let h = bin_dir.join(format!("seed-rpc-{name}"));
                let special = file_mode & 0o6000;
                if special != 0 {
                    // #1661: give setgid fixtures the caller's effective group so the bit can stick unconfined on macOS.
                    std::fs::write(&h, "#!/bin/sh\n").unwrap();
                    if (special & 0o2000) != 0 {
                        let _ = std::os::unix::fs::chown(
                            &h,
                            None,
                            Some(nix::unistd::Gid::effective().as_raw()),
                        );
                    }
                    if let Err(err) =
                        std::fs::set_permissions(&h, std::fs::Permissions::from_mode(file_mode))
                    {
                        assert_eq!(
                            err.kind(),
                            std::io::ErrorKind::PermissionDenied,
                            "set_permissions({name}) failed unexpectedly: {err}"
                        );
                    }
                    let actual_special =
                        std::fs::symlink_metadata(&h).unwrap().permissions().mode() & 0o6000;
                    if (actual_special & special) != special {
                        // #1661: skip on-disk assertion when macOS or Seatbelt strips the requested setuid/setgid bit.
                        eprintln!(
                            "seatbelt-skip: seed_boundary_mail_hook_command_validates_non_symlink_regular_paths_9658 {name} special bit stripped on disk"
                        );
                        continue;
                    }
                } else {
                    write_helper(&h, file_mode);
                }
                assert_eq!(
                    seed_claude_boundary_mail_hook_command(Some(&h)),
                    None,
                    "untrusted helper mode {name} must be refused"
                );
            }

            // #9658: Filesystem wrong-UID check when running as a non-root UID.
            if euid != 0 {
                let foreign_euid = euid.wrapping_add(1).max(1);
                assert_eq!(
                    crate::worker_isolation::trusted_seed_helper_executable_with_euid(
                        &regular,
                        foreign_euid,
                        std::slice::from_ref(&fake_home),
                        Some(&fake_seed_home),
                        Some(&fake_sandbox_base),
                        None,
                        &prop,
                    ),
                    None
                );
            }
        }
    }

    // #9658: Verify Seed Claude launches install minimal `--no-spill` `--settings` while ignoring
    // #9658: `provider_lifecycle_hooks`, skip symlinks/writable/non-exec/missing siblings gracefully,
    // #9658: stay token- and session-id-gated, and preserve legacy `seed_agent_tools: false`.
    #[cfg(unix)]
    #[tokio::test]
    async fn claude_seed_agent_tools_installs_minimal_mail_hook_and_ignores_lifecycle_hooks_9658() {
        use std::os::unix::fs::PermissionsExt as _;

        let tmp = tempfile::Builder::new()
            .prefix("seed-claude-launch-9658")
            .tempdir_in("/tmp")
            .or_else(|_| tempfile::tempdir())
            .unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let (binary_path, args_path) = super::tests::install_fake_claude(&root);
        let trusted_dir = root.join("trusted-bin");
        std::fs::create_dir_all(&trusted_dir).unwrap();
        std::fs::set_permissions(&trusted_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let seed_rpc = trusted_dir.join(rsi_common::identity::HELPER_RPC);
        std::fs::write(&seed_rpc, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&seed_rpc, std::fs::Permissions::from_mode(0o755)).unwrap();

        let symlink_rpc = trusted_dir.join("seed-rpc-symlink");
        std::os::unix::fs::symlink(&seed_rpc, &symlink_rpc).unwrap();
        let nonexec_rpc = trusted_dir.join("seed-rpc-nonexec");
        std::fs::write(&nonexec_rpc, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&nonexec_rpc, std::fs::Permissions::from_mode(0o644)).unwrap();
        let writable_dir = root.join("writable-bin");
        std::fs::create_dir_all(&writable_dir).unwrap();
        std::fs::set_permissions(&writable_dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        let writable_dir_rpc = writable_dir.join(rsi_common::identity::HELPER_RPC);
        std::fs::write(&writable_dir_rpc, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&writable_dir_rpc, std::fs::Permissions::from_mode(0o755))
            .unwrap();

        let runtime_config = RuntimeConfig::from_config(&crate::config::Config::from_env());
        runtime_config
            .update_field(
                "provider_lifecycle_hooks",
                &serde_json::json!("StopFailure,PreCompact,SessionStart"),
            )
            .expect("enable all lifecycle hooks");

        let make_client = |hook_path: Option<PathBuf>| ClaudeClient {
            binary_path: binary_path.clone(),
            runtime_config: Some(Arc::clone(&runtime_config)),
            agent_mcp_path: None,
            boundary_mail_hook_path: hook_path,
        };

        let base_cfg = LaunchConfig {
            working_dir: Some(root.clone()),
            provider: Some(rsi_common::types::SessionProvider::Claude),
            rsi_session_id: Some(uuid::Uuid::new_v4()),
            rsi_session_token: Some(
                "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into(),
            ),
            inject_harness_preamble: true,
            seed_agent_tools: true,
            ..LaunchConfig::for_query("seed claude mail hook")
        };

        // #9658: Tokened Seed launch with trusted `seed-rpc` installs ONLY AskUserQuestion + PostToolUse
        // #9658: running `--seed boundary-mail-hook --no-spill`.
        let (mut proc, mut rx) = make_client(Some(seed_rpc.clone()))
            .launch(
                &base_cfg,
                CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
            )
            .unwrap();
        while rx.recv().await.is_some() {}
        assert!(proc.wait().await.unwrap().success());
        let args = super::tests::read_nul_args(&args_path);
        let pos = args
            .iter()
            .position(|a| a == "--settings")
            .unwrap_or_else(|| panic!("expected --settings in {args:?}"));
        let expected_cmd = format!(
            "'{}' --seed boundary-mail-hook --no-spill",
            seed_rpc.display()
        );
        assert_eq!(
            args[pos + 1],
            rsi_common::boundary_mail_hook::claude_seed_settings_json(&expected_cmd)
        );
        let settings: serde_json::Value = serde_json::from_str(&args[pos + 1]).unwrap();
        let hooks = settings["hooks"].as_object().unwrap();
        assert_eq!(hooks.len(), 2, "{hooks:?}");
        assert_eq!(hooks["PreToolUse"].as_array().unwrap().len(), 1);
        assert_eq!(
            hooks["PreToolUse"][0]["matcher"],
            rsi_common::boundary_mail_hook::ASK_USER_QUESTION_TOOL
        );
        assert_eq!(hooks["PostToolUse"].as_array().unwrap().len(), 1);
        assert_eq!(hooks["PostToolUse"][0]["matcher"], "*");
        for forbidden in [
            "StopFailure",
            "PreCompact",
            "SessionStart",
            "UserPromptSubmit",
        ] {
            assert!(!hooks.contains_key(forbidden), "{forbidden} in {hooks:?}");
        }

        // #9658: Symlinked, non-exec, world-writable-dir, missing, or None `seed-rpc` skips `--settings`.
        for skipped_path in [
            Some(symlink_rpc),
            Some(nonexec_rpc),
            Some(writable_dir_rpc),
            Some(trusted_dir.join("missing-seed-rpc")),
            None,
        ] {
            let (mut p, mut r) = make_client(skipped_path.clone())
                .launch(
                    &base_cfg,
                    CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
                )
                .unwrap_or_else(|e| {
                    panic!("seed launch must skip gracefully ({skipped_path:?}): {e}")
                });
            while r.recv().await.is_some() {}
            assert!(p.wait().await.unwrap().success());
            let a = super::tests::read_nul_args(&args_path);
            assert!(
                a.iter().all(|arg| arg != "--settings"),
                "unexpected --settings for {skipped_path:?}: {a:?}"
            );
        }

        // #9658: Missing session token or missing session id never installs `--settings`.
        for (sid, tok) in [
            (base_cfg.rsi_session_id, None),
            (None, base_cfg.rsi_session_token.clone()),
        ] {
            let mut gated = base_cfg.clone();
            gated.rsi_session_id = sid;
            gated.rsi_session_token = tok;
            let (mut p, mut r) = make_client(Some(seed_rpc.clone()))
                .launch(
                    &gated,
                    CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
                )
                .unwrap();
            while r.recv().await.is_some() {}
            assert!(p.wait().await.unwrap().success());
            let a = super::tests::read_nul_args(&args_path);
            assert!(a.iter().all(|arg| arg != "--settings"), "{a:?}");
        }

        // #9658: Symlinked `seed-agent-mcp` is rejected in Seed mode (no `--mcp-config`).
        let real_mcp = trusted_dir.join(rsi_common::identity::HELPER_AGENT_MCP);
        std::fs::write(&real_mcp, "#!/bin/sh\n").unwrap();
        let symlink_mcp = trusted_dir.join("seed-agent-mcp-symlink");
        std::os::unix::fs::symlink(&real_mcp, &symlink_mcp).unwrap();
        let mcp_link_client = ClaudeClient {
            binary_path: binary_path.clone(),
            runtime_config: Some(Arc::clone(&runtime_config)),
            agent_mcp_path: Some(symlink_mcp),
            boundary_mail_hook_path: None,
        };
        let (mut mp, mut mr) = mcp_link_client
            .launch(
                &base_cfg,
                CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
            )
            .unwrap();
        while mr.recv().await.is_some() {}
        assert!(mp.wait().await.unwrap().success());
        let mcp_link_args = super::tests::read_nul_args(&args_path);
        assert!(
            mcp_link_args.iter().all(|a| a != "--mcp-config"),
            "symlinked seed-agent-mcp must be rejected in Seed mode: {mcp_link_args:?}"
        );

        // #9658: Legacy `seed_agent_tools: false` retains Bash/file guards and enabled lifecycle hooks.
        let mut legacy_cfg = base_cfg;
        legacy_cfg.seed_agent_tools = false;
        let (mut p, mut r) = make_client(Some(seed_rpc))
            .launch(
                &legacy_cfg,
                CliExecutionCapability::for_test(RuntimeExecutionRoute::ClaudeCli),
            )
            .unwrap();
        while r.recv().await.is_some() {}
        assert!(p.wait().await.unwrap().success());
        let legacy_args = super::tests::read_nul_args(&args_path);
        let legacy_pos = legacy_args
            .iter()
            .position(|a| a == "--settings")
            .expect("legacy --settings");
        let legacy_settings: serde_json::Value =
            serde_json::from_str(&legacy_args[legacy_pos + 1]).unwrap();
        let legacy_hooks = legacy_settings["hooks"].as_object().unwrap();
        assert_eq!(legacy_hooks["PreToolUse"][0]["matcher"], "Bash");
        assert!(legacy_hooks.contains_key("StopFailure"));
        assert!(legacy_hooks.contains_key("PreCompact"));
        assert!(legacy_hooks.contains_key("SessionStart"));
    }
}
