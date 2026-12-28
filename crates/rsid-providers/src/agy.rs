use crate::claude::{LaunchConfig, StreamEvent};
use crate::error::{DaemonError, Result};
use rsid_core::process_control::{
    BoundedLineError, BoundedLines, CaptureLimits, PROVIDER_MAX_LINE_BYTES, ProcessContainment,
    capture_bounded, configure_tokio_process_group,
};
use rsid_store::model_control::CliExecutionCapability;
use rsid_store::model_control::registry::RuntimeExecutionRoute;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::process::Command;
use tokio::sync::mpsc;

pub mod stream;

/// Wraps a running Antigravity CLI (`agy`) process.
pub type AgyProcess = crate::claude::CliTurnProcess;

/// #7473: the flags every launch passes (agy 1.5.x print mode). The startup
/// probe refuses a CLI whose `--help` lacks one, naming it.
pub const AGY_REQUIRED_FLAGS: &[&str] = &[
    "--output-format",
    "--input-format",
    "--dangerously-skip-permissions",
    "--print-timeout",
    "--model",
    "--effort",
    "--conversation",
];
/// The stable code of a refused launch on an incompatible agy CLI.
pub const AGY_CLI_UNSUPPORTED: &str = "agy_cli_unsupported";

pub(crate) fn effort_in_model_id(model: &str) -> Option<&'static str> {
    rsi_common::model_utils::antigravity_model_effort(model)
}

/// #8786: a model id that encodes its effort travels without `--effort`, which agy refuses beside it.
pub(crate) fn launch_effort<'a>(model: Option<&str>, effort: Option<&'a str>) -> Option<&'a str> {
    effort.filter(|_| model.and_then(effort_in_model_id).is_none())
}

/// Client for interacting with the Antigravity CLI.
#[derive(Clone)]
pub struct AgyClient {
    binary_path: PathBuf,
    runtime_config: Option<std::sync::Arc<crate::config::RuntimeConfig>>,
}

/// The models `agy models` listed on 2026-11-20 (agy 1.5.13), Gemini only;
/// used when the live listing fails.
pub(crate) const FALLBACK_MODELS: &[(&str, &str)] = &[
    ("gemini-3.8-flash-low", "Gemini 3.8 Flash (Low)"),
    ("gemini-3.8-flash-medium", "Gemini 3.8 Flash (Medium)"),
    ("gemini-3.8-flash-high", "Gemini 3.8 Flash (High)"),
    ("gemini-4-neon-low", "Gemini 4 Neon (Low)"),
    ("gemini-4-neon-medium", "Gemini 4 Neon (Medium)"),
    ("gemini-4-neon-high", "Gemini 4 Neon (High)"),
    ("gemini-4-neon-xhigh", "Gemini 4 Neon (XHigh)"),
    ("gemini-4-argon-low", "Gemini 4 Argon (Low)"),
    ("gemini-4-argon-medium", "Gemini 4 Argon (Medium)"),
    ("gemini-4-argon-high", "Gemini 4 Argon (High)"),
    ("gemini-4-hydrogen-low", "Gemini 4 Hydrogen (Low)"),
    ("gemini-4-hydrogen-medium", "Gemini 4 Hydrogen (Medium)"),
    ("gemini-4-hydrogen-high", "Gemini 4 Hydrogen (High)"),
    ("gemini-4-hydrogen-xhigh", "Gemini 4 Hydrogen (XHigh)"),
    ("gpt-oss-120b-medium", "GPT-OSS 120B (Medium)"),
];

/// The bundled Antigravity menu, in picker order, without probing the CLI.
#[must_use]
pub fn fallback_models() -> Vec<(String, String)> {
    FALLBACK_MODELS
        .iter()
        .map(|&(id, name)| (id.to_owned(), name.to_owned()))
        .collect()
}

#[test]
fn fallback_models_preserves_bundled_order() {
    let models = fallback_models();
    let pairs: Vec<_> = models
        .iter()
        .map(|(id, name)| (id.as_str(), name.as_str()))
        .collect();
    assert_eq!(pairs, FALLBACK_MODELS);
}

