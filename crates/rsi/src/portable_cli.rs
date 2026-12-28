//! The `seed todo` subcommands: thin operator clients of the daemon's to-do list.

use crate::client::DaemonClient;

pub const USAGE: &str = "\
usage:
  seed todo run [<todo-id>]
      Run the shell commands of your open to-dos (those added with commands) in
      this terminal, each after you read it and answer y/n/a/q. sudo prompts
      here. Every command exiting 0 closes the to-do; a failure keeps it open
      with the exit code. Needs an interactive terminal; without one it prints
      the commands and refuses.
  seed todo commands
      Print every open runnable to-do as one copyable shell block.
  seed report-issue --title TEXT --failure TEXT [--steps TEXT] [--evidence TEXT]
      File a redacted harness report as a GitHub Issue with this machine's
      `gh` login; --dry-run shows the redacted report and sends nothing.
  seed resolve-review-thread --repo OWNER/REPO --pr NUMBER --thread PRRT_ID
      Resolve one review thread of an in-scope pull request with this machine's
      `gh` login; the thread must belong to that pull request and the account
      must be allowed to resolve it. Report repositories are refused (#7297).
  seed memory list [--personal | --project <name-or-id>] [--kind fact|decision|obligation] [--all]
      List what the seed remembers, one line an item: the start of its id, its
      kind, its state, its scope and the first line of its text. --all adds
      the expired, superseded and deleted items.
  seed memory show <id>
      Print one item whole, with where it came from. <id> is the full id or a
      prefix that fits exactly one item.
  seed memory note [--personal | --project <name-or-id>] [--kind fact|decision|obligation] --text <TEXT|->
      Write a new item as your own: the daemon holds it as verified. Without
      a scope it is personal, without --kind it is a fact (`--text -` reads
      the text from standard input).
  seed memory correct <id> --text <TEXT|->
      Put TEXT in the place of an item's text (`--text -` reads it from
      standard input). The old item is kept as superseded.
  seed memory delete <id> [--yes]
      Erase an item's text; a stub stays. Asks first; without an interactive
      terminal it needs --yes.
  seed goal status [--project <name-or-id>]
      Read and validate the project's .seed/goal-tree.json and show derived node status.
  seed goal run [--project <name-or-id>]
      Run every leaf's machine checks as bounded jobs at the project's current commit.
  seed goal answer [--project <name-or-id>] <leaf-id> --commit <full-id> --text <TEXT|-> [--question <TEXT>] [--reject]
      Operator-only: record your answer to a human question leaf with your words and time.
  seed goal show [--project <name-or-id>] [--out <PATH>]
      Produce one self-contained offline HTML page for the tree and latest results.
  seed goal link [--project <name-or-id>] <leaf-id> <issue-number>
      Attach goal-leaf:<leaf-id> to the project Issue that works on that leaf.";

/// One parsed portable subcommand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortableCommand {
    /// #6018: run the open to-dos' commands after approval (all, or one id).
    TodoRun { todo: Option<String> },
    /// #6018: print the open runnable to-dos as one copyable block.
    TodoCommands,
}

/// Parse `args` (without the program name). `None` when the first argument
/// is not a portable subcommand, so the TUI starts as before.
#[must_use]
pub fn parse(args: &[String]) -> Option<Result<PortableCommand, String>> {
    let (command, rest) = args.split_first()?;
    match command.as_str() {
        "todo" => Some(parse_todo(rest)),
        _ => None,
    }
}

/// `seed todo run [<todo-id>]` and `seed todo commands` (#6018).
fn parse_todo(args: &[String]) -> Result<PortableCommand, String> {
    let (sub, rest) = args
        .split_first()
        .ok_or("`seed todo` needs `run [<todo-id>]` or `commands`")?;
    match sub.as_str() {
        "run" => {
            let mut todo = None;
            for arg in rest {
                match arg.as_str() {
                    // There is no switch that skips the approval (#6018).
                    flag if flag.starts_with('-') => {
                        return Err(format!(
                            "unknown flag `{flag}` (`seed todo run` always asks before it runs anything)"
                        ));
                    }
                    id if todo.is_none() => todo = Some(id.to_string()),
                    extra => return Err(format!("unexpected argument `{extra}`")),
                }
            }
            Ok(PortableCommand::TodoRun { todo })
        }
        "commands" => match rest.first() {
            None => Ok(PortableCommand::TodoCommands),
            Some(extra) => Err(format!("unexpected argument `{extra}`")),
        },
        other => Err(format!(
            "unknown `seed todo` subcommand `{other}` (try `run` or `commands`)"
        )),
    }
}

