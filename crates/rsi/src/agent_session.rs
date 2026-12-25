//! Whether this process runs inside an agent session.
//!
//! A provider puts `SEED_SESSION_ID`, and for most providers
//! `SEED_SESSION_TOKEN`, into the environment of a session's process and of
//! the commands a session runs. The commands that are the operator's alone
//! (`seed memory`, `seed todo run`, `seed todo commands`) ask here and refuse
//! before they connect. The values are read only to answer yes or no: none is
//! sent, stored, logged or printed.
//!
//! This keeps no one out. A process that removes the two variables is not
//! refused here: what stands between it and the daemon is the operator key
//! and whatever keeps a session from the key's file.

use rsi_common::identity;

/// The variables that mark a session's process.
const SESSION_VARIABLES: [&str; 2] = [identity::ENV_SESSION_TOKEN, identity::ENV_SESSION_ID];

/// Whether the process is inside an agent session: one of
/// [`SESSION_VARIABLES`] is in its environment. A variable that is set to
/// nothing counts, as it does where the core refuses to present an operator
/// key (`rsi_common::agent_rpc_client::dispatch_for_launcher`).
#[must_use]
pub fn inside_agent_session() -> bool {
    marked_by(|name| identity::env_var_os(name).is_some())
}

/// [`inside_agent_session`] for an environment that `is_set` answers for.
fn marked_by(is_set: impl Fn(&str) -> bool) -> bool {
    SESSION_VARIABLES.iter().any(|name| is_set(name))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::client::DaemonClient;

    #[test]
    fn either_session_variable_marks_an_agent_session_and_no_other_variable_does() {
        let only = |set: &'static str| move |name: &str| name == set;
        assert!(marked_by(only(identity::ENV_SESSION_TOKEN)));
        assert!(marked_by(only(identity::ENV_SESSION_ID)));
        assert!(marked_by(|_| true));
        assert!(!marked_by(|_| false));
        assert!(!marked_by(only(identity::ENV_DAEMON_SOCKET_PATH)));
        assert!(!marked_by(only("HOME")));
    }

    /// The socket of the child run of the next test.
    const CHILD_SOCKET: &str = "SEED_TUI_AGENT_SESSION_CHILD_SOCKET";
    /// What that child is to find: `inside` or `outside`.
    const CHILD_EXPECTS: &str = "SEED_TUI_AGENT_SESSION_CHILD_EXPECTS";

    /// No test sets a variable in its own process, so the real environment
    /// is read in children: this test runs the child below in a fresh
    /// process for each variable, for a variable set to nothing, and with
    /// neither variable.
    #[test]
    fn each_session_variable_in_the_environment_refuses_the_operators_commands() {
        let exe = std::env::current_exe().unwrap();
        let name = module_path!()
            .split_once("::")
            .map_or("", |(_, rest)| rest)
            .to_string()
            + "::agent_session_child";
        let cases: [(&str, &[(&str, &str)], &str); 4] = [
            (
                "the token",
                &[(identity::ENV_SESSION_TOKEN, "synthetic-token")],
                "inside",
            ),
            (
                "the session id",
                &[(
                    identity::ENV_SESSION_ID,
                    "0f0e0d0c-0b0a-4908-8706-050403020100",
                )],
                "inside",
            ),
            (
                "the token set to nothing",
                &[(identity::ENV_SESSION_TOKEN, "")],
                "inside",
            ),
            ("neither variable", &[], "outside"),
        ];
        for (case, variables, expects) in cases {
            let socket = crate::test_support::short_socket_path("agent-session");
            let mut command = std::process::Command::new(&exe);
            command
                .args(["--exact", &name, "--test-threads=1", "--nocapture"])
                .env_remove(identity::ENV_SESSION_TOKEN)
                .env_remove(identity::ENV_SESSION_ID)
                .env(CHILD_SOCKET, &socket)
                .env(CHILD_EXPECTS, expects);
            for (variable, value) in variables {
                command.env(variable, value);
            }
            let output = command.output().unwrap();
            let text = String::from_utf8_lossy(&output.stdout).to_string();
            assert!(output.status.success(), "{case}: child failed: {text}");
            assert!(
                text.contains(&format!("agent session child checked {expects}")),
                "{case}: child did not run: {text}"
            );
        }
    }

    /// The child of the test above; it does nothing in an ordinary run.
    /// Inside an agent session every one of the operator's commands is
    /// refused in its own sentence, the client never connects and the
    /// socket sees no connection.
    #[tokio::test]
    async fn agent_session_child() {
        let Some(socket) = identity::env_var_os(CHILD_SOCKET).map(std::path::PathBuf::from) else {
            return;
        };
        let expects = identity::env_var(CHILD_EXPECTS).unwrap();
        assert_eq!(
            inside_agent_session(),
            expects == "inside",
            "the process's own environment"
        );
        if expects != "inside" {
            println!("agent session child checked {expects}");
            return;
        }

        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let args =
            |line: &[&str]| -> Vec<String> { line.iter().map(|arg| (*arg).to_string()).collect() };
        for line in [
            &["memory", "list"][..],
            &["memory", "show", "1111"][..],
            &["memory", "note", "--text", "x"][..],
            &["memory", "correct", "1111", "--text", "x"][..],
            &["memory", "delete", "1111", "--yes"][..],
        ] {
            let command = crate::seed_memory_cli::parse(&args(line)).unwrap().unwrap();
            let mut client = DaemonClient::new(socket.clone());
            let mut console = crate::seed_memory_cli::TerminalConsole;
            let error = crate::seed_memory_cli::run(command, &mut client, &mut console)
                .await
                .unwrap_err();
            assert_eq!(error, crate::seed_memory_cli::AGENT_REFUSAL, "{line:?}");
            assert!(!client.is_connected(), "{line:?}");
        }
        for line in [&["todo", "run"][..], &["todo", "commands"][..]] {
            let command = crate::portable_cli::parse(&args(line)).unwrap().unwrap();
            let mut client = DaemonClient::new(socket.clone());
            let error = crate::portable_cli::run(command, &mut client)
                .await
                .unwrap_err();
            assert_eq!(error, crate::todo_run::AGENT_RUN_REFUSAL, "{line:?}");
            assert!(!client.is_connected(), "{line:?}");
        }
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), listener.accept())
                .await
                .is_err(),
            "no connection reached the daemon socket"
        );
        println!("agent session child checked {expects}");
    }
}