/// Parse `agy models` output (`<id>\t<display name>` per line). Antigravity is
/// Gemini-only for this deployment: Claude models the CLI reports are dropped.
pub(crate) fn parse_models(stdout: &str) -> Vec<(String, String)> {
    stdout
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .map(|(id, name)| (id.trim(), name.trim()))
        .filter(|(id, _)| !id.is_empty() && !id.contains(' ') && !id.starts_with("claude-"))
        .map(|(id, name)| (id.to_string(), name.to_string()))
        .collect()
}

/// #9599: Resolved Antigravity system prompt plus optional Seed home when grown instructions are active.
pub(crate) struct AgySystemPromptPlan {
    pub(crate) prompt: String,
    pub(crate) grown_seed_home: Option<PathBuf>,
}

/// #9599: resolve effective Antigravity system prompt, prepending deterministic
/// local grown instructions on tokenless Seed launches and failing closed on tamper.
pub(crate) fn agy_launch_system_prompt_plan(
    config: &LaunchConfig,
) -> Result<Option<AgySystemPromptPlan>> {
    let grown = rsid_ops::seed_instructions::for_tokenless_seed_launch(config)?;
    let Some(prompt) = rsid_ops::seed_instructions::merge_system_prompt(
        grown.as_ref(),
        config.system_prompt.as_deref(),
    ) else {
        return Ok(None);
    };
    let grown_seed_home =
        grown.map(|_| rsid_ops::seed_instructions::resolve_seed_home_for_launch(config));
    Ok(Some(AgySystemPromptPlan {
        prompt,
        grown_seed_home,
    }))
}

#[cfg(test)]
pub(crate) fn agy_launch_system_prompt(config: &LaunchConfig) -> Result<Option<String>> {
    Ok(agy_launch_system_prompt_plan(config)?.map(|plan| plan.prompt))
}

/// The one stdin line that carries the prompt (`--input-format stream-json`).
/// The prompt never travels in argv, so its size never fails `execve`.
pub(crate) fn stdin_payload(query: &str) -> String {
    let message = serde_json::json!({"event": "user", "message": {"content": query}});
    format!("{message}\n")
}

/// Required flags absent from `help` (agy's `--help` text).
pub(crate) fn missing_flags(help: &str) -> Vec<&'static str> {
    AGY_REQUIRED_FLAGS
        .iter()
        .copied()
        .filter(|flag| !help.split_whitespace().any(|token| token == *flag))
        .collect()
}

/// #7473: probe the CLI's flags once per binary identity (path, size, mtime),
/// so a changed agy refuses with a typed error naming the flag instead of
/// exiting 2 on an unknown flag.
fn probe_cli_flags(binary: &Path) -> Result<()> {
    type Verdicts =
        std::collections::BTreeMap<(PathBuf, u64, Option<std::time::SystemTime>), Option<String>>;
    static VERDICTS: std::sync::Mutex<Verdicts> = std::sync::Mutex::new(Verdicts::new());
    let metadata = std::fs::metadata(binary)?;
    let key = (
        binary.to_path_buf(),
        metadata.len(),
        metadata.modified().ok(),
    );
    if let Some(verdict) = VERDICTS.lock().unwrap().get(&key) {
        return verdict
            .clone()
            .map_or(Ok(()), |error| Err(DaemonError::Process(error)));
    }
    let refusal = match probe_cli_help(binary) {
        Ok(help) => {
            let missing = missing_flags(&help);
            (!missing.is_empty()).then(|| {
                format!(
                    "{AGY_CLI_UNSUPPORTED}: missing_flag={}: the installed agy CLI ({}) lacks \
                     flags RSI's adapter passes; it needs agy 1.5.x print mode with stream-json",
                    missing.join(","),
                    binary.display()
                )
            })
        }
        Err(error) => Some(format!("{AGY_CLI_UNSUPPORTED}: probe_failed: {error}")),
    };
    VERDICTS.lock().unwrap().insert(key, refusal.clone());
    refusal.map_or(Ok(()), |error| Err(DaemonError::Process(error)))
}

