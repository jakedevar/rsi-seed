//! Session lifecycle actions for App (launch, continue, delete, archive, etc.).

use super::App;
use crate::state::unconfirmed_sends::{SendWay, UnconfirmedSend};
use crate::types::{PHASE1_PLACEHOLDER_TAG, Pane};
use rsi_common::types::{SandboxSpec, SessionKind, SessionProvider};
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// How the daemon answered a continue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContinueOutcome {
    Accepted,
    /// `turn_attempt_uncertain`: the attempt is recorded, its delivery unknown.
    Uncertain,
    Failed,
}

impl ContinueOutcome {
    /// The typed text was sent (or may have been): do not put it back.
    pub fn keeps_prompt_cleared(self) -> bool {
        self != Self::Failed
    }
}

const STARTUP_RECOVERY_PRESERVED: &str = "startup_recovery_preserved";
/// What the operator reads of a session the daemon holds for recovery: the
/// refusal of a continue, and the row's attention reason.
pub(crate) const STARTUP_RECOVERY_PRESERVED_LINE: &str =
    "Held for recovery: interrupt the session to recover it";

const INTERRUPT_GATE_TIMEOUT: &str = "interrupt_gate_timeout";
const PROVIDER_STOP_UNCONFIRMED: &str = "provider_stop_unconfirmed";

/// What an interrupt the daemon refused with a structured reply shows, and
/// whether the daemon recorded the operator pause.
struct InterruptRefusal {
    line: String,
    pause_recorded: bool,
}

fn interrupt_pause_level(hard: bool) -> crate::client::OperatorPauseLevel {
    if hard {
        crate::client::OperatorPauseLevel::Hard
    } else {
        crate::client::OperatorPauseLevel::Soft
    }
}

/// The unconfirmed stop's targets as ` Targets: session 1a2b3c4d (invocation
/// 5e6f7a8b) unknown.`; empty when the reply names none.
fn stop_targets_suffix(error: &crate::client::ClientError) -> String {
    let short = |id: Uuid| id.simple().to_string().chars().take(8).collect::<String>();
    let targets: Vec<String> = error
        .data_targets()
        .unwrap_or_default()
        .iter()
        .map(|target| {
            let session = target.session_id.map_or_else(
                || "session unknown".to_owned(),
                |id| format!("session {}", short(id)),
            );
            let invocation = target
                .invocation_id
                .map_or_else(String::new, |id| format!(" (invocation {})", short(id)));
            format!("{session}{invocation} {}", target.state)
        })
        .collect();
    if targets.is_empty() {
        return String::new();
    }
    format!(" Targets: {}.", targets.join("; "))
}

/// The refusal an interrupt's structured error describes; None for any
/// other error, which keeps the plain `Interrupt failed:` line.
fn interrupt_refusal(error: &crate::client::ClientError) -> Option<InterruptRefusal> {
    let code = error.data_code()?;
    let detail = error
        .data_detail()
        .unwrap_or("the daemon gave no detail")
        .to_owned();
    let recorded = error.data_pause_recorded();
    match code {
        INTERRUPT_GATE_TIMEOUT => Some(InterruptRefusal {
            line: format!("Interrupt failed: {detail}. The session may still be running."),
            pause_recorded: false,
        }),
        PROVIDER_STOP_UNCONFIRMED => {
            let pause = match recorded {
                Some(true) => "pause recorded",
                Some(false) => "pause not recorded",
                None => "pause not yet confirmed",
            };
            Some(InterruptRefusal {
                line: format!(
                    "Stop NOT confirmed ({pause}): {detail}.{}",
                    stop_targets_suffix(error)
                ),
                pause_recorded: recorded == Some(true),
            })
        }
        STARTUP_RECOVERY_PRESERVED => Some(InterruptRefusal {
            line: format!("Held for recovery: {detail}. Interrupt the session to recover it"),
            pause_recorded: recorded == Some(true),
        }),
        _ => None,
    }
}

/// What the daemon's answer to a queued send says about the message, without
/// promising a delivery the daemon has not confirmed. A replayed key answers
/// the row as it stands now, so any state can come back.
fn queued_message_notice(message: &crate::client::OperatorMessageView) -> String {
    match message.state.as_str() {
        "queued" => match message.hold_reason.as_deref() {
            Some(reason) => format!(
                "Message queued but held: {reason}; it is not delivered until the hold clears"
            ),
            None => "Message queued; not yet delivered. The daemon hands it to the agent at its next tool boundary (or next turn)".to_owned(),
        },
        "dispatching" => "Message is being handed to the agent; delivery not yet confirmed".to_owned(),
        "effect_possible" => {
            "Message may have reached the agent; delivery not confirmed".to_owned()
        }
        "uncertain" => {
            "Message delivery uncertain; check the transcript before sending it again".to_owned()
        }
        "delivered" => "Message already delivered".to_owned(),
        "withdrawn" => "Message was withdrawn; it will not be delivered".to_owned(),
        "undeliverable" => format!(
            "Message undeliverable ({}); it was not delivered",
            message
                .undeliverable_reason
                .as_deref()
                .unwrap_or("reason_unrecorded")
        ),
        other => format!("Message {other}; delivery not confirmed"),
    }
}

/// Put `message` in the session's rows: a row with its id is replaced (a
/// replayed send answers the row it already made), otherwise it is appended.
fn merge_operator_message(
    rows: &mut Vec<crate::client::OperatorMessageView>,
    message: crate::client::OperatorMessageView,
) {
    let Some(row) = rows.iter_mut().find(|row| row.id == message.id) else {
        rows.push(message);
        return;
    };
    *row = message;
}

/// Longest wait for the read of a session after an uncertain turn attempt.
/// The read is on the key path.
const UNCERTAIN_REREAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Shown when a send goes out with a new key while the client still holds the
/// key of an earlier, different text whose outcome is unknown.
const EARLIER_SEND_MAY_HAVE_ARRIVED_LINE: &str =
    "An earlier send of this message may have arrived; check the transcript";

/// The line shown for a continue the daemon answered `turn_attempt_uncertain`,
/// whether it was a first failure or a replay.
pub(crate) fn turn_attempt_uncertain_line(invocation: Option<Uuid>) -> String {
    let Some(invocation) = invocation else {
        return "Attempt recorded; delivery unknown. Check the transcript before sending again."
            .to_owned();
    };
    let short: String = invocation.simple().to_string().chars().take(8).collect();
    format!(
        "Attempt recorded; delivery unknown (invocation {short}). Check the transcript before sending again."
    )
}

/// The complete set of options that describes one session launch.
///
/// Both session-creation entry points build the same `LaunchOptions` payload:
/// - the input-bar quick-new path via [`App::quick_new_launch_options`], then
///   an App-owned response-bearing task, and
/// - the create-entity modal via `overlay::create_entity_form::leaf_launch_options`,
///   which uses the same response-bearing owner with an exact form snapshot.
///
/// This is the "one option builder" of ST-NEWSESSION-UNIFY (P1-3 / #7): for
/// equivalent inputs both paths produce an identical `LaunchOptions`, so the
/// resulting `LaunchSession` RPC params — and the sessions they create — are
/// identical regardless of entry point. `Serialize` exists so the unification
/// can be pinned by an order-independent equality test.
#[derive(Debug, Clone, serde::Serialize)]
pub(crate) struct LaunchOptions {
    pub query: String,
    pub title: Option<String>,
    pub working_dir: Option<PathBuf>,
    pub provider: SessionProvider,
    pub model: Option<String>,
    pub system_prompt: Option<String>,
    pub session_kind: Option<SessionKind>,
    pub project_id: Option<Uuid>,
    pub max_retries: Option<u8>,
    pub effort: Option<String>,
    pub parent_id: Option<Uuid>,
    pub sandbox: Option<SandboxSpec>,
    pub tags: Vec<String>,
    pub workflow_id: Option<Uuid>,
    pub workflow_id_override: Option<Uuid>,
    /// #2758: the operator-only CLI access mode (`tool_policy.cli_access`).
    /// `None` is today's launch. A provider that cannot enforce it is refused by
    /// the daemon with `tool_policy_unsupported_for_provider:<what>`.
    pub cli_access: Option<rsi_common::harness_tool_policy::CliAccessMode>,
}

/// A fully owned launch request that can move onto a short-lived client task.
/// A custom-provider launch names the provider; the daemon resolves its key
/// from the vault (hub #3039), so no request here carries a credential.
#[derive(Clone)]
pub(crate) enum OwnedLaunchRequest {
    Standard(LaunchOptions),
    CustomSimple {
        options: LaunchOptions,
        base_url: String,
        custom_provider_id: Uuid,
    },
}

impl OwnedLaunchRequest {
    pub(crate) fn options(&self) -> &LaunchOptions {
        match self {
            Self::Standard(options) | Self::CustomSimple { options, .. } => options,
        }
    }