/// Pick the to-do `seed todo run <id>` names among the open items: the full id
/// or a prefix that matches exactly one runnable item.
fn pick_todo(
    todos: &[rsi_common::operator_todos::OperatorTodoV1],
    name: &str,
) -> Result<rsi_common::operator_todos::OperatorTodoV1, String> {
    let name = name.trim().to_ascii_lowercase();
    let runnable = crate::todo_run::runnable(todos);
    let matches: Vec<_> = runnable
        .iter()
        .filter(|todo| !name.is_empty() && todo.id.to_string().starts_with(&name))
        .collect();
    match matches.as_slice() {
        [one] => Ok((***one).clone()),
        [] => Err(format!(
            "no open to-do with commands matches `{name}` (`seed todo commands` lists them)"
        )),
        _ => Err(format!(
            "`{name}` matches more than one to-do; use more of the id"
        )),
    }
}

async fn connect(client: &mut DaemonClient) -> Result<(), String> {
    client.connect().await.map_err(|error| {
        format!(
            "{} ({error})",
            crate::app::daemon_recovery::daemon_unreachable_line(client.socket_path())
        )
    })
}

/// Run one portable subcommand against the daemon.
///
/// `seed todo run` and `seed todo commands` are refused when the process is
/// inside an agent session ([`crate::agent_session::inside_agent_session`]),
/// before anything connects.
///
/// # Errors
///
/// A message for the operator (connection, refusal or I/O).
pub async fn run(command: PortableCommand, client: &mut DaemonClient) -> Result<(), String> {
    let inside_agent_session = crate::agent_session::inside_agent_session();
    run_in(command, client, inside_agent_session).await
}

