//! #8739: a Claude launch names the permission prompt tool only with proof that the gateway it starts lists it.
//! #8739: the CLI exits at start otherwise, so without proof the launch keeps the arguments it had before.

use crate::provider_contract::{
    CliContractRunner, ContractProvider, ContractRunner, FlagProbe, help_lists_flag,
};
use rsi_common::hook_ask::{
    GATEWAY_ARG, GATEWAY_PRINT_ARG, HOOK_EVENTS_FLAG, PERMISSION_PROMPT_FLAG, PERMISSION_TOOL,
};
use rsid_core::process_control::{
    CaptureLimits, OverflowBehavior, ProcessContainment, capture_bounded,
};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::process::Command;
use uuid::Uuid;

pub const PROBE_PENDING: &str = "hook_ask_probe_pending";
pub const BINARY_UNREADABLE: &str = "hook_ask_binary_unreadable";
pub const GATEWAY_NOT_RUNNABLE: &str = "hook_ask_gateway_not_runnable";
pub const GATEWAY_DOES_NOT_LIST_TOOL: &str = "hook_ask_gateway_does_not_list_tool";
pub const CLI_NOT_RUNNABLE: &str = "hook_ask_cli_not_runnable";
pub const CLI_FLAG_UNKNOWN: &str = "hook_ask_cli_flag_unknown";
pub const REASONS: [&str; 6] = [
    PROBE_PENDING,
    BINARY_UNREADABLE,
    GATEWAY_NOT_RUNNABLE,
    GATEWAY_DOES_NOT_LIST_TOOL,
    CLI_NOT_RUNNABLE,
    CLI_FLAG_UNKNOWN,
];

const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_PROBE_BYTES: usize = 256 * 1024;
const RETRY_UNPROVEN_AFTER: Duration = Duration::from_secs(300);
const MAX_ENTRIES: usize = 64;

type Verdict = Result<(), &'static str>;

#[derive(Default)]
struct State {
    verdicts: HashMap<String, (Verdict, Instant)>,
    probing: HashSet<String>,
    unavailable: HashMap<Uuid, &'static str>,
}