    pub(crate) fn launch_params(&self) -> serde_json::Value {
        match self {
            Self::Standard(options) => crate::client::launch_session_with_opts_params(
                &options.query,
                options.title.as_deref(),
                options.working_dir.as_deref(),
                options.provider,
                options.model.as_deref(),
                options.system_prompt.as_deref(),
                options.session_kind,
                options.project_id,
                options.max_retries,
                options.effort.as_deref(),
                options.parent_id,
                options.sandbox.clone(),
                &options.tags,
                options.workflow_id,
                options.workflow_id_override,
                options.cli_access,
            ),
            Self::CustomSimple {
                options,
                base_url,
                custom_provider_id,
            } => crate::client::launch_session_custom_provider_simple_params(
                &options.query,
                options.title.as_deref(),
                options.working_dir.as_deref(),
                options.provider,
                options.model.as_deref(),
                options.system_prompt.as_deref(),
                options.project_id,
                base_url,
                *custom_provider_id,
                options.workflow_id,
                options.effort.as_deref(),
                &options.tags,
                options.workflow_id_override,
            ),
        }
    }

    pub(crate) async fn execute_auto_resume(
        self,
        socket_path: PathBuf,
        claim: rsi_common::docreg_commands::AutoResumeLaunch,
    ) -> Result<Uuid, String> {
        let mut params = self.launch_params();
        params["auto_resume"] = serde_json::json!(claim);
        let mut client = crate::client::DaemonClient::new(socket_path);
        client.connect().await.map_err(|error| error.to_string())?;
        client
            .launch_session_params_response(params)
            .await
            .map_err(|error| error.to_string())
    }