/// Run `agy --help` (a local usage print: no model turn, no network) with a
/// five-second bound and return its combined output.
fn probe_cli_help(binary: &Path) -> std::result::Result<String, String> {
    use std::io::Read;
    let mut command = std::process::Command::new(binary);
    command
        .arg("--help")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env(
            rsi_common::identity::ENV_PROCESS_OWNERSHIP_NAMESPACE,
            rsi_common::identity::process_ownership_namespace(),
        );
    crate::vault::scrub_std_credential_env(&mut command);
    let mut child = command.spawn().map_err(|error| error.to_string())?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while child
        .try_wait()
        .map_err(|error| error.to_string())?
        .is_none()
    {
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err("agy --help did not exit within 5 s".into());
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let mut help = String::new();
    for pipe in [
        child.stdout.take().map(|p| Box::new(p) as Box<dyn Read>),
        child.stderr.take().map(|p| Box::new(p) as Box<dyn Read>),
    ]
    .into_iter()
    .flatten()
    {
        let _ = pipe.take(1 << 20).read_to_string(&mut help);
    }
    Ok(help)
}

impl AgyClient {
    /// Create a new client, finding the Antigravity binary in PATH.
    pub fn new() -> Result<Self> {
        let binary_path =
            crate::provider_cli::resolve_any(&["agy", "antigravity", "antigravity-cli"])
                .ok_or(DaemonError::AgyBinaryNotFound)?;
        tracing::info!(path = %binary_path.display(), "Found Antigravity binary");
        Ok(Self {
            binary_path,
            runtime_config: None,
        })
    }

    pub fn with_runtime_config(
        mut self,
        runtime: std::sync::Arc<crate::config::RuntimeConfig>,
    ) -> Self {
        self.runtime_config = Some(runtime);
        self
    }

    #[cfg(any(test, feature = "test-seam"))]
    pub fn with_path_for_test(
        binary_path: PathBuf,
        runtime: std::sync::Arc<crate::config::RuntimeConfig>,
    ) -> Self {
        Self {
            binary_path,
            runtime_config: Some(runtime),
        }
    }

    /// Check if the Antigravity binary is available without creating a client.
    pub fn is_available() -> bool {
        crate::provider_cli::resolve_any(&["agy", "antigravity", "antigravity-cli"]).is_some()
    }

    /// Discover available models with `agy models`; the static list when the
    /// listing fails or is empty.
    pub async fn discover_models(&self) -> Vec<(String, String)> {
        let mut command = Command::new(&self.binary_path);
        command.arg("models").stdin(Stdio::null()).env(
            rsi_common::identity::ENV_PROCESS_OWNERSHIP_NAMESPACE,
            rsi_common::identity::process_ownership_namespace(),
        );
        crate::vault::scrub_credential_env(&mut command);
        let mut models = Vec::new();
        if let Ok(out) = capture_bounded(
            command,
            CaptureLimits::catalog(),
            &tokio_util::sync::CancellationToken::new(),
        )
        .await
            && out.status.success()
        {
            models = parse_models(&String::from_utf8_lossy(&out.stdout));
        }
        if models.is_empty() {
            return FALLBACK_MODELS
                .iter()
                .map(|(id, name)| (id.to_string(), name.to_string()))
                .collect();
        }
        models
    }

    /// Launch a new Antigravity session.
    /// Returns the process handle and the event receiver.
    pub fn launch(
        &self,
        config: &LaunchConfig,
        execution: CliExecutionCapability,
    ) -> Result<(AgyProcess, mpsc::Receiver<StreamEvent>)> {
        self.launch_inner(config, execution, None)
    }

    pub fn launch_inner(
        &self,
        config: &LaunchConfig,
        execution: CliExecutionCapability,
        shim_override: Option<&Path>,
    ) -> Result<(AgyProcess, mpsc::Receiver<StreamEvent>)> {
        if config.effort.as_deref().is_some_and(|effort| {
            !rsi_common::model_utils::ANTIGRAVITY_MODEL_EFFORTS.contains(&effort)
        }) {
            return Err(DaemonError::InvalidParam(
                "Antigravity effort must be low, medium, high, xhigh, or max".to_string(),
            ));
        }
        probe_cli_flags(&self.binary_path)?;

        let invocation_id = execution.invocation_id();
        let mut cmd = Command::new(&self.binary_path);
        // #7473: agy 1.5.x print mode. The prompt is one stream-json message
        // on stdin (`-p` would take the next argument as its prompt), and the
        // conversation id comes from the stream's `init` event.
        cmd.args([
            "--output-format",
            "stream-json",
            "--input-format",
            "stream-json",
            "--dangerously-skip-permissions",
            "--print-timeout",
            "60m",
        ]);
        let profile_spec = rsi_common::session_profile::profile_spec(
            rsi_common::types::SessionProvider::Antigravity,
            config.session_profile,
        );
        if profile_spec.trim_optional_tools {
            cmd.arg("--disable-slash-commands");
        }
        if let Some(model) = &config.model {
            cmd.args([format!("--model={model}")]);
        }
        if let Some(effort) = launch_effort(config.model.as_deref(), config.effort.as_deref()) {
            cmd.args([format!("--effort={effort}")]);
        }
        if let Some(resume_id) = &config.resume_session_id {
            cmd.args([format!("--conversation={resume_id}")]);
        }

        // Set working directory
        if let Some(dir) = &config.working_dir {
            cmd.current_dir(dir);
        }

        crate::claude::stamp_execution_environment(&mut cmd, config, invocation_id)?;
        let payload = stdin_payload(&config.query);

        // #8895: off and probe change nothing; enforce confines the launch on its own per-sandbox HOME.
        let fence = crate::worker_isolation::plan(
            crate::worker_isolation::FenceProvider::AgyCli,
            config,
            &self.binary_path,
            &mut cmd,
        )?;

        // System prompt injection via temp file + GEMINI_SYSTEM_MD env var.
        // Antigravity has no --system-prompt flag; we write to .gemini/system.md in the
        // working directory and point GEMINI_SYSTEM_MD at it.
        // #9599: deliver deterministic local grown instructions for tokenless Seed launches.
        if let Some(plan) = agy_launch_system_prompt_plan(config)?
            && !fence.place_agy_system_prompt(&mut cmd, &plan.prompt)?
        {
            if let Some(seed_home) = plan.grown_seed_home.as_deref() {
                // #9599: under isolation off/probe, place grown prompts in private 0700/0600
                // #9599: no-follow storage under `<seed_home>/grown/runtime/` without touching working_dir.
                let runtime_path = rsid_ops::seed_instructions::write_agy_runtime_system_prompt(
                    seed_home,
                    invocation_id,
                    &plan.prompt,
                )?;
                cmd.env("GEMINI_SYSTEM_MD", &runtime_path);
            } else if let Some(dir) = &config.working_dir {
                let system_md_path = dir.join(".gemini").join("system.md");
                if let Some(parent) = system_md_path.parent()
                    && std::fs::create_dir_all(parent).is_ok()
                    && std::fs::write(&system_md_path, &plan.prompt).is_ok()
                {
                    cmd.env("GEMINI_SYSTEM_MD", &system_md_path);
                }
            }
        }
        let detached = if let Some(shim) = crate::claude::turn_spool::available_shim(
            config,
            self.runtime_config.as_deref(),
            shim_override,
        ) {
            let (wrapped, turn) = crate::claude::turn_spool::prepare_command(
                &cmd,
                config,
                invocation_id,
                &shim,
                crate::claude::turn_spool::TurnOutput::Antigravity {},
                Some(payload.as_bytes()),
                &fence,
            )?;
            cmd = wrapped;
            Some(turn)
        } else {
            cmd =
                rsid_ops::process_scope::ScopedWorkerCommand::wrap_unspawned(&cmd, invocation_id)?;
            fence.apply(&mut cmd, None)?;
            cmd.stdin(Stdio::piped());
            cmd.stdout(Stdio::piped());
            cmd.stderr(Stdio::null());
            configure_tokio_process_group(&mut cmd, ProcessContainment::Group)?;
            None
        };

        let scope = rsid_ops::process_scope::command_scope(&cmd);
        let sweep = rsid_ops::process_scope::arm_descendant_sweep(&mut cmd);
        let mut child = execution
            .bind_command(RuntimeExecutionRoute::AntigravityCli, cmd)
            .spawn()?;
        let stop = rsid_core::process_control::WorkerStopHandle::new(child.id(), scope)
            .with_escape_sweep(sweep.clone());
        if let Some(mut turn) = detached {
            turn.set_escape_sweep(sweep);
            return Ok(turn.into_process(child));
        }
        let (prompt_transport, writer_rx) =
            crate::prompt_transport::spawn_stdin(child.stdin.take(), payload.into_bytes(), true);
        let writer_proof = prompt_transport.clone();
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| DaemonError::Process("Failed to capture stdout".to_string()))?;

        let (event_tx, event_rx) = mpsc::channel(100);
        let reader_stop = stop.clone();
        tokio::spawn(async move {
            let mut lines = BoundedLines::new(stdout, PROVIDER_MAX_LINE_BYTES);
            let mut decoder = stream::AgyStreamDecoder::default();
            loop {
                let event = match lines.next_line().await {
                    Ok(Some(line)) if line.trim().is_empty() => continue,
                    Ok(Some(line)) => stream::raw_event(line.trim_end_matches('\r')),
                    Ok(None) => break,
                    Err(BoundedLineError::Exceeded { limit }) => {
                        if let Err(error) = lines.drain_oversized_line().await {
                            let _ = reader_stop.terminate("provider pipe read failed");
                            let _ = event_tx.try_send(read_error(error.to_string()));
                            return;
                        }
                        crate::provider::stdout_line_truncated_event(limit)
                    }
                    Err(error) => {
                        let _ = reader_stop.terminate("provider pipe read failed");
                        let _ = event_tx.try_send(read_error(error.to_string()));
                        return;
                    }
                };
                for event in decoder.decode(event) {
                    if event_tx.send(event).await.is_err() {
                        return;
                    }
                }
            }
            crate::prompt_transport::finish_stdin(writer_rx, &writer_proof, &event_tx).await;
            if let Some(event) = decoder.finish() {
                let _ = event_tx.send(event).await;
            }
        });

        Ok((
            AgyProcess::direct(child, stop).with_prompt_transport(prompt_transport),
            event_rx,
        ))
    }
}