fn state() -> std::sync::MutexGuard<'static, State> {
    static STATE: OnceLock<Mutex<State>> = OnceLock::new();
    STATE
        .get_or_init(|| Mutex::new(State::default()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Format: `<path>:<bytes>:<modified nanoseconds>`
fn fingerprint(binary: &Path) -> Option<String> {
    let metadata = std::fs::metadata(binary).ok()?;
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |elapsed| elapsed.as_nanos());
    Some(format!(
        "{}:{}:{modified}",
        binary.display(),
        metadata.len()
    ))
}

fn key(gateway: &Path, cli: &Path) -> Option<String> {
    Some(format!("{}|{}", fingerprint(gateway)?, fingerprint(cli)?))
}

fn record(key: String, verdict: Verdict) {
    let mut state = state();
    if state.verdicts.len() >= MAX_ENTRIES && !state.verdicts.contains_key(&key) {
        state.verdicts.clear();
    }
    state.probing.remove(&key);
    state.verdicts.insert(key, (verdict, Instant::now()));
}

/// #8739: what this launch may do now; a missing or old verdict starts one probe and this launch stays as it was.
pub(crate) fn proven(gateway: &Path, cli: &Path) -> Verdict {
    let Some(key) = key(gateway, cli) else {
        return Err(BINARY_UNREADABLE);
    };
    let known = {
        let mut state = state();
        let known = state.verdicts.get(&key).copied();
        let fresh = known
            .is_some_and(|(verdict, at)| verdict.is_ok() || at.elapsed() < RETRY_UNPROVEN_AFTER);
        if fresh || !state.probing.insert(key.clone()) {
            return known.map_or(Err(PROBE_PENDING), |(verdict, _)| verdict);
        }
        known
    };
    match tokio::runtime::Handle::try_current() {
        Ok(runtime) => {
            let (gateway, cli) = (gateway.to_path_buf(), cli.to_path_buf());
            runtime.spawn(async move {
                let verdict = probe(&gateway, &cli).await;
                if let Err(reason) = verdict {
                    tracing::warn!(reason, gateway = %gateway.display(), "headless permission prompts are not raised to the operator: no proof that the gateway lists the tool");
                }
                record(key, verdict);
            });
        }
        Err(_) => {
            state().probing.remove(&key);
        }
    }
    known.map_or(Err(PROBE_PENDING), |(verdict, _)| verdict)
}

fn probe_command(binary: &Path) -> Command {
    let mut command = Command::new(binary);
    command
        .current_dir(std::env::temp_dir())
        .env(
            rsi_common::identity::ENV_PROCESS_OWNERSHIP_NAMESPACE,
            rsi_common::identity::process_ownership_namespace(),
        )
        .env_remove(rsi_common::identity::ENV_SESSION_TOKEN);
    crate::vault::scrub_credential_env(&mut command);
    command
}

async fn gateway_lists_tool(gateway: &Path) -> Verdict {
    let mut command = probe_command(gateway);
    command.args([GATEWAY_ARG, GATEWAY_PRINT_ARG]);
    let limits = CaptureLimits::new(
        MAX_PROBE_BYTES,
        16 * 1024,
        PROBE_TIMEOUT,
        OverflowBehavior::TruncateAndDrain,
        ProcessContainment::GroupNoEscape,
    );
    let output = capture_bounded(command, limits, &tokio_util::sync::CancellationToken::new())
        .await
        .map_err(|_| GATEWAY_NOT_RUNNABLE)?;
    if !output.status.success() {
        return Err(GATEWAY_NOT_RUNNABLE);
    }
    let listed = serde_json::from_slice::<Vec<String>>(&output.stdout)
        .is_ok_and(|names| names.iter().any(|name| name == PERMISSION_TOOL));
    if listed {
        Ok(())
    } else {
        Err(GATEWAY_DOES_NOT_LIST_TOOL)
    }
}

async fn cli_accepts_flags(cli: &Path) -> Verdict {
    let runner = CliContractRunner::with_binaries(
        HashMap::from([(ContractProvider::Claude, PathBuf::from(cli))]),
        None,
    );
    let Some(help) = runner.claude_help().await else {
        return Err(CLI_NOT_RUNNABLE);
    };
    for flag in [PERMISSION_PROMPT_FLAG, HOOK_EVENTS_FLAG] {
        if !help_lists_flag(&help, flag)
            && runner.claude_flag_probe(flag).await != FlagProbe::Accepted
        {
            return Err(CLI_FLAG_UNKNOWN);
        }
    }
    Ok(())
}

/// #8739: the gateway is asked first, so a gateway that cannot answer never costs a CLI start.
///
/// # Errors
/// One of [`REASONS`].
pub async fn probe(gateway: &Path, cli: &Path) -> Verdict {
    gateway_lists_tool(gateway).await?;
    cli_accepts_flags(cli).await
}

pub(crate) fn note_unavailable(session_id: Uuid, reason: &'static str) {
    let mut state = state();
    if state.unavailable.len() >= 1024 && !state.unavailable.contains_key(&session_id) {
        state.unavailable.clear();
    }
    state.unavailable.insert(session_id, reason);
}

pub(crate) fn clear_unavailable(session_id: Uuid) {
    state().unavailable.remove(&session_id);
}

/// #8739: the reason the latest launch of `session_id` did not name the tool, taken once for the session's own record.
#[must_use]
pub fn take_unavailable(session_id: Uuid) -> Option<&'static str> {
    state().unavailable.remove(&session_id)
}

#[must_use]
pub fn explain(reason: &str) -> &'static str {
    match reason {
        PROBE_PENDING => {
            "the gateway and CLI were still being checked when this run started; the next run uses the result"
        }
        BINARY_UNREADABLE => "the gateway or the CLI binary could not be read",
        GATEWAY_NOT_RUNNABLE => "the sibling seed-agent-mcp did not run",
        GATEWAY_DOES_NOT_LIST_TOOL => {
            "the sibling seed-agent-mcp does not list rsi_hook_ask (it is older than this daemon)"
        }
        CLI_NOT_RUNNABLE => "the Claude CLI did not answer --help",
        CLI_FLAG_UNKNOWN => {
            "the installed Claude CLI does not know --permission-prompt-tool or --include-hook-events"
        }
        _ => "no proof that the gateway lists the tool",
    }
}