/// [`run`], given whether the process is inside an agent session. A client
/// that carries a session token is an agent's too.
async fn run_in(
    command: PortableCommand,
    client: &mut DaemonClient,
    inside_agent_session: bool,
) -> Result<(), String> {
    // #6018: to-do commands run only in the operator's own terminal.
    let operators_alone = matches!(
        command,
        PortableCommand::TodoRun { .. } | PortableCommand::TodoCommands
    );
    if operators_alone && (inside_agent_session || client.is_session_attributed()) {
        return Err(crate::todo_run::AGENT_RUN_REFUSAL.to_string());
    }
    connect(client).await?;
    match command {
        PortableCommand::TodoCommands => {
            let list = client
                .list_operator_todos(None)
                .await
                .map_err(|error| error.to_string())?;
            let block = crate::todo_run::render_block(&list.open);
            if block.is_empty() {
                println!("No open to-do has commands to run.");
            } else {
                print!("{block}");
            }
            Ok(())
        }
        PortableCommand::TodoRun { todo } => {
            let list = client
                .list_operator_todos(None)
                .await
                .map_err(|error| error.to_string())?;
            // One snapshot: the items listed here are the items shown and run.
            let items = match todo {
                Some(name) => vec![pick_todo(&list.open, &name)?],
                None => list.open,
            };
            let mut sink = crate::todo_run::DaemonSink { client };
            crate::todo_run::run_items(&items, &mut crate::todo_run::TerminalIo::new(), &mut sink)
                .await
                .map(|_| ())
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|arg| (*arg).to_string()).collect()
    }

    /// #6018: `seed todo run` and `seed todo commands` are refused when the
    /// process is inside an agent session, before anything connects. The
    /// client carries no token here: the process's environment is the reason
    /// (`agent_session`'s tests read the real one in a child process).
    #[tokio::test]
    async fn todo_run_is_refused_before_connecting_when_the_process_is_inside_an_agent_session() {
        let socket = crate::test_support::short_socket_path("todo-inside");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let mut client = DaemonClient::new(socket);
        assert!(!client.is_session_attributed());
        for line in [&["todo", "run"][..], &["todo", "commands"][..]] {
            let command = parse(&args(line)).unwrap().unwrap();
            let error = run_in(command, &mut client, true).await.unwrap_err();
            assert_eq!(error, crate::todo_run::AGENT_RUN_REFUSAL);
        }
        assert!(!client.is_connected());
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), listener.accept())
                .await
                .is_err(),
            "no request reached the daemon socket"
        );
    }

    /// A client that carries a session token is refused too, whatever the
    /// process's environment says. Only a test makes such a client: the
    /// operator's client reads no token.
    #[tokio::test]
    async fn todo_run_is_refused_before_connecting_inside_an_agent_session() {
        let socket = crate::test_support::short_socket_path("todo-agent");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let mut client = DaemonClient::new(socket).with_session_token(Some("synthetic-token"));
        for line in [&["todo", "run"][..], &["todo", "commands"][..]] {
            let command = parse(&args(line)).unwrap().unwrap();
            let error = run_in(command, &mut client, false).await.unwrap_err();
            assert_eq!(error, crate::todo_run::AGENT_RUN_REFUSAL);
        }
        assert!(!client.is_connected());
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), listener.accept())
                .await
                .is_err(),
            "no request reached the daemon socket"
        );
    }

    #[tokio::test]
    async fn a_subcommand_with_no_daemon_says_so_in_one_line_naming_the_socket_and_starts_nothing()
    {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("no-daemon.sock");
        let mut client = DaemonClient::new(socket.clone());
        let command = parse(&args(&["todo", "commands"])).unwrap().unwrap();
        let error = run_in(command, &mut client, false).await.unwrap_err();
        assert!(!error.contains('\n'), "{error}");
        assert!(error.contains(&socket.display().to_string()), "{error}");
        assert!(error.starts_with("No daemon answers at "), "{error}");
        assert!(!client.is_connected());
        assert!(!socket.exists(), "the subcommand created the socket path");
    }

    #[test]
    fn todo_subcommands_parse_and_have_no_flag_that_skips_approval() {
        assert_eq!(
            parse(&args(&["todo", "run"])).unwrap().unwrap(),
            PortableCommand::TodoRun { todo: None }
        );
        assert_eq!(
            parse(&args(&["todo", "run", "86fbb68b"])).unwrap().unwrap(),
            PortableCommand::TodoRun {
                todo: Some("86fbb68b".into())
            }
        );
        assert_eq!(
            parse(&args(&["todo", "commands"])).unwrap().unwrap(),
            PortableCommand::TodoCommands
        );
        for flag in ["--yes", "-y", "--force", "--no-confirm", "--all"] {
            let error = parse(&args(&["todo", "run", flag])).unwrap().unwrap_err();
            assert!(error.contains("always asks"), "{flag}: {error}");
        }
        assert!(parse(&args(&["todo"])).unwrap().is_err());
        assert!(parse(&args(&["todo", "wipe"])).unwrap().is_err());
        assert!(
            parse(&args(&["todo", "commands", "extra"]))
                .unwrap()
                .is_err()
        );
    }

    #[test]
    fn todo_run_picks_one_runnable_item_by_id_or_unique_prefix() {
        use rsi_common::operator_todos::{OperatorTodoStatusV1, OperatorTodoV1};
        let make = |commands: &[&str]| OperatorTodoV1 {
            id: uuid::Uuid::new_v4(),
            scope: "operator".into(),
            project_id: None,
            todo_key: "k".into(),
            title: "t".into(),
            how: "h".into(),
            commands: commands.iter().map(|c| (*c).to_string()).collect(),
            link: None,
            priority: 3,
            added_by: "operator".into(),
            status: OperatorTodoStatusV1::Open,
            evidence: None,
            evidence_observed: false,
            closed_by: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            closed_at: None,
        };
        let runnable = make(&["echo hi"]);
        let prose = make(&[]);
        let list = [runnable.clone(), prose.clone()];
        assert_eq!(
            pick_todo(&list, &runnable.id.to_string()).unwrap().id,
            runnable.id
        );
        assert_eq!(
            pick_todo(&list, &runnable.id.to_string()[..8]).unwrap().id,
            runnable.id
        );
        assert!(
            pick_todo(&list, &prose.id.to_string()).is_err(),
            "no commands, no run"
        );
        assert!(pick_todo(&list, "").is_err());
        assert!(pick_todo(&list, "zzzz").is_err());
    }

    #[test]
    fn non_portable_arguments_start_the_tui() {
        assert_eq!(parse(&args(&[])), None);
        assert_eq!(parse(&args(&["--version"])), None);
    }
}