fn read_error(error: String) -> StreamEvent {
    StreamEvent {
        event_type: "process_error".to_string(),
        data: serde_json::json!({
            "error": error,
            "source": "stdout",
            "terminal": true,
            "error_class": "provider_output_read_error",
        }),
    }
}

#[cfg(test)]
#[path = "agy_part7_tests.rs"]
mod part7_tests;
#[cfg(test)]
mod tests;

#[cfg(test)]
mod seed_instruction_tests {
    use super::*;
    use rsid_ops::seed_instructions::{
        GROWN_DIR_NAME, SeedInstructionEditRequest, SeedInstructionScope, SeedInstructionSlot,
        apply_slot_edit, load_effective_instructions,
    };

    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn agy_tokenless_seed_launch_delivers_grown_instructions_and_keeps_empty_unchanged_9599() {
        let seed_home = tempfile::tempdir().unwrap();
        let project_id = uuid::Uuid::new_v4();
        let mut cfg = LaunchConfig {
            provider: Some(rsi_common::types::SessionProvider::Antigravity),
            rsi_session_id: Some(uuid::Uuid::new_v4()),
            rsi_socket: Some(seed_home.path().join(rsi_common::identity::SOCKET_FILENAME)),
            project_id: Some(project_id),
            inject_harness_preamble: false,
            ..LaunchConfig::for_query("hello agy")
        };

        assert_eq!(agy_launch_system_prompt(&cfg).unwrap(), None);
        cfg.system_prompt = Some("explicit agy sys".into());
        assert_eq!(
            agy_launch_system_prompt(&cfg).unwrap().as_deref(),
            Some("explicit agy sys")
        );

        apply_slot_edit(
            seed_home.path(),
            &SeedInstructionEditRequest {
                scope: SeedInstructionScope::Personal,
                slot: SeedInstructionSlot::ToolGuidance,
                content: "Batch independent reads.\n".into(),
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
                slot: SeedInstructionSlot::Guardrails,
                content: "Keep scope clean.\n".into(),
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
        let rendered = agy_launch_system_prompt(&cfg)
            .unwrap()
            .expect("grown instructions");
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

        cfg.system_prompt = Some("explicit agy sys".into());
        assert_eq!(
            agy_launch_system_prompt(&cfg).unwrap().as_deref(),
            Some(format!("{}\n\nexplicit agy sys", expected.rendered).as_str())
        );

        // #9599: tokened launch ignores tokenless Seed grown instructions.
        cfg.rsi_session_token = Some("tok-1".into());
        assert_eq!(
            agy_launch_system_prompt(&cfg).unwrap().as_deref(),
            Some("explicit agy sys")
        );
        // #9635: Seed launches carrying `seed_agent_tools: true` keep grown instructions.
        cfg.seed_agent_tools = true;
        assert_eq!(
            agy_launch_system_prompt(&cfg).unwrap().as_deref(),
            Some(format!("{}\n\nexplicit agy sys", expected.rendered).as_str())
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn agy_launch_writes_grown_system_md_in_private_runtime_and_refuses_tamper_9599() {
        let dir = tempfile::tempdir().unwrap();
        let seed_home = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir_all(work.join(".gemini")).unwrap();
        let workspace_sys = work.join(".gemini").join("system.md");
        std::fs::write(&workspace_sys, "workspace prompt untouched\n").unwrap();

        let help = "--output-format --input-format --dangerously-skip-permissions --print-timeout --model --effort --conversation";
        let script = dir.path().join("agy-seed-test");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\n[ \"${{1:-}}\" = --help ] && {{ echo '{help}'; exit 0; }}\n\
                 if [ -n \"${{GEMINI_SYSTEM_MD:-}}\" ] && [ -r \"$GEMINI_SYSTEM_MD\" ]; then \
                   printf '%s' \"$GEMINI_SYSTEM_MD\" > \"$(dirname \"$0\")/captured_path.txt\"; \
                   cp \"$GEMINI_SYSTEM_MD\" \"$(dirname \"$0\")/captured_sys.md\"; \
                 fi\n\
                 cat > /dev/null\n\
                 echo '{{\"event\":\"init\",\"conversation_id\":\"agy-9599\",\"init\":{{\"model\":\"m\"}}}}'\n\
                 echo '{{\"event\":\"result\",\"result\":{{\"conversation_id\":\"agy-9599\",\"status\":\"SUCCESS\",\"response\":\"ok\"}}}}'\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let client = AgyClient {
            binary_path: script,
            runtime_config: None,
        };
        let cfg = LaunchConfig {
            working_dir: Some(work.clone()),
            provider: Some(rsi_common::types::SessionProvider::Antigravity),
            rsi_session_id: Some(uuid::Uuid::new_v4()),
            rsi_socket: Some(seed_home.path().join(rsi_common::identity::SOCKET_FILENAME)),
            inject_harness_preamble: false,
            ..LaunchConfig::for_query("hello agy")
        };

        // #9599: absent grown/instructions leaves GEMINI_SYSTEM_MD unset and workspace file untouched.
        let (mut p1, mut rx1) = client
            .launch(
                &cfg,
                CliExecutionCapability::for_test(RuntimeExecutionRoute::AntigravityCli),
            )
            .unwrap();
        while rx1.recv().await.is_some() {}
        assert!(p1.wait().await.unwrap().success());
        assert!(!dir.path().join("captured_sys.md").exists());
        assert_eq!(
            std::fs::read_to_string(&workspace_sys).unwrap(),
            "workspace prompt untouched\n"
        );

        // #9599: present grown/instructions places GEMINI_SYSTEM_MD under `<seed_home>/grown/runtime/`
        // #9599: (0700/0600) and never overwrites `<working_dir>/.gemini/system.md`.
        let receipt = apply_slot_edit(
            seed_home.path(),
            &SeedInstructionEditRequest {
                scope: SeedInstructionScope::Personal,
                slot: SeedInstructionSlot::BaseRules,
                content: "Prefer reversible edits.\n".into(),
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
                CliExecutionCapability::for_test(RuntimeExecutionRoute::AntigravityCli),
            )
            .unwrap();
        while rx2.recv().await.is_some() {}
        assert!(p2.wait().await.unwrap().success());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("captured_sys.md")).unwrap(),
            expected.rendered
        );
        let captured_path =
            PathBuf::from(std::fs::read_to_string(dir.path().join("captured_path.txt")).unwrap());
        let runtime_dir = std::fs::canonicalize(seed_home.path())
            .unwrap()
            .join(GROWN_DIR_NAME)
            .join(rsid_ops::seed_instructions::RUNTIME_DIR_NAME);
        assert!(
            captured_path.starts_with(&runtime_dir),
            "expected GEMINI_SYSTEM_MD under {}, got {}",
            runtime_dir.display(),
            captured_path.display()
        );
        assert_eq!(
            std::fs::metadata(&runtime_dir)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&captured_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::read_to_string(&workspace_sys).unwrap(),
            "workspace prompt untouched\n"
        );

        // #9599: unlogged off-ledger tamper to a .md slot fails closed before spawning agy.
        std::fs::write(&receipt.slot_path, "unlogged tamper\n").unwrap();
        let tamper_err = client
            .launch(
                &cfg,
                CliExecutionCapability::for_test(RuntimeExecutionRoute::AntigravityCli),
            )
            .err()
            .expect("unlogged edit must fail closed")
            .to_string();
        assert!(
            tamper_err.contains(rsid_ops::seed_instructions::CODE_LEDGER_INTEGRITY_MISMATCH),
            "{tamper_err}"
        );
        std::fs::write(&receipt.slot_path, "Prefer reversible edits.\n").unwrap();

        // #9599: symlinked `<seed_home>/grown/runtime` fails closed before spawning agy.
        let bad_rt_home = tempfile::tempdir().unwrap();
        let decoy = tempfile::tempdir().unwrap();
        apply_slot_edit(
            bad_rt_home.path(),
            &SeedInstructionEditRequest {
                scope: SeedInstructionScope::Personal,
                slot: SeedInstructionSlot::BaseRules,
                content: "Prefer reversible edits.\n".into(),
                reason: "seed".into(),
                motivation: None,
            },
            &[],
        )
        .unwrap();
        std::os::unix::fs::symlink(
            decoy.path(),
            bad_rt_home
                .path()
                .join(GROWN_DIR_NAME)
                .join(rsid_ops::seed_instructions::RUNTIME_DIR_NAME),
        )
        .unwrap();
        let bad_rt_cfg = LaunchConfig {
            rsi_socket: Some(
                bad_rt_home
                    .path()
                    .join(rsi_common::identity::SOCKET_FILENAME),
            ),
            ..cfg.clone()
        };
        let rt_err = client
            .launch(
                &bad_rt_cfg,
                CliExecutionCapability::for_test(RuntimeExecutionRoute::AntigravityCli),
            )
            .err()
            .expect("symlinked grown/runtime must fail closed")
            .to_string();
        assert!(
            rt_err.contains(rsid_ops::seed_instructions::CODE_SYMLINK_REFUSED),
            "{rt_err}"
        );

        // #9599: symlinked `<seed_home>/grown` fails closed before spawning agy.
        let bad_home = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(decoy.path(), bad_home.path().join(GROWN_DIR_NAME)).unwrap();
        let bad_cfg = LaunchConfig {
            rsi_socket: Some(bad_home.path().join(rsi_common::identity::SOCKET_FILENAME)),
            ..cfg
        };
        let err = client
            .launch(
                &bad_cfg,
                CliExecutionCapability::for_test(RuntimeExecutionRoute::AntigravityCli),
            )
            .err()
            .expect("symlinked grown dir must fail closed")
            .to_string();
        assert!(
            err.contains(rsid_ops::seed_instructions::CODE_SYMLINK_REFUSED),
            "{err}"
        );
    }
}