#[cfg(any(test, feature = "test-seam"))]
pub fn seed_for_test(gateway: &Path, cli: &Path, verdict: Result<(), &'static str>) {
    if let Some(key) = key(gateway, cli) {
        record(key, verdict);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("script");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("mode");
        path
    }

    const NEW_GATEWAY: &str = r#"case " $* " in *" --print-listed-tools "*) case " $* " in *" --hook-ask-tool "*) printf '%s\n' '["rsi_control_status","rsi_hook_ask"]';; *) printf '%s\n' '["rsi_control_status"]';; esac;; *) cat >/dev/null;; esac"#;
    const OLD_GATEWAY: &str = "cat >/dev/null";
    const NEW_CLI: &str = r#"case "$1 $2" in "--help ") printf '%s\n' '  --include-hook-events   Include all hook lifecycle events';; "-p --permission-prompt-tool") echo "error: option '--permission-prompt-tool <tool>' argument missing" >&2; exit 1;; *) exit 1;; esac"#;
    const OLD_CLI: &str = r#"case "$1 $2" in "--help ") printf '%s\n' '  --model <model>   Model';; *) echo "error: unknown option '$2'" >&2; exit 1;; esac"#;

    #[tokio::test]
    async fn only_a_gateway_that_lists_the_tool_and_a_cli_that_knows_the_flags_are_proof() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let new_gateway = script(tmp.path(), "new-gateway", NEW_GATEWAY);
        let old_gateway = script(tmp.path(), "old-gateway", OLD_GATEWAY);
        let new_cli = script(tmp.path(), "new-cli", NEW_CLI);
        let old_cli = script(tmp.path(), "old-cli", OLD_CLI);
        let not_runnable = tmp.path().join("not-runnable");
        std::fs::write(&not_runnable, b"").expect("file");

        assert_eq!(probe(&new_gateway, &new_cli).await, Ok(()));
        assert_eq!(
            probe(&old_gateway, &new_cli).await,
            Err(GATEWAY_DOES_NOT_LIST_TOOL),
            "a gateway older than the daemon ignores the arguments and prints nothing"
        );
        assert_eq!(
            probe(&not_runnable, &new_cli).await,
            Err(GATEWAY_NOT_RUNNABLE)
        );
        assert_eq!(probe(&new_gateway, &old_cli).await, Err(CLI_FLAG_UNKNOWN));
        assert_eq!(
            probe(&new_gateway, &not_runnable).await,
            Err(CLI_NOT_RUNNABLE)
        );
        for reason in REASONS {
            assert!(reason.starts_with("hook_ask_"), "{reason}");
            assert_ne!(explain(reason), explain("anything else"), "{reason}");
        }
    }

    #[tokio::test]
    async fn a_launch_without_a_verdict_is_unproven_and_the_probe_decides_the_next_one() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let gateway = script(tmp.path(), "gateway", NEW_GATEWAY);
        let old_gateway = script(tmp.path(), "old-gateway", OLD_GATEWAY);
        let cli = script(tmp.path(), "cli", NEW_CLI);
        assert_eq!(proven(&gateway, &cli), Err(PROBE_PENDING));
        assert_eq!(proven(&old_gateway, &cli), Err(PROBE_PENDING));
        assert_eq!(
            proven(&tmp.path().join("missing"), &cli),
            Err(BINARY_UNREADABLE)
        );
        let settled = |gateway: PathBuf, cli: PathBuf| async move {
            for _ in 0..400 {
                let verdict = proven(&gateway, &cli);
                if verdict != Err(PROBE_PENDING) {
                    return verdict;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            Err(PROBE_PENDING)
        };
        assert_eq!(settled(gateway.clone(), cli.clone()).await, Ok(()));
        assert_eq!(
            settled(old_gateway, cli.clone()).await,
            Err(GATEWAY_DOES_NOT_LIST_TOOL)
        );

        let session = Uuid::new_v4();
        assert_eq!(take_unavailable(session), None);
        note_unavailable(session, GATEWAY_DOES_NOT_LIST_TOOL);
        assert_eq!(take_unavailable(session), Some(GATEWAY_DOES_NOT_LIST_TOOL));
        assert_eq!(take_unavailable(session), None);
    }
}