    pub(crate) async fn execute(self, socket_path: PathBuf) -> Result<Uuid, String> {
        let mut client = crate::client::DaemonClient::new(socket_path);
        client.connect().await.map_err(|error| error.to_string())?;
        match self {
            Self::Standard(options) => client
                .launch_session_with_opts_access_response(
                    &options.query,
                    options.title.as_deref(),
                    options.working_dir.as_deref(),
                    options.provider,
                    options.model.as_deref(),
                    options.system_prompt.as_deref(),
                    options.session_kind,
                    options.project_id,
                    options.max_retries,
                    options.effort.as_deref(),
                    options.parent_id,
                    options.sandbox,
                    &options.tags,
                    options.workflow_id,
                    options.workflow_id_override,
                    options.cli_access,
                )
                .await
                .map_err(|error| error.to_string()),
            Self::CustomSimple {
                options,
                base_url,
                custom_provider_id,
            } => client
                .launch_session_custom_provider_response(
                    &options.query,
                    options.title.as_deref(),
                    options.working_dir.as_deref(),
                    options.provider,
                    options.model.as_deref(),
                    options.system_prompt.as_deref(),
                    options.project_id,
                    &base_url,
                    custom_provider_id,
                    options.workflow_id,
                    options.effort.as_deref(),
                    &options.tags,
                    options.workflow_id_override,
                )
                .await
                .map_err(|error| error.to_string()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LaunchPlacement {
    CurrentPane,
    NewTab,
    NewSplit,
}

#[derive(Debug, Clone)]
pub(crate) enum InteractiveLaunchOrigin {
    QuickInput {
        query: String,
    },
    LegacyPrompt {
        overlay_id: Uuid,
        purpose: crate::types::PromptPurpose,
        draft_lines: Vec<String>,
        corrected_preview: Option<String>,
    },
    StackedPrompt {
        overlay_id: Uuid,
        purpose: crate::types::PromptPurpose,
        draft_lines: Vec<String>,
        corrected_preview: Option<String>,
    },
    CreateEntityLeaf {
        form: Box<crate::overlay::create_entity_form::PendingCreateEntityLeafForm>,
    },
    Detached,
}

#[derive(Clone)]
pub(crate) struct InteractiveLaunchResult {
    pub generation: u64,
    pub accepted: Result<Uuid, String>,
    pub model_warning: Option<String>,
}

pub(crate) struct PendingInteractiveLaunch {
    pub generation: u64,
    pub origin: InteractiveLaunchOrigin,
    pub placement: LaunchPlacement,
}

fn parse_slash_command_name(query: &str) -> Option<&str> {
    let rest = query.trim_start().strip_prefix('/')?;
    let end = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(rest.len());
    if end == 0 { None } else { Some(&rest[..end]) }
}

fn declared_claude_family(model: &str) -> Option<&'static str> {
    let lower = model.trim().to_ascii_lowercase();
    if lower.contains("fable") {
        Some("fable")
    } else if lower.contains("opus") {
        Some("opus")
    } else if lower.contains("sonnet") {
        Some("sonnet")
    } else if lower.contains("haiku") {
        Some("haiku")
    } else {
        None
    }
}

fn selected_claude_family(model: &str) -> Option<&'static str> {
    use rsi_common::model_utils::ModelFamily;

    match rsi_common::model_utils::parse_model_version(model) {
        Some((ModelFamily::Fable, _, _)) => Some("fable"),
        Some((ModelFamily::Opus, _, _)) => Some("opus"),
        Some((ModelFamily::Sonnet, _, _)) => Some("sonnet"),
        Some((ModelFamily::Haiku, _, _)) => Some("haiku"),
        None => None,
    }
}

pub(crate) fn command_frontmatter_model_conflict(
    query: &str,
    working_dir: Option<&Path>,
    provider: SessionProvider,
    selected_model: Option<&str>,
) -> Option<String> {
    command_frontmatter_model_conflict_beside(
        query,
        working_dir,
        provider,
        selected_model,
        rsi_common::identity::old_harness_property(),
    )
}

/// [`command_frontmatter_model_conflict`] against an explicit old-harness
/// `property`: a search root inside it is not read (`rsi_tui_base::cwd_scan`).
pub(crate) fn command_frontmatter_model_conflict_beside(
    query: &str,
    working_dir: Option<&Path>,
    provider: SessionProvider,
    selected_model: Option<&str>,
    property: &rsi_common::identity::old_harness::Property,
) -> Option<String> {
    if provider != SessionProvider::Claude {
        return None;
    }

    let selected_model = selected_model?;
    let selected_family = selected_claude_family(selected_model)?;
    let command_name = parse_slash_command_name(query)?;
    let search_root = working_dir
        .map(Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok())?;
    if !rsi_tui_base::cwd_scan::readable_beside(&search_root, property) {
        return None;
    }

    for dir in search_root.ancestors() {
        let command_path = dir
            .join(".claude")
            .join("commands")
            .join(format!("{command_name}.md"));
        if !command_path.is_file() {
            continue;
        }
        let declared_model = rsi_common::command_meta::parse_command_file(&command_path)
            .ok()?
            .model?;
        let declared_family = declared_claude_family(&declared_model)?;
        if declared_family == selected_family {
            return None;
        }
        return Some(format!(
            "/{} declares model {} in .claude/commands/{}.md; Claude may ignore selected model {}.",
            command_name,
            declared_model,
            command_name,
            rsi_common::model_utils::abbreviate_model(selected_model),
        ));
    }

    None
}

impl App {
    fn custom_provider_for_modal_launch(
        &self,
        provider_override: Option<SessionProvider>,
        custom_provider_index: Option<usize>,
    ) -> Option<&crate::settings::CustomProviderEntry> {
        let index = custom_provider_index.or_else(|| {
            if provider_override.is_none() {
                self.custom_provider_index
            } else {
                None
            }
        });
        index.and_then(|index| self.settings.custom_providers.get(index))
    }

    pub(crate) fn launch_prerequisite_error(&self, provider: SessionProvider) -> Option<String> {
        if !self.authoritative_config_ready() {
            return Some(self.daemon_config_unavailable_reason());
        }
        if !self.poll.connected {
            return Some("Not connected to daemon".to_string());
        }
        if self.custom_provider_index.is_none() && !self.is_provider_available(provider) {
            return Some(format!(
                "{} provider unavailable (check daemon health)",
                Self::provider_label(provider)
            ));
        }
        None
    }

    /// Resolve a fresh launch at submission time, when we also capture its project ID.
    /// A highlighted session is not a directory choice in All projects.
    pub(crate) fn default_launch_directory(&self) -> Result<PathBuf, String> {
        let Some(id) = self.current_project_id else {
            return std::env::current_dir()
                .map_err(|e| format!("Could not resolve current directory: {e}"));
        };
        let project = self
            .current_project()
            .ok_or_else(|| format!("Current project {id} is not loaded"))?;
        let path = project
            .path
            .as_ref()
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or_else(|| {
                format!(
                    "Project {:?} has no working directory configured",
                    project.name
                )
            })?;
        // A registered checkout may have been replaced by a symlink since registration.
        if !rsi_tui_base::cwd_scan::readable(path) {
            return Err(format!(
                "Cannot open project {:?} at {path:?} (protected harness directory)",
                project.name
            ));
        }
        // Opening "dir/." checks both search and read access without walking the tree.
        std::fs::read_dir(path.join(".")).map_err(|error| {
            format!(
                "Cannot open project {:?} at {path:?} ({error})",
                project.name
            )
        })?;
        Ok(path.clone())
    }

    /// Build the launch options for the input-bar quick-new-session path.
    ///
    /// Pure (no I/O, no `&mut self`) so the unification is unit-testable
    /// against the modal's `leaf_launch_options`. `working_dir` is an
    /// explicit override, resolved at dispatch if absent. The input bar has no
    /// kind/tag/parent pickers, so quick-new always creates a `Standard` leaf
    /// with the placeholder tag and no parent — these are the only fields that
    /// differ from a modal launch by design; everything a user *can* control
    /// (provider, model, effort, project) resolves identically to the modal.
    pub(crate) fn quick_new_launch_options(
        &self,
        query: &str,
        working_dir: Option<PathBuf>,
        workflow_id: Option<Uuid>,
    ) -> LaunchOptions {
        LaunchOptions {
            query: query.to_string(),
            title: None,
            working_dir,
            provider: self.selected_provider,
            model: self.selected_model.clone(),
            system_prompt: self
                .settings
                .system_prompt_preset
                .content()
                .map(str::to_string),
            // Explicit Standard (not relying on the daemon default) so a
            // quick-new session matches a modal Standard launch byte-for-byte.
            session_kind: Some(SessionKind::Standard),
            project_id: self.current_project_id,
            max_retries: None,
            effort: self.selected_effort.clone(),
            parent_id: None,
            sandbox: None, // No sandbox for direct launches via normal mode.
            tags: vec![PHASE1_PLACEHOLDER_TAG.to_string()],
            workflow_id,
            workflow_id_override: None,
            cli_access: self.launch_cli_access(),
        }
    }

    /// The CLI access mode a new session launches under: read-only while the
    /// operator's `launch_read_only` toggle is on, else today's behavior.
    pub(crate) fn launch_cli_access(
        &self,
    ) -> Option<rsi_common::harness_tool_policy::CliAccessMode> {
        self.launch_read_only
            .then_some(rsi_common::harness_tool_policy::CliAccessMode::ReadOnly)
    }

    fn begin_interactive_launch(
        &mut self,
        request: OwnedLaunchRequest,
        origin: InteractiveLaunchOrigin,
        placement: LaunchPlacement,
    ) -> Result<(), String> {
        self.begin_interactive_launch_with_manager(request, origin, placement)
    }

    /// Start one response-bearing launch.
    fn begin_interactive_launch_with_manager(
        &mut self,
        mut request: OwnedLaunchRequest,
        origin: InteractiveLaunchOrigin,
        placement: LaunchPlacement,
    ) -> Result<(), String> {
        if self.interactive_launch_pending.is_some() {
            let error = "A session launch is awaiting daemon acceptance; draft preserved";
            self.notify_error(error);
            return Err(error.to_string());
        }
        let custom = matches!(request, OwnedLaunchRequest::CustomSimple { .. });
        let options = match &mut request {
            OwnedLaunchRequest::Standard(options)
            | OwnedLaunchRequest::CustomSimple { options, .. } => options,
        };
        if options.working_dir.is_none() {
            options.working_dir = Some(self.default_launch_directory().inspect_err(|error| {
                self.notify_error(error.clone());
            })?);
        }
        if options.cli_access.is_some() && custom {
            // A custom-provider launch carries no tool policy, so it would run
            // unrestricted; refuse instead of widening.
            let error = "Custom-provider launches cannot be read-only; press R in the launch form to clear it";
            self.notify_error(error);
            return Err(error.to_string());
        }
        if let Some(reason) = self.launch_prerequisite_error(options.provider) {
            self.notify_error(reason.clone());
            return Err(reason);
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            let error = "Launch failed: async runtime unavailable; draft preserved";
            self.notify_error(error);
            return Err(error.to_string());
        };
        let model_warning = command_frontmatter_model_conflict(
            &options.query,
            options.working_dir.as_deref(),
            options.provider,
            options.model.as_deref(),
        );
        self.interactive_launch_generation = self.interactive_launch_generation.saturating_add(1);
        let generation = self.interactive_launch_generation;
        self.interactive_launch_pending = Some(PendingInteractiveLaunch {
            generation,
            origin,
            placement,
        });
        let socket_path = self.client.socket_path().to_path_buf();
        let tx = self.interactive_launch_tx.clone();
        self.interactive_launch_handle = Some(runtime.spawn(async move {
            let accepted = request.execute(socket_path).await;
            let _ = tx
                .send(InteractiveLaunchResult {
                    generation,
                    accepted,
                    model_warning,
                })
                .await;
        }));
        Ok(())
    }

    pub(crate) fn request_quick_launch(
        &mut self,
        query: &str,
        working_dir: Option<&Path>,
        workflow_id: Option<Uuid>,
        origin: InteractiveLaunchOrigin,
        placement: LaunchPlacement,
    ) -> bool {
        let request =
            self.owned_quick_launch_request(query, working_dir.map(Path::to_path_buf), workflow_id);
        self.begin_interactive_launch(request, origin, placement)
            .is_ok()
    }

    pub(crate) fn owned_quick_launch_request(
        &self,
        query: &str,
        working_dir: Option<PathBuf>,
        workflow_id: Option<Uuid>,
    ) -> OwnedLaunchRequest {
        let mut options = self.quick_new_launch_options(query, working_dir, workflow_id);
        let request = if let Some(entry) = self
            .custom_provider_index
            .and_then(|index| self.settings.custom_providers.get(index))
        {
            if !entry.default_model.is_empty() {
                options.model = Some(entry.default_model.clone());
            }
            OwnedLaunchRequest::CustomSimple {
                options,
                base_url: entry.base_url.clone(),
                custom_provider_id: entry.id,
            }
        } else {
            OwnedLaunchRequest::Standard(options)
        };
        request
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn request_blank_launch(
        &mut self,
        query: &str,
        working_dir: Option<&Path>,
        model_override: Option<&str>,
        provider_override: Option<SessionProvider>,
        custom_provider_index: Option<usize>,
        sandbox: Option<SandboxSpec>,
        origin: InteractiveLaunchOrigin,
        placement: LaunchPlacement,
    ) -> bool {
        let provider = provider_override.unwrap_or(self.selected_provider);
        let mut options = LaunchOptions {
            query: query.to_string(),
            title: None,
            working_dir: working_dir.map(Path::to_path_buf),
            provider,
            model: model_override
                .map(str::to_string)
                .or_else(|| self.selected_model.clone()),
            system_prompt: self
                .settings
                .system_prompt_preset
                .content()
                .map(str::to_string),
            session_kind: Some(SessionKind::Standard),
            project_id: self.current_project_id,
            max_retries: None,
            effort: self.selected_effort.clone(),
            parent_id: None,
            sandbox,
            tags: vec![PHASE1_PLACEHOLDER_TAG.to_string()],
            workflow_id: None,
            workflow_id_override: None,
            cli_access: self.launch_cli_access(),
        };
        let request = if let Some(entry) =
            self.custom_provider_for_modal_launch(provider_override, custom_provider_index)
        {
            if options.model.is_none() && !entry.default_model.is_empty() {
                options.model = Some(entry.default_model.clone());
            }
            OwnedLaunchRequest::CustomSimple {
                options,
                base_url: entry.base_url.clone(),
                custom_provider_id: entry.id,
            }
        } else {
            OwnedLaunchRequest::Standard(options)
        };
        self.begin_interactive_launch_with_manager(request, origin, placement)
            .is_ok()
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn request_typed_launch(
        &mut self,
        query: &str,
        model_override: Option<&str>,
        provider_override: Option<SessionProvider>,
        custom_provider_index: Option<usize>,
        sandbox: Option<SandboxSpec>,
        kind: SessionKind,
        parent_id: Option<Uuid>,
        origin: InteractiveLaunchOrigin,
        placement: LaunchPlacement,
    ) -> bool {
        let provider = provider_override.unwrap_or(self.selected_provider);
        let mut options = LaunchOptions {
            query: query.to_string(),
            title: None,
            working_dir: None,
            provider,
            model: model_override
                .map(str::to_string)
                .or_else(|| self.selected_model.clone()),
            system_prompt: self
                .settings
                .system_prompt_preset
                .content()
                .map(str::to_string),
            session_kind: Some(kind),
            project_id: self.current_project_id,
            max_retries: None,
            effort: self.selected_effort.clone(),
            parent_id,
            sandbox,
            tags: vec![PHASE1_PLACEHOLDER_TAG.to_string()],
            workflow_id: None,
            workflow_id_override: None,
            cli_access: self.launch_cli_access(),
        };
        let request = if let Some(entry) =
            self.custom_provider_for_modal_launch(provider_override, custom_provider_index)
        {
            if options.model.is_none() && !entry.default_model.is_empty() {
                options.model = Some(entry.default_model.clone());
            }
            OwnedLaunchRequest::CustomSimple {
                options,
                base_url: entry.base_url.clone(),
                custom_provider_id: entry.id,
            }
        } else {
            OwnedLaunchRequest::Standard(options)
        };
        self.begin_interactive_launch(request, origin, placement)
            .is_ok()
    }

    pub(crate) fn request_create_entity_leaf_launch(
        &mut self,
        options: LaunchOptions,
        form: crate::overlay::create_entity_form::PendingCreateEntityLeafForm,
    ) -> Result<(), String> {
        self.begin_interactive_launch(
            OwnedLaunchRequest::Standard(options),
            InteractiveLaunchOrigin::CreateEntityLeaf {
                form: Box::new(form),
            },
            LaunchPlacement::CurrentPane,
        )
    }

    pub(crate) fn interactive_launch_pending_for_overlay(&self, overlay_id: Uuid) -> bool {
        self.interactive_launch_pending
            .as_ref()
            .is_some_and(|pending| match &pending.origin {
                InteractiveLaunchOrigin::LegacyPrompt {
                    overlay_id: pending_id,
                    ..
                }
                | InteractiveLaunchOrigin::StackedPrompt {
                    overlay_id: pending_id,
                    ..
                } => *pending_id == overlay_id,
                _ => false,
            })
    }

    pub(crate) fn interactive_quick_launch_pending(&self) -> bool {
        self.interactive_launch_pending
            .as_ref()
            .is_some_and(|pending| {
                matches!(pending.origin, InteractiveLaunchOrigin::QuickInput { .. })
            })
    }

    pub(crate) fn interactive_create_entity_launch_pending(&self) -> bool {
        self.interactive_launch_pending
            .as_ref()
            .is_some_and(|pending| {
                matches!(
                    pending.origin,
                    InteractiveLaunchOrigin::CreateEntityLeaf { .. }
                )
            })
    }

    pub(crate) fn apply_interactive_launch_result(
        &mut self,
        result: InteractiveLaunchResult,
    ) -> bool {
        let Some(pending) = self.interactive_launch_pending.as_ref() else {
            return false;
        };
        if pending.generation != result.generation {
            return false;
        }
        self.interactive_launch_handle = None;
        let pending = self
            .interactive_launch_pending
            .take()
            .expect("generation-matched pending launch");
        // Accepted or refused, the daemon may now hold a row this terminal has
        // not seen (a refused launch can leave a Failed one). With a push
        // stream the row arrives as an event; without one it is read here.
        self.refresh_poll_fed_session_list();
        match result.accepted {
            Ok(session_id) => {
                let create_entity_leaf = matches!(
                    &pending.origin,
                    InteractiveLaunchOrigin::CreateEntityLeaf { .. }
                );
                self.place_accepted_launch(session_id, pending.placement);
                match pending.origin {
                    InteractiveLaunchOrigin::QuickInput { query } => {
                        if self.input_buffer == query {
                            self.input_buffer.clear();
                            self.input_mode = crate::types::InputMode::Normal;
                        }
                    }
                    InteractiveLaunchOrigin::LegacyPrompt {
                        overlay_id,
                        purpose,
                        draft_lines,
                        corrected_preview,
                    } => {
                        let unchanged = matches!(
                            &self.overlay,
                            crate::types::OverlayState::Prompt {
                                overlay_id: current,
                                surface,
                                ..
                            } if *current == overlay_id
                                && surface.textarea.lines() == draft_lines.as_slice()
                                && surface.corrected_preview == corrected_preview
                        );
                        if unchanged {
                            self.restore_previous_overlay();
                            self.clear_prompt_draft(&purpose);
                        } else {
                            self.notify("Session accepted; edited prompt draft preserved");
                        }
                    }
                    InteractiveLaunchOrigin::StackedPrompt {
                        overlay_id,
                        purpose,
                        draft_lines,
                        corrected_preview,
                    } => {
                        if let Some(index) = self.input_overlays.iter().position(|overlay| {
                            matches!(
                                overlay,
                                crate::types::OverlayState::Prompt {
                                    overlay_id: current,
                                    surface,
                                    ..
                                } if *current == overlay_id
                                    && surface.textarea.lines() == draft_lines.as_slice()
                                    && surface.corrected_preview == corrected_preview
                            )
                        }) {
                            self.input_overlays.remove(index);
                            self.focused_input_idx = self
                                .focused_input_idx
                                .min(self.input_overlays.len().saturating_sub(1));
                            self.clear_prompt_draft(&purpose);
                        } else {
                            self.notify("Session accepted; edited prompt draft preserved");
                        }
                    }
                    InteractiveLaunchOrigin::CreateEntityLeaf { form } => {
                        crate::overlay::create_entity_form::finish_create_entity_leaf_launch(
                            self, *form, session_id,
                        );
                    }
                    InteractiveLaunchOrigin::Detached => {}
                }
                if !create_entity_leaf {
                    self.push_notification(
                        crate::types::NotificationKind::SessionLaunching,
                        crate::types::NotificationPriority::Low,
                        "Session launching...".to_string(),
                        Some(session_id),
                    );
                }
                if let Some(message) = result.model_warning {
                    self.notify(message);
                }
                true
            }
            Err(error) => {
                match pending.origin {
                    InteractiveLaunchOrigin::CreateEntityLeaf { form } => {
                        crate::overlay::create_entity_form::restore_create_entity_leaf_launch(
                            self,
                            *form,
                            error.clone(),
                        );
                        self.notify_error(format!("Create failed: {error}; form preserved"));
                    }
                    _ => self.notify_error(format!("Launch failed: {error}; draft preserved")),
                }
                true
            }
        }
    }

    fn clear_prompt_draft(&mut self, purpose: &crate::types::PromptPurpose) {
        match purpose {
            crate::types::PromptPurpose::Blank => self.blank_draft.clear(),
            _ => {}
        }
    }

    /// Launch a new session via the daemon (input-bar quick-new path).
    pub async fn launch_session(
        &mut self,
        query: &str,
        working_dir: Option<&std::path::Path>,
        workflow_id: Option<uuid::Uuid>,
    ) -> bool {
        self.request_quick_launch(
            query,
            working_dir,
            workflow_id,
            InteractiveLaunchOrigin::Detached,
            LaunchPlacement::CurrentPane,
        )
    }

    /// Launch a Blank session.
    /// When `model_override`/`provider_override` are provided (per-session overrides from
    /// the prompt dropdown), they take precedence over the global defaults.
    /// `sandbox` is `Some(SandboxSpec)` when the user toggled sandbox mode in the prompt overlay.
    pub async fn launch_blank(
        &mut self,
        query: &str,
        working_dir: Option<&std::path::Path>,
        model_override: Option<&str>,
        provider_override: Option<rsi_common::types::SessionProvider>,
        sandbox: Option<rsi_common::types::SandboxSpec>,
    ) -> bool {
        self.request_blank_launch(
            query,
            working_dir,
            model_override,
            provider_override,
            None,
            sandbox,
            InteractiveLaunchOrigin::Detached,
            LaunchPlacement::CurrentPane,
        )
    }

    fn warn_earlier_send_may_have_arrived(&mut self, session_id: Uuid, warn: bool) {
        if !warn {
            return;
        }
        self.push_notification(
            crate::types::NotificationKind::Info,
            crate::types::NotificationPriority::High,
            EARLIER_SEND_MAY_HAVE_ARRIVED_LINE.to_string(),
            Some(session_id),
        );
    }

    /// Continue a completed/interrupted session with a follow-up query, for
    /// callers that destroy a user-typed input surface first.
    ///
    /// `Accepted`: the daemon took it. `Failed`: it was rejected (not
    /// connected, or the RPC returned an error); callers MUST restore the typed
    /// text, because the daemon's interrupt-then-wait path can legitimately
    /// time out while a provider tears down, and silently eating the user's
    /// prompt on that path is what made the failure feel like data loss.
    /// `Uncertain`: the daemon committed the attempt and cannot say whether it
    /// ran (`turn_attempt_uncertain`); the text may have been delivered, so callers
    /// must NOT restore it (restoring invites a duplicate send).
    pub async fn continue_session_outcome(
        &mut self,
        session_id: Uuid,
        query: &str,
    ) -> ContinueOutcome {
        self.continue_session_outcome_within(session_id, query, UNCERTAIN_REREAD_TIMEOUT)
            .await
    }

    /// [`Self::continue_session_outcome`], waiting at most `reread_wait` for
    /// the read that follows an uncertain attempt.
    pub(crate) async fn continue_session_outcome_within(
        &mut self,
        session_id: Uuid,
        query: &str,
        reread_wait: std::time::Duration,
    ) -> ContinueOutcome {
        if !self.poll.connected {
            self.notify_error("Not connected to daemon");
            return ContinueOutcome::Failed;
        }
        if query == "/pending" {
            match self.client.list_operator_messages(session_id).await {
                Ok(messages) => {
                    // #9439: one notice carries every line, since consecutive Info notices coalesce and would drop a pending ID.
                    self.notify(crate::ui::session::pending_command_lines(&messages).join(" | "));
                    self.operator_messages.insert(session_id, messages);
                    self.mark_dirty();
                    return ContinueOutcome::Accepted;
                }
                Err(error) => self.notify_error(format!("Pending messages unavailable: {error}")),
            }
            return ContinueOutcome::Failed;
        }
        if let Some(args) = query.strip_prefix("/pending edit ") {
            let Some((id, content)) = args.split_once(' ') else {
                self.notify_error("Use :pending edit <message-id> <new text>");
                return ContinueOutcome::Failed;
            };
            let Ok(id) = Uuid::parse_str(id) else {
                self.notify_error("Invalid pending message ID");
                return ContinueOutcome::Failed;
            };
            match self.client.edit_operator_message(id, content).await {
                Ok(message) if message.session_id == session_id => {
                    if let Ok(messages) = self.client.list_operator_messages(session_id).await {
                        self.operator_messages.insert(session_id, messages);
                    }
                    self.notify("Pending message edited");
                    self.mark_dirty();
                    return ContinueOutcome::Accepted;
                }
                Ok(_) => self.notify_error("Message belongs to another session"),
                Err(error) => self.notify_error(format!("Edit failed: {error}")),
            }
            return ContinueOutcome::Failed;
        }
        if let Some(id) = query.strip_prefix("/pending withdraw ") {
            let Ok(id) = Uuid::parse_str(id.trim()) else {
                self.notify_error("Invalid pending message ID");
                return ContinueOutcome::Failed;
            };
            match self.client.withdraw_operator_message(id).await {
                Ok(message) if message.session_id == session_id => {
                    if let Ok(messages) = self.client.list_operator_messages(session_id).await {
                        self.operator_messages.insert(session_id, messages);
                    }
                    self.notify("Pending message withdrawn");
                    self.mark_dirty();
                    return ContinueOutcome::Accepted;
                }
                Ok(_) => self.notify_error("Message belongs to another session"),
                Err(error) => self.notify_error(format!("Withdraw failed: {error}")),
            }
            return ContinueOutcome::Failed;
        }
        let busy = self.sessions.get(&session_id).is_some_and(|state| {
            matches!(
                state.session.status,
                rsi_common::types::SessionStatus::Starting
                    | rsi_common::types::SessionStatus::Running
                    | rsi_common::types::SessionStatus::WaitingApproval
            )
        });
        // A retry goes by the method whose key is still pending, not by the
        // row's status now: a continue whose reply was lost resends as a
        // continue (same key) even once the row shows Running, and a queue send
        // whose reply was lost resends as a queue send even once the row is idle.
        // Anything else goes by `busy`.
        // A send of other text takes a new key while the earlier text's key is
        // still pending (its outcome is unknown): the earlier one may have
        // arrived, whichever method this one goes by. Say so; do not block.
        // The line goes up after the queue notice on a queued send, so the
        // warning is the toast the operator sees (the newest active notice at
        // Medium priority or above wins the toast slot).
        let earlier_may_have_arrived = self.unsent_continue_keys.differs(session_id, query);
        let queue_pending = self
            .unsent_queue_keys
            .get(&session_id)
            .is_some_and(|kept| kept.text_sha256.is_of(query));
        let as_queue = if self.unsent_continue_keys.matches(session_id, query) {
            false
        } else if queue_pending {
            true
        } else {
            busy
        };
        if as_queue {
            // #5795: one key per draft across every attempt; the daemon keeps
            // one message per (session, key).
            let key = match self.unsent_queue_keys.get(&session_id) {
                Some(kept) if kept.text_sha256.is_of(query) => kept.idempotency_key,
                _ => Uuid::new_v4(),
            };
            self.unsent_queue_keys.insert(
                session_id,
                UnconfirmedSend::new(session_id, query, key, SendWay::Queue, chrono::Utc::now()),
            );
            // The key is in the state file before the send goes out.
            self.write_the_kept_send_keys();
            match self
                .client
                .queue_operator_message(session_id, query, key)
                .await
            {
                Ok(message) => {
                    self.unsent_queue_keys.remove(&session_id);
                    // The daemon answered the queued send: the operator has
                    // moved on from the earlier continue, and the warning
                    // about it was shown above, once.
                    self.unsent_continue_keys.clear(session_id);
                    self.write_the_kept_send_keys();
                    let notice = queued_message_notice(&message);
                    merge_operator_message(
                        self.operator_messages.entry(session_id).or_default(),
                        message,
                    );
                    self.notify(notice);
                    self.warn_earlier_send_may_have_arrived(session_id, earlier_may_have_arrived);
                    self.mark_dirty();
                    return ContinueOutcome::Accepted;
                }
                Err(error) => {
                    // Nothing new was accepted, so the earlier continue's key
                    // stays held whether the daemon refused this send or its
                    // reply was lost.
                    self.warn_earlier_send_may_have_arrived(session_id, earlier_may_have_arrived);
                    if super::polling::is_connection_error(&error) {
                        self.mark_transport_lost(error.to_string());
                    }
                    self.notify_error(format!("Queue failed: {error}"));
                    return ContinueOutcome::Failed;
                }
            }
        }
        self.warn_earlier_send_may_have_arrived(session_id, earlier_may_have_arrived);
        // #5801: the key is kept (in the App, which a reconnect does not
        // replace) before the send, and stays kept while the outcome is unknown:
        // a transport error, a timeout, or a send dropped mid-flight. Any
        // answer, `turn_attempt_uncertain` included, clears it: nothing resends
        // after one.
        let key = self
            .unsent_continue_keys
            .key_for(session_id, query)
            .unwrap_or_else(Uuid::new_v4);
        self.unsent_continue_keys.keep(session_id, query, key);
        // The key is in the state file before the send goes out, and the
        // file follows the store after the answer too.
        self.write_the_kept_send_keys();
        let sent = self.client.continue_session(session_id, query, key).await;
        if sent.as_ref().err().is_some_and(|e| e.outcome_unknown()) {
            self.unsent_continue_keys.trim_to_bound();
        } else {
            self.unsent_continue_keys.clear(session_id);
        }
        self.write_the_kept_send_keys();
        match sent {
            Ok(()) => {
                // Explicit continuation clears the daemon's operator pause.
                // Mirror it now rather than waiting for the per-row probe.
                self.operator_pauses
                    .insert(session_id, crate::client::OperatorPauseLevel::None);
                self.push_notification(
                    crate::types::NotificationKind::SessionResuming,
                    crate::types::NotificationPriority::Low,
                    "Session resuming...".to_string(),
                    Some(session_id),
                );

                // Optimistically update local state to Starting so loading bar appears immediately
                if let Some(state) = self.sessions.get_mut(&session_id) {
                    state.session.status = rsi_common::types::SessionStatus::Starting;
                    state.session.updated_at = chrono::Utc::now();
                    self.mark_dirty();
                }
                self.refresh_poll_fed_session_list();
                ContinueOutcome::Accepted
            }
            Err(e) if e.is_turn_attempt_uncertain() => {
                // The attempt was committed and may or may not have run. Show the
                // invocation, refresh the row from the daemon, and resend nothing.
                self.push_notification(
                    crate::types::NotificationKind::Info,
                    crate::types::NotificationPriority::High,
                    turn_attempt_uncertain_line(e.data_invocation_id()),
                    Some(session_id),
                );
                self.refresh_poll_fed_session_list();
                self.mark_dirty();
                self.reread_after_uncertain_attempt(session_id, reread_wait)
                    .await;
                // The notice sends the operator to the transcript, and the
                // poll reads only running sessions: start one read of it,
                // whatever the row read brought. Not awaited here. A read
                // already in flight is not doubled, and its answer can be
                // from before the attempt: one more read is owed when it
                // ends, however many attempts were uncertain meanwhile.
                if self.focus_fetch_inflight.contains(&session_id) {
                    self.transcript_reads_owed.insert(session_id);
                }
                self.trigger_focus_fetch_if_needed(session_id);
                ContinueOutcome::Uncertain
            }
            Err(e) => {
                if super::polling::is_connection_error(&e) {
                    self.mark_transport_lost(e.to_string());
                }
                if e.data_code() == Some(STARTUP_RECOVERY_PRESERVED) {
                    self.notify_error(STARTUP_RECOVERY_PRESERVED_LINE);
                } else if let Some(retry_after_ms) = e.reclaim_prepared_retry_ms() {
                    self.notify_error(format!(
                        "Target reclaim pending; retry continue in {} ms",
                        retry_after_ms
                    ));
                } else {
                    self.notify_error(format!("Continue failed: {}", e));
                }
                ContinueOutcome::Failed
            }
        }
    }

    /// Replace the state file of the kept keys with what the App holds now:
    /// every continue key and every queued-send key. A restart of the
    /// terminal reads them back (`kept_before_this_start`).
    fn write_the_kept_send_keys(&self) {
        let kept: Vec<UnconfirmedSend> = self
            .unsent_continue_keys
            .kept()
            .chain(self.unsent_queue_keys.values())
            .cloned()
            .collect();
        crate::state::unconfirmed_sends::save(&kept, chrono::Utc::now());
    }

    /// A turn attempt the daemon committed and could not confirm. The row is
    /// read again, since the daemon's state is what the operator acts on (the
    /// caller starts the read of the transcript after it). The
    /// Health read is made due as well: a session the daemon holds for
    /// recovery is named there and not on its row. A read that fails, or that
    /// the daemon has not answered within `wait`, changes nothing; the notice
    /// stays. A wait that ends keeps the connection, and the client discards
    /// the late answer by its id.
    async fn reread_after_uncertain_attempt(
        &mut self,
        session_id: Uuid,
        wait: std::time::Duration,
    ) {
        self.worker_pressure_next_refresh_at = std::time::Instant::now();
        let read = tokio::time::timeout(wait, self.client.get_session(session_id)).await;
        let Ok(Ok(session)) = read else {
            return;
        };
        self.upsert_session(session);
    }

    /// [`Self::continue_session_outcome`] for a caller that only asks whether
    /// the daemon accepted the continue and has no typed text to restore.
    pub async fn continue_session(&mut self, session_id: Uuid, query: &str) -> bool {
        self.continue_session_outcome(session_id, query).await == ContinueOutcome::Accepted
    }

    /// Restore a rejected continue's prompt into a session's input bar.
    ///
    /// Mirrors the existing modal-cancel transfer at `overlay/mod.rs` (extract
    /// text, then rebuild the surface with `new_insert_with_content`) so a
    /// failed continue leaves the user's prompt exactly where they typed it
    /// instead of discarding it. Left in Normal mode so the restored text is
    /// editable/resubmittable without a stray insert-mode surprise.
    ///
    /// Takes the surface's RAW lines, not the query string sent to the daemon:
    /// `content_for_send` trims trailing whitespace, so restoring from the
    /// query would drop the typed trailing blank lines and cursor context.
    pub fn restore_continue_lines(&mut self, session_id: Uuid, lines: Vec<String>) {
        if lines.iter().all(String::is_empty) {
            return;
        }
        if let Some(state) = self.sessions.get_mut(&session_id) {
            state.input_bar.surface =
                crate::input_surface::InputSurface::new_insert_with_content(lines);
            state.input_bar.surface.mode = crate::types::PopupMode::Normal;
            self.mark_dirty();
        }
    }

    /// Delete the currently selected session.
    pub async fn delete_focused_session(&mut self) {
        let session_id = match self.selected_session_id() {
            Some(id) => id,
            None => {
                self.notify("No session selected");
                return;
            }
        };

        if let Some(state) = self.sessions.get(&session_id) {
            if matches!(
                state.session.status,
                rsi_common::types::SessionStatus::Running
                    | rsi_common::types::SessionStatus::Starting
            ) {
                self.notify("Cannot delete active session. Interrupt first (x).");
                return;
            }
            if state.session.status == rsi_common::types::SessionStatus::Archived {
                self.notify("Session is already archived.");
                return;
            }
        }

        let query_preview = self
            .sessions
            .get(&session_id)
            .map(|s| {
                let q = &s.session.query;
                if q.len() > 40 {
                    format!("{}...", &q[..40])
                } else {
                    q.clone()
                }
            })
            .unwrap_or_default();

        if let Err(e) = self.client.delete_session(session_id).await {
            self.notify_error(format!("Delete failed: {}", e));
            return;
        }

        self.sessions.remove(&session_id);
        self.clean_jumplist(session_id);
        if let Some(pos) = self.session_order.iter().position(|id| *id == session_id) {
            self.session_order.remove(pos);
        }

        self.recalculate_filtered_order();
        self.reconcile_all_session_list_selections(false);

        self.forget_removed_session(session_id);
        self.notify_success(format!("Deleted: {}", query_preview));
    }

    /// Archive the currently selected session (soft delete).
    /// For active sessions: marks for auto-archive on completion.
    /// For inactive sessions: archives immediately.
    pub async fn archive_focused_session(&mut self) {
        let session_id = match self.selected_session_id() {
            Some(id) => id,
            None => {
                self.notify("No session selected");
                return;
            }
        };
        self.archive_session_by_id(session_id).await;
    }

    /// Give `session_id` a new title. The title changes on the terminal only
    /// after the daemon accepted it; a refusal shows the daemon's line and
    /// keeps the old title.
    pub async fn rename_session_by_id(&mut self, session_id: Uuid, title: String) {
        if let Err(error) = self.client.update_session_title(session_id, &title).await {
            self.notify_error(format!("Rename failed: {error}"));
            return;
        }
        if let Some(state) = self.sessions.get_mut(&session_id) {
            state.session.title = Some(title);
        }
        self.mark_dirty();
        self.notify("Title updated");
    }

    /// Archive `session_id` exactly as the session list does (#1627: the
    /// manager console reuses it for earlier seat sessions).
    pub async fn archive_session_by_id(&mut self, session_id: Uuid) {
        // For active sessions: mark for auto-archive on completion
        if let Some(state) = self.sessions.get(&session_id)
            && defers_archive(state.session.status)
        {
            let desired = !state.session.pending_archive;
            match self.client.mark_pending_archive(session_id, desired).await {
                Ok(()) => {
                    if let Some(state) = self.sessions.get_mut(&session_id) {
                        state.session.pending_archive = desired;
                    }
                    self.mark_dirty();
                    if desired {
                        self.notify_success("Will archive when complete");
                    } else {
                        self.notify_success("Auto-archive on completion cleared");
                    }
                }
                Err(e) => {
                    self.notify_error(format!("Mark pending archive failed: {}", e));
                }
            }
            return;
        }

        // For inactive sessions: archive immediately (existing behavior unchanged)
        let query_preview = self
            .sessions
            .get(&session_id)
            .map(|s| {
                let q = &s.session.query;
                if q.len() > 40 {
                    format!("{}...", &q[..40])
                } else {
                    q.clone()
                }
            })
            .unwrap_or_default();

        let archive_result = match self.client.archive_session(session_id).await {
            Ok(result) => result,
            Err(error) => {
                if let Some(cleanup) = error.archive_cleanup_error() {
                    let phase = cleanup
                        .phase
                        .map(|value| value.as_str())
                        .unwrap_or("preflight");
                    self.notify_error(format!(
                        "Archive attempt retained ({phase}/{}; archive attempt retryable={}): {}",
                        cleanup.safe_code.as_str(),
                        cleanup.retryable,
                        cleanup.next_action
                    ));
                } else {
                    self.notify_error(format!("Archive failed: {error}"));
                }
                return;
            }
        };

        self.sessions.remove(&session_id);
        self.clean_jumplist(session_id);
        if let Some(pos) = self.session_order.iter().position(|id| *id == session_id) {
            self.session_order.remove(pos);
        }

        self.recalculate_filtered_order();
        self.reconcile_all_session_list_selections(false);

        self.forget_removed_session(session_id);
        if let Some(receipt) = archive_result.receipt {
            let run = receipt.run_id.to_string();
            let oid = receipt.source_oid.as_str();
            self.notify_success(format!(
                "Archived: {} — settled run {} branch {}@{} preserved",
                query_preview,
                &run[..8],
                receipt.source_branch,
                &oid[..oid.len().min(12)]
            ));
        } else {
            self.notify_success(format!("Archived: {}", query_preview));
        }
    }

    /// Unarchive the focused session in the archive zone or detail view.
    pub async fn unarchive_focused_session(&mut self) {
        let session_id = match self.focused_pane() {
            Some(Pane::SessionDetail { session_id }) => {
                if let Some(state) = self.sessions.get(session_id) {
                    if state.session.status == rsi_common::types::SessionStatus::Archived {
                        Some(*session_id)
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
            Some(Pane::SessionList {
                active_zone: crate::types::SessionListZone::Archive,
                selected_session: Some(sid),
                ..
            }) => Some(*sid),
            _ => None,
        };

        let Some(session_id) = session_id else {
            self.notify("No archived session focused");
            return;
        };

        match self.client.unarchive_session(session_id).await {
            Ok(session) => {
                if let Some(state) = self.sessions.get_mut(&session_id) {
                    state.session.status = rsi_common::types::SessionStatus::Completed;
                }
                if !self.session_order.contains(&session_id) {
                    self.session_order.push(session_id);
                }
                // Remove from archive order
                self.filtered_archived_order.retain(|id| *id != session_id);
                self.recalculate_filtered_order();
                self.reconcile_all_session_list_selections(false);

                let query_preview = if session.query.len() > 30 {
                    format!("{}...", &session.query[..30])
                } else {
                    session.query.clone()
                };
                self.notify_success(format!("Unarchived: {}", query_preview));
            }
            Err(e) => {
                self.notify_error(format!("Unarchive failed: {}", e));
            }
        }
    }

    /// Refresh the archived sessions list from the daemon.
    pub async fn refresh_archived_sessions(&mut self) {
        let project_id = self.current_project_id;
        match self.client.list_archived_sessions(project_id).await {
            Ok(sessions) => {
                let mut order = Vec::with_capacity(sessions.len());
                for session in sessions {
                    let id = session.id;
                    order.push(id);
                    self.sessions
                        .entry(id)
                        .or_insert_with(|| crate::types::SessionState::new(session));
                }
                self.filtered_archived_order = order;
            }
            Err(e) => {
                self.notify_error(format!("Failed to load archives: {}", e));
            }
        }
    }

    /// Toggle pin state of the currently selected session. In session detail the
    /// target is the selected list row, like the other lifecycle toggles.
    pub async fn toggle_pin_focused_session(&mut self) {
        let session_id = match self.selected_session_id_for_lifecycle_action() {
            Some(id) => id,
            None => {
                self.notify("No session selected");
                return;
            }
        };

        match self.client.toggle_pin(session_id).await {
            Ok(pinned_at) => {
                if let Some(state) = self.sessions.get_mut(&session_id) {
                    state.session.pinned_at = pinned_at.as_ref().and_then(|s| {
                        chrono::DateTime::parse_from_rfc3339(s)
                            .ok()
                            .map(|dt| dt.with_timezone(&chrono::Utc))
                    });
                }
                self.sort_sessions(false);
                let msg = if pinned_at.is_some() {
                    "Session pinned"
                } else {
                    "Session unpinned"
                };
                self.notify_success(msg);
            }
            Err(e) => {
                self.notify_error(format!("Pin failed: {}", e));
            }
        }
    }

    /// Toggle auto-rotation disabled state on the currently selected session.
    /// In session detail the target is the selected session-list row, like the
    /// other lifecycle actions, not the session the detail pane displays.
    pub async fn toggle_rotation_disabled_focused_session(&mut self) {
        let session_id = match self.selected_session_id_for_lifecycle_action() {
            Some(id) => id,
            None => {
                self.notify("No session selected");
                return;
            }
        };

        match self.client.toggle_rotation_disabled(session_id).await {
            Ok(rotation_disabled_at) => {
                if let Some(state) = self.sessions.get_mut(&session_id) {
                    state.session.rotation_disabled_at =
                        rotation_disabled_at.as_ref().and_then(|s| {
                            chrono::DateTime::parse_from_rfc3339(s)
                                .ok()
                                .map(|dt| dt.with_timezone(&chrono::Utc))
                        });
                }
                let msg = if rotation_disabled_at.is_some() {
                    "Auto-rotation disabled"
                } else {
                    "Auto-rotation enabled"
                };
                self.notify_success(msg);
            }
            Err(e) => {
                self.notify_error(format!("Toggle rotation failed: {}", e));
            }
        }
    }

    /// Reassign the focused session to a different project.
    pub async fn reassign_session_project(
        &mut self,
        session_id: uuid::Uuid,
        project_id: Option<uuid::Uuid>,
    ) {
        match self
            .client
            .update_session_project(session_id, project_id)
            .await
        {
            Ok(()) => {
                if let Some(state) = self.sessions.get_mut(&session_id) {
                    state.session.project_id = project_id;
                }
                self.sort_sessions(false);
                let msg = match project_id {
                    Some(pid) => {
                        let name = self
                            .projects
                            .iter()
                            .find(|p| p.id == pid)
                            .map(|p| p.name.as_str())
                            .unwrap_or("unknown");
                        format!("Session → {}", name)
                    }
                    None => "Session unassigned".to_string(),
                };
                self.notify_success(msg);
            }
            Err(e) => {
                self.notify_error(format!("Reassign failed: {}", e));
            }
        }
    }

    /// Manually trigger context rotation on the focused session.
    pub async fn rotate_focused_session(&mut self) {
        let session_id = match self.focused_pane().cloned() {
            Some(Pane::SessionDetail { session_id }) => Some(session_id),
            _ => self.selected_session_id(),
        };

        if let Some(sid) = session_id {
            if let Some(state) = self.sessions.get(&sid) {
                use rsi_common::types::SessionStatus;
                if !matches!(
                    state.session.status,
                    SessionStatus::Running
                        | SessionStatus::Completed
                        | SessionStatus::Interrupted
                        | SessionStatus::Failed
                ) {
                    self.notify("Can only rotate running or stopped sessions");
                    return;
                }
            }
            if let Err(e) = self.client.rotate_session(sid).await {
                self.notify_error(format!("Rotate failed: {}", e));
            }
        } else {
            self.notify("No session selected");
        }
    }

    fn confirm_rotation_abandon(
        &mut self,
        session_id: Uuid,
        target: Option<String>,
        now: std::time::Instant,
    ) -> bool {
        let confirmed =
            self.abandon_rotation_confirmation
                .as_ref()
                .is_some_and(|(id, pending, at)| {
                    *id == session_id
                        && *pending == target
                        && now.duration_since(*at) < std::time::Duration::from_secs(10)
                });
        self.abandon_rotation_confirmation = if confirmed {
            None
        } else {
            Some((session_id, target, now))
        };
        confirmed
    }

    /// #1176: abandon the selected session's blocked rotation to a fresh
    /// replacement. The first call asks for confirmation; the same command for
    /// the same session within 10 seconds sends it.
    pub async fn abandon_focused_rotation(&mut self, target: Option<String>) {
        let session_id = match self.focused_pane().cloned() {
            Some(Pane::SessionDetail { session_id }) => Some(session_id),
            _ => self.selected_session_id(),
        };
        let Some(session_id) = session_id else {
            self.notify("No session selected");
            return;
        };
        let (provider, model) = match crate::commands::parse_abandon_target(target.as_deref()) {
            Ok(parsed) => parsed,
            Err(message) => {
                self.notify_error(message);
                return;
            }
        };
        if !self.confirm_rotation_abandon(session_id, target, std::time::Instant::now()) {
            self.notify("Abandon moves this blocked rotation's sandbox and seat to a fresh replacement session. Run the same :rotation-abandon again within 10 seconds to confirm.");
            return;
        }
        let params = rsi_common::rpc::AbandonBlockedRotationParams {
            session_id,
            provider,
            model,
            idempotency_key: uuid::Uuid::new_v4().to_string(),
        };
        match self.client.abandon_blocked_rotation(params).await {
            Ok(receipt) => self.notify(format!(
                "Rotation {} abandoned: the replacement rotates from {}",
                receipt.rotation_id, receipt.holder_id
            )),
            Err(error) => self.notify_error(format!("Abandon failed: {error}")),
        }
    }

    /// Interrupt the selected session, including the selected list row in detail view.
    pub async fn interrupt_focused_session(&mut self, hard: bool) {
        if let Some(session_id) = self.selected_session_id_for_lifecycle_action() {
            self.interrupt_session_by_id(session_id, hard).await;
        }
    }

    /// Halt `session_id` as the session list's `x` / `X` do (#1627: the
    /// manager console reuses it for seat rows).
    pub async fn interrupt_session_by_id(&mut self, session_id: Uuid, hard: bool) {
        {
            if hard {
                let confirmed = self.interrupt_now_confirmation.is_some_and(|(id, at)| {
                    id == session_id && at.elapsed() < std::time::Duration::from_secs(5)
                });
                if !confirmed {
                    self.interrupt_now_confirmation = Some((session_id, std::time::Instant::now()));
                    self.notify("INTERRUPT NOW cancels the active turn. Press the interrupt key again within 5 seconds to confirm.");
                    return;
                }
                self.interrupt_now_confirmation = None;
            }
            let result = if hard {
                self.client.interrupt_session_now(session_id).await
            } else {
                self.client
                    .interrupt_session_with_pause(session_id, false)
                    .await
            };
            match result {
                Ok(()) => {
                    self.operator_pauses
                        .insert(session_id, interrupt_pause_level(hard));
                    self.needs_redraw = true;
                    self.reread_health_for_recovered(session_id);
                }
                Err(e) => self.show_interrupt_error(session_id, hard, &e).await,
            }
        }
    }

    /// An interrupt the daemon confirmed settles a session it had preserved at
    /// start-up. Its mark follows Health alone, so that read is made due now
    /// instead of at its next interval.
    fn reread_health_for_recovered(&mut self, session_id: Uuid) {
        if !self.startup_preserved_sessions.contains_key(&session_id) {
            return;
        }
        self.worker_pressure_next_refresh_at = std::time::Instant::now();
    }

    /// An interrupt the daemon refused. A structured refusal (`data.code`)
    /// says whether the pause was written and whether the stop is confirmed:
    /// the local pause follows `data.pause_recorded` and nothing else, and the
    /// row is read again because the daemon's state is what the operator needs.
    async fn show_interrupt_error(
        &mut self,
        session_id: Uuid,
        hard: bool,
        error: &crate::client::ClientError,
    ) {
        let Some(refusal) = interrupt_refusal(error) else {
            self.notify_error(format!("Interrupt failed: {error}"));
            return;
        };
        if refusal.pause_recorded {
            self.operator_pauses
                .insert(session_id, interrupt_pause_level(hard));
        }
        self.notify_error(refusal.line);
        self.needs_redraw = true;
        let Ok(session) = self.client.get_session(session_id).await else {
            return;
        };
        self.upsert_session(session);
    }

    /// Change the focused session's operator pause marker through the
    /// operator-only RPC, then immediately update its visible row.
    pub async fn set_focused_operator_pause(&mut self, level: crate::client::OperatorPauseLevel) {
        let Some(session_id) = self.selected_session_id() else {
            self.notify("No session selected");
            return;
        };
        let info = match self.client.get_operator_pause_info(session_id).await {
            Ok(info) => info,
            Err(error) => {
                self.notify_error(format!("Pause read failed: {error}"));
                return;
            }
        };
        let current = info.pause_level;
        if current == crate::client::OperatorPauseLevel::None {
            self.notify("Selected session has no operator pause marker");
            return;
        }
        if level == crate::client::OperatorPauseLevel::Soft
            && current != crate::client::OperatorPauseLevel::Hard
        {
            self.notify("Selected session is already SOFT paused");
            return;
        }
        if level == crate::client::OperatorPauseLevel::None {
            // Clearing releases a held hand-off, so ask once (like INTERRUPT NOW).
            let confirmed = self.clear_pause_confirmation.is_some_and(|(id, at)| {
                id == session_id && at.elapsed() < std::time::Duration::from_secs(5)
            });
            if !confirmed {
                self.clear_pause_confirmation = Some((session_id, std::time::Instant::now()));
                self.operator_pause_info.insert(session_id, info.clone());
                self.notify(format!(
                    "{}. Press the clear key again within 5 seconds to clear it.",
                    info.describe(chrono::Utc::now())
                ));
                return;
            }
            self.clear_pause_confirmation = None;
        }
        match self.client.set_operator_pause(session_id, level).await {
            Ok((effective, updated)) => {
                for row in [session_id, effective] {
                    self.operator_pauses.insert(row, updated);
                    self.operator_pause_info
                        .insert(row, crate::client::OperatorPauseInfo::level_only(updated));
                }
                self.needs_redraw = true;
                self.notify(match updated {
                    crate::client::OperatorPauseLevel::None => "Operator pause cleared",
                    crate::client::OperatorPauseLevel::Soft => "Operator pause downgraded to SOFT",
                    crate::client::OperatorPauseLevel::Hard => "Operator pause is HARD",
                });
            }
            Err(error) => self.notify_error(format!("Pause change failed: {error}")),
        }
    }
}

/// Whether Archive on a session in this status marks it to archive when it finishes
/// (`MarkPendingArchive`) instead of sending `ArchiveSession`. rsid refuses `ArchiveSession`
/// for any session it still holds as active, which includes `WaitingApproval` (parked on a
/// question or approval, process still live), and its finalizer honours the pending mark
/// whatever status the session ends from (local #315).
pub(crate) fn defers_archive(status: rsi_common::types::SessionStatus) -> bool {
    use rsi_common::types::SessionStatus;
    matches!(
        status,
        SessionStatus::Starting | SessionStatus::Running | SessionStatus::WaitingApproval
    )
}

#[cfg(test)]
mod tests {
    use super::{
        App, command_frontmatter_model_conflict, command_frontmatter_model_conflict_beside,
        defers_archive,
    };
    use crate::{client::DaemonClient, settings::CustomProviderEntry};
    use rsi_common::types::SessionProvider;
    use std::fs;
    use std::path::PathBuf;
    use tempfile::tempdir;
    use uuid::Uuid;

    #[test]
    fn the_uncertain_line_names_the_first_eight_hex_of_the_invocation() {
        let invocation: Uuid = "0123abcd-4567-89ef-0123-456789abcdef".parse().unwrap();
        assert_eq!(
            super::turn_attempt_uncertain_line(Some(invocation)),
            "Attempt recorded; delivery unknown (invocation 0123abcd). Check the transcript before sending again."
        );
        assert_eq!(
            super::turn_attempt_uncertain_line(None),
            "Attempt recorded; delivery unknown. Check the transcript before sending again."
        );
    }

    #[test]
    fn a_confirmed_interrupt_of_a_preserved_session_makes_the_health_read_due() {
        let mut app = App::new(DaemonClient::new(PathBuf::from("/nonexistent/daemon.sock")));
        let later = std::time::Instant::now() + std::time::Duration::from_secs(600);
        let session_id = Uuid::new_v4();

        app.worker_pressure_next_refresh_at = later;
        app.reread_health_for_recovered(session_id);
        assert_eq!(app.worker_pressure_next_refresh_at, later);

        app.startup_preserved_sessions
            .insert(session_id, "scope unproven".to_string());
        app.reread_health_for_recovered(session_id);
        assert!(app.worker_pressure_next_refresh_at <= std::time::Instant::now());
        assert!(
            app.startup_preserved_sessions.contains_key(&session_id),
            "the mark follows the next Health answer, not the interrupt"
        );
    }

    #[test]
    fn only_a_failed_continue_gives_the_prompt_back() {
        use super::ContinueOutcome::*;
        assert!(Accepted.keeps_prompt_cleared());
        assert!(Uncertain.keeps_prompt_cleared());
        assert!(!Failed.keeps_prompt_cleared());
    }

    #[test]
    fn archive_defers_for_every_status_rsid_still_holds_as_active() {
        use rsi_common::types::SessionStatus::*;
        for status in [Starting, Running, WaitingApproval] {
            assert!(
                defers_archive(status),
                "{status:?} defers to MarkPendingArchive"
            );
        }
        for status in [Completed, Failed, Interrupted, Archived, Deleted] {
            assert!(!defers_archive(status), "{status:?} archives at once");
        }
    }

    #[test]
    fn abandon_confirmation_requires_the_same_session_command_within_ten_seconds() {
        let mut app = App::new(DaemonClient::new(PathBuf::from("/tmp/rsi-test.sock")));
        let session = Uuid::new_v4();
        let target = Some("codex/gpt-6-astra".to_string());
        let now = std::time::Instant::now();
        assert!(!app.confirm_rotation_abandon(session, target.clone(), now));
        assert!(!app.confirm_rotation_abandon(Uuid::new_v4(), target.clone(), now));
        assert!(!app.confirm_rotation_abandon(session, target.clone(), now));
        assert!(!app.confirm_rotation_abandon(session, None, now));
        assert!(!app.confirm_rotation_abandon(session, target.clone(), now));
        assert!(!app.confirm_rotation_abandon(
            session,
            target.clone(),
            now + std::time::Duration::from_secs(10)
        ));
        assert!(app.confirm_rotation_abandon(
            session,
            target.clone(),
            now + std::time::Duration::from_secs(19)
        ));
        assert!(app.abandon_rotation_confirmation.is_none());
        assert!(!app.confirm_rotation_abandon(
            session,
            target,
            now + std::time::Duration::from_secs(19)
        ));
    }

    #[test]
    fn modal_custom_provider_overrides_global_custom_provider() {
        let mut app = App::new(DaemonClient::new(PathBuf::from("/tmp/rsi-test.sock")));
        app.settings.custom_providers = vec![
            CustomProviderEntry {
                id: Uuid::new_v4(),
                name: "Global custom".to_string(),
                base_url: "https://global.example/v1".to_string(),
                api_key_set: true,
                api_key_fingerprint: None,
                disable_deferred_tool_loading: false,
                default_model: "global-model".to_string(),
            },
            CustomProviderEntry {
                id: Uuid::new_v4(),
                name: "Modal custom".to_string(),
                base_url: "https://modal.example/v1".to_string(),
                api_key_set: true,
                api_key_fingerprint: None,
                disable_deferred_tool_loading: false,
                default_model: "modal-model".to_string(),
            },
        ];
        app.custom_provider_index = Some(0);

        let selected = app
            .custom_provider_for_modal_launch(Some(SessionProvider::Local), Some(1))
            .expect("modal selection should resolve its custom provider");
        assert_eq!(selected.name, "Modal custom");

        assert!(
            app.custom_provider_for_modal_launch(Some(SessionProvider::Claude), None)
                .is_none()
        );
    }

    #[test]
    fn warns_when_slash_command_declares_different_claude_family() {
        let temp = tempdir().unwrap();
        let commands_dir = temp.path().join(".claude").join("commands");
        fs::create_dir_all(&commands_dir).unwrap();
        fs::write(
            commands_dir.join("master_orchestrate.md"),
            "---\nmodel: opus\n---\n# Body\n",
        )
        .unwrap();

        let warning = command_frontmatter_model_conflict(
            "/master_orchestrate thoughts/shared/orchestration/board.md",
            Some(temp.path()),
            SessionProvider::Claude,
            Some("claude-fable-5-1"),
        );

        assert!(
            warning.is_some(),
            "expected a warning when command frontmatter and selected model disagree"
        );
        let message = warning.unwrap();
        assert!(message.contains("/master_orchestrate"));
        assert!(message.contains("model opus"));
        assert!(message.contains("Fable 5.1"));
    }

    #[test]
    fn no_warning_when_selected_model_matches_command_family() {
        let temp = tempdir().unwrap();
        let commands_dir = temp.path().join(".claude").join("commands");
        fs::create_dir_all(&commands_dir).unwrap();
        fs::write(
            commands_dir.join("master_orchestrate.md"),
            "---\nmodel: opus\n---\n# Body\n",
        )
        .unwrap();

        let warning = command_frontmatter_model_conflict(
            "/master_orchestrate thoughts/shared/orchestration/board.md",
            Some(temp.path()),
            SessionProvider::Claude,
            Some("claude-opus-4-8"),
        );

        assert!(warning.is_none());
    }

    #[test]
    fn a_command_file_inside_the_old_property_is_not_read() {
        use rsi_common::identity::old_harness::Property;
        let temp = tempfile::Builder::new()
            .prefix("seed-cwd-scan-")
            .tempdir_in("/tmp")
            .unwrap();
        let commands_dir = temp.path().join(".claude").join("commands");
        fs::create_dir_all(&commands_dir).unwrap();
        fs::write(
            commands_dir.join("master_orchestrate.md"),
            "---\nmodel: opus\n---\n# Body\n",
        )
        .unwrap();
        let ask = |property: &Property| {
            command_frontmatter_model_conflict_beside(
                "/master_orchestrate board.md",
                Some(temp.path()),
                SessionProvider::Claude,
                Some("claude-fable-5-1"),
                property,
            )
        };

        assert!(ask(&Property::none()).is_some());
        assert!(ask(&Property::none().with_root(temp.path())).is_none());
    }
}
