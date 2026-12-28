//! Operator-configured completion gates for Harness sessions.
//!
//! A gate uses the same scoped shell process as the agent's shell tool, so it
//! is never more privileged than the session it checks.

use super::shell::{ShellLaunchIdentity, scoped_shell_command};
use rsid_core::process_control::{CaptureError, CaptureLimits, capture_bounded};
use rsid_harness::tools::truncation::truncate_text;
use std::path::Path;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone)]
pub struct CompletionGateOutcome {
    pub success: bool,
    pub output: String,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub cancelled: bool,
}

pub async fn execute_completion_gate(
    command: &str,
    working_dir: &Path,
    timeout: Duration,
    max_output_bytes: usize,
    session_id: Option<uuid::Uuid>,
    invocation_id: Option<uuid::Uuid>,
    execution_scratch: Option<&rsid_store::sandbox::execution_scratch::SandboxExecutionScratch>,
    egress: rsi_common::egress_policy::EgressMode,
    host_tool_fence: Option<&crate::worker_isolation::HostToolFence>,
    cancel: &CancellationToken,
) -> CompletionGateOutcome {
    let identity = ShellLaunchIdentity {
        host_tool_fence: host_tool_fence.cloned(),
        project_dir: Some(working_dir.to_path_buf()),
        ..ShellLaunchIdentity::host(
            session_id,
            invocation_id,
            execution_scratch.cloned(),
            egress,
        )
    };
    let Ok(command) = scoped_shell_command(command, working_dir, &identity) else {
        return CompletionGateOutcome {
            success: false,
            output: String::new(),
            exit_code: None,
            timed_out: false,
            cancelled: false,
        };
    };

    let mut limits = CaptureLimits::session_tool();
    limits.execution_timeout = timeout;
    limits.max_stdout_bytes = max_output_bytes;
    limits.max_stderr_bytes = max_output_bytes;
    match capture_bounded(command, limits, cancel).await {
        Ok(output) => {
            let mut combined = String::from_utf8_lossy(&output.stdout).into_owned();
            if !output.stderr.is_empty() {
                if !combined.is_empty() {
                    combined.push_str("\n--- stderr ---\n");
                }
                combined.push_str(&String::from_utf8_lossy(&output.stderr));
            }
            let combined = truncate_text(
                &combined,
                max_output_bytes,
                output.stdout_truncated || output.stderr_truncated,
            )
            .content;
            let failed_on_output_cap = output.stdout_truncated || output.stderr_truncated;
            CompletionGateOutcome {
                success: output.status.success() && !failed_on_output_cap,
                output: combined,
                exit_code: output.status.code(),
                timed_out: false,
                cancelled: false,
            }
        }
        Err(CaptureError::ExecutionTimedOut) => CompletionGateOutcome {
            success: false,
            output: String::new(),
            exit_code: None,
            timed_out: true,
            cancelled: false,
        },
        Err(CaptureError::Cancelled) => CompletionGateOutcome {
            success: false,
            output: String::new(),
            exit_code: None,
            timed_out: false,
            cancelled: true,
        },
        Err(_) => CompletionGateOutcome {
            success: false,
            output: String::new(),
            exit_code: None,
            timed_out: false,
            cancelled: false,
        },
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::{CompletionGateOutcome, execute_completion_gate};
    use rsi_common::egress_policy::EgressMode;
    use std::time::Duration;
    use tokio_util::sync::CancellationToken;

    async fn run(command: &str, cancel: &CancellationToken) -> CompletionGateOutcome {
        execute_completion_gate(
            command,
            &std::env::temp_dir(),
            Duration::from_secs(30),
            64 * 1024,
            None,
            None,
            None,
            EgressMode::DenyPrivate,
            None,
            cancel,
        )
        .await
    }

    #[tokio::test]
    async fn a_passing_gate_reports_its_output_and_a_zero_exit() {
        let outcome = run("echo gate-ok", &CancellationToken::new()).await;
        assert!(outcome.success, "{}", outcome.output);
        assert_eq!(outcome.exit_code, Some(0));
        assert!(outcome.output.contains("gate-ok"), "{}", outcome.output);
    }

    #[tokio::test]
    async fn a_failing_gate_reports_its_exit_code_and_stderr() {
        let outcome = run(
            "echo gate-out; echo gate-bad >&2; exit 3",
            &CancellationToken::new(),
        )
        .await;
        assert!(!outcome.success);
        assert_eq!(outcome.exit_code, Some(3));
        assert!(
            outcome.output.contains("--- stderr ---") && outcome.output.contains("gate-bad"),
            "{}",
            outcome.output
        );
    }

    #[tokio::test]
    async fn a_cancelled_gate_is_marked_cancelled_and_not_successful() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        let outcome = run("sleep 30", &cancel).await;
        assert!(!outcome.success);
        assert!(outcome.cancelled);
    }
}
