//! `seed memory` against the memory stub daemon: what each subcommand
//! prints, what it asks the daemon, and what it refuses before it asks.

use super::*;
use crate::seed_memory::fixtures::{PROJECT, item, now, one_of_each};
use crate::seed_memory_stub::{MemoryStub, Write};
use serde_json::json;
use std::collections::VecDeque;

const FACT_ID: &str = "1111aaaa-0000-0000-0000-000000000000";
const DECISION_ID: &str = "2222bbbb-0000-0000-0000-000000000000";
const OBLIGATION_ID: &str = "3333cccc-0000-0000-0000-000000000000";
const DELETED_ID: &str = "5555eeee-0000-0000-0000-000000000000";
const NEW_ID: &str = "c0de0001-0000-0000-0000-000000000000";

/// A console that records what is printed and asked, and answers from a
/// list.
#[derive(Default)]
struct TestConsole {
    interactive: bool,
    said: Vec<String>,
    asked: Vec<String>,
    answers: VecDeque<String>,
    input: String,
    inputs_read: usize,
}

impl MemoryConsole for TestConsole {
    fn interactive(&self) -> bool {
        self.interactive
    }

    fn say(&mut self, line: &str) {
        self.said.push(line.to_string());
    }

    fn ask(&mut self, question: &str) -> Option<String> {
        self.asked.push(question.to_string());
        self.answers.pop_front()
    }

    fn read_input(&mut self) -> std::io::Result<String> {
        self.inputs_read += 1;
        Ok(self.input.clone())
    }
}

fn args(list: &[&str]) -> Vec<String> {
    list.iter().map(|arg| (*arg).to_string()).collect()
}

fn parsed(line: &[&str]) -> MemoryCommand {
    parse(&args(line))
        .expect("a memory command")
        .expect("the command parses")
}

fn parse_error(line: &[&str]) -> String {
    parse(&args(line))
        .expect("a memory command")
        .expect_err("the command is refused")
}

/// Run `line` against `stub` on `console`, at the fixtures' time.
async fn run_on(stub: &MemoryStub, console: &mut TestConsole, line: &[&str]) -> Result<(), String> {
    let mut client = stub.client();
    run_at(parsed(line), &mut client, console, now()).await
}

/// Run `line` and give what it printed.
async fn printed(stub: &MemoryStub, line: &[&str]) -> Vec<String> {
    let mut console = TestConsole::default();
    run_on(stub, &mut console, line)
        .await
        .expect("the command runs");
    console.said
}

/// Run `line` and give the error it ended with.
async fn refused(stub: &MemoryStub, line: &[&str]) -> String {
    let mut console = TestConsole::default();
    run_on(stub, &mut console, line)
        .await
        .expect_err("the command is refused")
}

async fn stub_with_one_of_each() -> MemoryStub {
    let stub = MemoryStub::start(one_of_each()).await;
    stub.set_projects(&[(PROJECT, "seedling")]);
    stub
}

fn row(cells: &[&str]) -> String {
    cells.join("  ")
}

#[test]
fn the_four_subcommands_parse_and_anything_else_is_refused_in_a_sentence() {
    assert_eq!(parse(&args(&[])), None);
    assert_eq!(parse(&args(&["todo", "run"])), None);
    assert_eq!(
        parsed(&["memory", "list"]),
        MemoryCommand::List {
            scope: ScopeChoice::All,
            kind: None,
            all: false
        }
    );
    assert_eq!(
        parsed(&["memory", "list", "--personal", "--kind", "fact", "--all"]),
        MemoryCommand::List {
            scope: ScopeChoice::Personal,
            kind: Some(SeedMemoryKind::Fact),
            all: true
        }
    );
    assert_eq!(
        parsed(&[
            "memory",
            "list",
            "--project",
            "seedling",
            "--kind",
            "obligation"
        ]),
        MemoryCommand::List {
            scope: ScopeChoice::Project("seedling".into()),
            kind: Some(SeedMemoryKind::Obligation),
            all: false
        }
    );
    assert_eq!(
        parsed(&["memory", "show", "1111aaaa"]),
        MemoryCommand::Show {
            id: "1111aaaa".into()
        }
    );
    assert_eq!(
        parsed(&["memory", "correct", "1111aaaa", "--text", "new text"]),
        MemoryCommand::Correct {
            id: "1111aaaa".into(),
            text: TextSource::Given("new text".into())
        }
    );
    assert_eq!(
        parsed(&["memory", "correct", "--text", "-", "1111aaaa"]),
        MemoryCommand::Correct {
            id: "1111aaaa".into(),
            text: TextSource::StandardInput
        }
    );
    assert_eq!(
        parsed(&["memory", "delete", "1111aaaa"]),
        MemoryCommand::Delete {
            id: "1111aaaa".into(),
            yes: false
        }
    );
    assert_eq!(
        parsed(&["memory", "delete", "--yes", "1111aaaa"]),
        MemoryCommand::Delete {
            id: "1111aaaa".into(),
            yes: true
        }
    );

    assert_eq!(
        parse_error(&["memory"]),
        "`seed memory` needs `list`, `show`, `note`, `correct` or `delete`"
    );
    assert_eq!(
        parse_error(&["memory", "forget"]),
        "unknown `seed memory` subcommand `forget` (try `list`, `show`, `note`, `correct` or `delete`)"
    );
    assert_eq!(
        parse_error(&["memory", "list", "--mine"]),
        "unknown argument `--mine` to `seed memory list`"
    );
    assert_eq!(
        parse_error(&["memory", "list", "--personal", "--project", "x"]),
        "`seed memory list` takes one of `--personal` and `--project`"
    );
    assert_eq!(
        parse_error(&["memory", "list", "--kind", "rumour"]),
        "unknown kind `rumour` (fact, decision or obligation)"
    );
    assert_eq!(
        parse_error(&["memory", "list", "--kind"]),
        "`--kind` needs a value"
    );
    assert_eq!(
        parse_error(&["memory", "show"]),
        "`seed memory show` needs an id"
    );
    assert_eq!(
        parse_error(&["memory", "show", "--all"]),
        "unknown flag `--all` to `seed memory show`"
    );
    assert_eq!(
        parse_error(&["memory", "show", "a", "b"]),
        "unexpected argument `b`"
    );
    assert_eq!(
        parse_error(&["memory", "correct", "1111aaaa"]),
        "`seed memory correct` needs `--text <TEXT|->`"
    );
    assert_eq!(
        parse_error(&["memory", "correct", "--text", "x"]),
        "`seed memory correct` needs an id"
    );
    assert_eq!(
        parse_error(&["memory", "correct", "a", "--text", "x", "--kind", "fact"]),
        "unknown flag `--kind` to `seed memory correct`"
    );
    assert_eq!(
        parse_error(&["memory", "delete"]),
        "`seed memory delete` needs an id"
    );
    assert_eq!(
        parse_error(&["memory", "delete", "a", "--force"]),
        "unknown flag `--force` to `seed memory delete`"
    );
}

#[test]
fn the_usage_of_the_binary_names_the_four_subcommands() {
    for line in [
        "  seed memory list [--personal | --project <name-or-id>] [--kind fact|decision|obligation] [--all]",
        "  seed memory show <id>",
        "  seed memory correct <id> --text <TEXT|->",
        "  seed memory delete <id> [--yes]",
    ] {
        assert!(
            crate::portable_cli::USAGE
                .lines()
                .any(|usage| usage == line),
            "the usage has no line `{line}`"
        );
    }
}

#[tokio::test]
async fn list_prints_one_row_an_item_and_asks_for_the_daemons_defaults() {
    let stub = stub_with_one_of_each().await;
    assert_eq!(
        printed(&stub, &["memory", "list"]).await,
        [
            row(&[
                "1111aaaa",
                "fact    ",
                "verified           ",
                "personal",
                "The build runs on the hub.…"
            ]),
            row(&[
                "2222bbbb",
                "decision",
                "unverified, 9d left",
                "seedling",
                "Ship the terminal first"
            ]),
        ]
    );
    assert_eq!(
        stub.params_of("SeedMemoryList"),
        [json!({
            "include_expired": false,
            "include_superseded": false,
            "include_deleted_stubs": false,
            "limit": 101,
        })]
    );
}

#[tokio::test]
async fn list_with_all_adds_the_expired_the_superseded_and_the_deleted_items() {
    let stub = stub_with_one_of_each().await;
    assert_eq!(
        printed(&stub, &["memory", "list", "--all"]).await,
        [
            row(&[
                "1111aaaa",
                "fact      ",
                "verified           ",
                "personal",
                "The build runs on the hub.…"
            ]),
            row(&[
                "2222bbbb",
                "decision  ",
                "unverified, 9d left",
                "seedling",
                "Ship the terminal first"
            ]),
            row(&[
                "3333cccc",
                "obligation",
                "expired            ",
                "personal",
                "Answer the hub by Friday"
            ]),
            row(&[
                "4444dddd",
                "fact      ",
                "superseded         ",
                "personal",
                "The build runs on the laptop."
            ]),
            row(&["5555eeee", "decision  ", "deleted            ", "personal"]),
        ]
    );
    assert_eq!(
        stub.params_of("SeedMemoryList"),
        [json!({
            "include_expired": true,
            "include_superseded": true,
            "include_deleted_stubs": true,
            "limit": 101,
        })]
    );
}

#[tokio::test]
async fn list_sends_the_scope_and_the_kind_it_was_given() {
    let stub = stub_with_one_of_each().await;
    assert_eq!(
        printed(
            &stub,
            &["memory", "list", "--personal", "--kind", "fact", "--all"]
        )
        .await,
        [
            row(&[
                "1111aaaa",
                "fact",
                "verified  ",
                "personal",
                "The build runs on the hub.…"
            ]),
            row(&[
                "4444dddd",
                "fact",
                "superseded",
                "personal",
                "The build runs on the laptop."
            ]),
        ]
    );
    assert_eq!(
        printed(&stub, &["memory", "list", "--project", "Seedling"]).await,
        [row(&[
            "2222bbbb",
            "decision",
            "unverified, 9d left",
            "seedling",
            "Ship the terminal first"
        ])]
    );
    assert_eq!(
        stub.params_of("SeedMemoryList"),
        [
            json!({
                "scope": {"kind": "personal"},
                "kinds": ["fact"],
                "include_expired": true,
                "include_superseded": true,
                "include_deleted_stubs": true,
                "limit": 101,
            }),
            json!({
                "scope": {"kind": "project", "project_id": PROJECT},
                "include_expired": false,
                "include_superseded": false,
                "include_deleted_stubs": false,
                "limit": 101,
            }),
        ]
    );

    assert_eq!(
        refused(&stub, &["memory", "list", "--project", "orchard"]).await,
        "no project is named `orchard`"
    );
    assert_eq!(stub.params_of("SeedMemoryList").len(), 2);
}

#[tokio::test]
async fn an_empty_list_says_so_with_its_filters_and_a_long_one_says_it_is_cut() {
    let stub = MemoryStub::start(Vec::new()).await;
    assert_eq!(
        printed(&stub, &["memory", "list"]).await,
        [
            "No memory item: every scope, every kind, without expired, superseded and deleted items (`--all` adds them)."
        ]
    );
    assert_eq!(
        printed(
            &stub,
            &[
                "memory",
                "list",
                "--personal",
                "--kind",
                "decision",
                "--all"
            ]
        )
        .await,
        [
            "No memory item: the personal scope, kind decision, with expired, superseded and deleted items."
        ]
    );

    let many = (1..=101u128)
        .map(|n| item(n << 96, SeedMemoryKind::Fact, &format!("fact {n}")))
        .collect();
    stub.set_items(many);
    let said = printed(&stub, &["memory", "list"]).await;
    assert_eq!(said.len(), 101);
    assert_eq!(said[0], "00000001  fact  verified  personal  fact 1");
    assert_eq!(said[99], "00000064  fact  verified  personal  fact 100");
    assert_eq!(
        said[100],
        "The list is cut at 100 items: there are more. Narrow it with --personal, --project or --kind."
    );
}

#[tokio::test]
async fn show_prints_every_field_that_is_set_and_the_text_whole() {
    let stub = stub_with_one_of_each().await;
    assert_eq!(
        printed(&stub, &["memory", "show", "2222"]).await,
        [
            format!("id: {DECISION_ID}"),
            "kind: decision".to_string(),
            "state: unverified".to_string(),
            "scope: project seedling (00000000-0000-0000-0000-00000000beef)".to_string(),
            "written by: agent, model fable-test, session 00000000-0000-0000-0000-0000000a11ce"
                .to_string(),
            "source: session 00000000-0000-0000-0000-0000000a11ce, event 12, bytes 40 to 88"
                .to_string(),
            "created: 2026-12-20T10:00:00.000000000Z".to_string(),
            "expires: 2027-01-03T12:00:00Z".to_string(),
            "text:".to_string(),
            "Ship the terminal first".to_string(),
        ]
    );
    assert_eq!(
        stub.params_of("SeedMemoryList"),
        [json!({
            "include_expired": true,
            "include_superseded": true,
            "include_deleted_stubs": true,
            "limit": 1000,
        })],
        "a prefix is looked up among every item"
    );
    assert_eq!(
        stub.params_of("SeedMemoryShow"),
        [json!({"id": DECISION_ID})]
    );

    assert_eq!(
        printed(&stub, &["memory", "show", FACT_ID]).await,
        [
            format!("id: {FACT_ID}"),
            "kind: fact".to_string(),
            "state: verified".to_string(),
            "scope: personal".to_string(),
            "written by: operator".to_string(),
            "verified by: operator".to_string(),
            "verified how: operator_direct".to_string(),
            "verified at: 2026-12-20T10:00:00.000000000Z".to_string(),
            "created: 2026-12-20T10:00:00.000000000Z".to_string(),
            "text:".to_string(),
            "The build runs on the hub.".to_string(),
            "Never on the laptop.".to_string(),
        ]
    );
    assert_eq!(
        stub.params_of("SeedMemoryList").len(),
        1,
        "a full id is asked for by itself"
    );

    let expired = printed(&stub, &["memory", "show", "3333"]).await;
    assert_eq!(expired[2], "state: expired");
    let deleted = printed(&stub, &["memory", "show", "5555"]).await;
    assert_eq!(deleted[2], "state: deleted");
    assert_eq!(
        deleted[deleted.len() - 2..],
        [
            "deleted at: 2026-12-22T09:00:00.000000000Z".to_string(),
            "text: (erased)".to_string()
        ]
    );
}

#[tokio::test]
async fn correct_sends_the_id_and_the_text_only_and_prints_both_ids() {
    let stub = stub_with_one_of_each().await;
    assert_eq!(
        printed(
            &stub,
            &[
                "memory",
                "correct",
                "1111",
                "--text",
                "The build runs on the hub only."
            ]
        )
        .await,
        [format!(
            "Corrected: the new item {NEW_ID} replaces {FACT_ID}."
        )]
    );
    assert_eq!(
        stub.params_of("SeedMemoryCorrect"),
        [json!({"target_id": FACT_ID, "text": "The build runs on the hub only."})]
    );

    let mut console = TestConsole {
        input: "Answer the hub by Monday\n".to_string(),
        ..TestConsole::default()
    };
    run_on(
        &stub,
        &mut console,
        &["memory", "correct", OBLIGATION_ID, "--text", "-"],
    )
    .await
    .expect("the correction is accepted");
    assert_eq!(
        stub.params_of("SeedMemoryCorrect")[1],
        json!({"target_id": OBLIGATION_ID, "text": "Answer the hub by Monday"})
    );
}

#[tokio::test]
async fn a_correction_the_daemon_refuses_is_shown_with_its_code_and_words() {
    let stub = stub_with_one_of_each().await;
    stub.script(&[Write::Refused(
        "personal_memory_contains_project_content",
        "personal memory must not name the project seedling",
    )]);
    assert_eq!(
        refused(
            &stub,
            &["memory", "correct", "1111", "--text", "seedling ships"]
        )
        .await,
        "personal_memory_contains_project_content: personal memory must not name the project seedling"
    );
    assert_eq!(
        refused(&stub, &["memory", "correct", "4444", "--text", "again"]).await,
        "memory_item_already_superseded: memory item 4444dddd-0000-0000-0000-000000000000 is already superseded"
    );
    assert_eq!(
        refused(
            &stub,
            &["memory", "show", "99999999-0000-0000-0000-000000000000"]
        )
        .await,
        "memory_item_not_found: memory item not found: 99999999-0000-0000-0000-000000000000"
    );
}

#[tokio::test]
async fn a_text_the_daemon_would_refuse_is_not_sent() {
    let stub = stub_with_one_of_each().await;
    assert_eq!(
        refused(&stub, &["memory", "correct", "1111", "--text", "   "]).await,
        "the text was not sent: memory text must not be blank"
    );
    let long = "x".repeat(4097);
    assert_eq!(
        refused(&stub, &["memory", "correct", "1111", "--text", &long]).await,
        "the text was not sent: memory text exceeds 4096 UTF-8 bytes"
    );
    assert_eq!(stub.methods_seen(), Vec::<String>::new());
}

#[tokio::test]
async fn a_correction_whose_answer_is_lost_is_not_sent_again() {
    let stub = stub_with_one_of_each().await;
    stub.script(&[Write::StoredThenLost]);
    assert_eq!(
        refused(
            &stub,
            &["memory", "correct", "1111", "--text", "The hub builds."]
        )
        .await,
        format!(
            "Memory correction not confirmed by the daemon (Connection closed by daemon); it was not sent again. `seed memory show {FACT_ID}` tells what the daemon holds."
        )
    );
    assert_eq!(stub.params_of("SeedMemoryCorrect").len(), 1);
}

#[tokio::test]
async fn delete_shows_the_item_asks_and_deletes_on_yes_only() {
    let stub = stub_with_one_of_each().await;
    let mut declined = TestConsole {
        interactive: true,
        answers: VecDeque::from(["n\n".to_string()]),
        ..TestConsole::default()
    };
    run_on(&stub, &mut declined, &["memory", "delete", "3333"])
        .await
        .expect("a declined deletion is no failure");
    assert_eq!(
        declined.asked,
        ["Delete this memory? Its text is erased and cannot be brought back. [y/N] "]
    );
    assert_eq!(declined.said[0], format!("id: {OBLIGATION_ID}"));
    assert_eq!(
        declined.said[declined.said.len() - 3..],
        [
            "text:".to_string(),
            "Answer the hub by Friday".to_string(),
            "Not deleted.".to_string()
        ]
    );
    assert_eq!(
        stub.params_of("SeedMemoryDelete"),
        Vec::<serde_json::Value>::new()
    );

    let mut accepted = TestConsole {
        interactive: true,
        answers: VecDeque::from(["y\n".to_string()]),
        ..TestConsole::default()
    };
    run_on(&stub, &mut accepted, &["memory", "delete", "3333"])
        .await
        .expect("the deletion is accepted");
    assert_eq!(accepted.asked.len(), 1);
    assert_eq!(
        accepted.said.last().map(String::as_str),
        Some("Deleted 3333cccc-0000-0000-0000-000000000000: its text is erased.")
    );
    assert_eq!(
        stub.params_of("SeedMemoryDelete"),
        [json!({"id": OBLIGATION_ID})]
    );
    assert_eq!(stub.items()[2].text, "");
}

#[tokio::test]
async fn delete_without_a_terminal_needs_yes_and_says_when_the_item_was_already_deleted() {
    let stub = stub_with_one_of_each().await;
    assert_eq!(
        refused(&stub, &["memory", "delete", "3333"]).await,
        "`seed memory delete` asks before it deletes and this is not an interactive terminal: nothing was deleted. Give --yes to delete without the question."
    );
    assert_eq!(stub.methods_seen(), Vec::<String>::new());

    let said = printed(&stub, &["memory", "delete", "3333", "--yes"]).await;
    assert_eq!(
        said.last().map(String::as_str),
        Some("Deleted 3333cccc-0000-0000-0000-000000000000: its text is erased.")
    );
    let again = printed(&stub, &["memory", "delete", "5555", "--yes"]).await;
    assert_eq!(
        again.last().map(String::as_str),
        Some("5555eeee-0000-0000-0000-000000000000 was already deleted.")
    );
    assert_eq!(
        stub.params_of("SeedMemoryDelete"),
        [json!({"id": OBLIGATION_ID}), json!({"id": DELETED_ID})]
    );
}

#[tokio::test]
async fn a_deletion_whose_answer_is_lost_is_not_sent_again() {
    let stub = stub_with_one_of_each().await;
    stub.script(&[Write::Lost]);
    assert_eq!(
        refused(&stub, &["memory", "delete", "1111", "--yes"]).await,
        format!(
            "Memory deletion not confirmed by the daemon (Connection closed by daemon); it was not sent again. `seed memory show {FACT_ID}` tells what the daemon holds."
        )
    );
    assert_eq!(stub.params_of("SeedMemoryDelete").len(), 1);
}

#[tokio::test]
async fn a_prefix_that_fits_no_item_or_several_says_so_and_sends_no_write() {
    let stub = MemoryStub::start(vec![
        item(0x7777_0001 << 96, SeedMemoryKind::Fact, "one"),
        item(0x7777_0002 << 96, SeedMemoryKind::Fact, "two"),
    ])
    .await;
    for line in [
        &["memory", "correct", "7777", "--text", "three"][..],
        &["memory", "delete", "7777", "--yes"][..],
        &["memory", "show", "7777"][..],
    ] {
        assert_eq!(
            refused(&stub, line).await,
            "`7777` matches more than one memory item; use more of the id"
        );
    }
    for line in [
        &["memory", "correct", "8888", "--text", "three"][..],
        &["memory", "delete", "8888", "--yes"][..],
    ] {
        assert_eq!(
            refused(&stub, line).await,
            "no memory item matches `8888` (`seed memory list --all` lists them)"
        );
    }
    assert_eq!(stub.params_of("SeedMemoryCorrect").len(), 0);
    assert_eq!(stub.params_of("SeedMemoryDelete").len(), 0);
    assert_eq!(stub.params_of("SeedMemoryShow").len(), 0);
}

/// The process is inside an agent session and the client carries no token:
/// the environment's answer alone refuses every subcommand, before the
/// delete's own check and before anything connects. `agent_session`'s tests
/// read the real environment in a child process.
#[tokio::test]
async fn every_subcommand_is_refused_before_connecting_when_the_process_is_inside_an_agent_session()
{
    let stub = stub_with_one_of_each().await;
    for line in [
        &["memory", "list"][..],
        &["memory", "show", "1111"][..],
        &["memory", "note", "--text", "x"][..],
        &["memory", "note", "--project", "seedling", "--text", "-"][..],
        &["memory", "correct", "1111", "--text", "x"][..],
        &["memory", "delete", "1111", "--yes"][..],
        &["memory", "delete", "1111"][..],
    ] {
        let mut client = stub.client();
        assert!(!client.is_session_attributed());
        let mut console = TestConsole::default();
        let error = run_in(parsed(line), &mut client, &mut console, now(), true)
            .await
            .expect_err("refused");
        assert_eq!(
            error,
            "`seed memory` is refused inside an agent session: the seed's memory is the operator's to note, read, correct and delete."
        );
        assert!(!client.is_connected());
        assert_eq!(console.said, Vec::<String>::new());
        assert_eq!(console.asked, Vec::<String>::new());
        assert_eq!(console.inputs_read, 0);
    }
    assert_eq!(stub.methods_seen(), Vec::<String>::new());

    // Outside an agent session the same command goes on to the daemon.
    let mut client = stub.client();
    let mut console = TestConsole::default();
    run_in(
        parsed(&["memory", "list"]),
        &mut client,
        &mut console,
        now(),
        false,
    )
    .await
    .expect("listed");
    assert!(
        stub.methods_seen().contains(&"SeedMemoryList".to_string()),
        "{:?}",
        stub.methods_seen()
    );
}

/// A client that carries a session token is refused too, whatever the
/// process's environment says. Only a test makes such a client: the
/// operator's client reads no token.
#[tokio::test]
async fn every_subcommand_is_refused_before_connecting_inside_an_agent_session() {
    let stub = stub_with_one_of_each().await;
    for line in [
        &["memory", "list"][..],
        &["memory", "show", "1111"][..],
        &["memory", "note", "--text", "x"][..],
        &["memory", "note", "--project", "seedling", "--text", "-"][..],
        &["memory", "correct", "1111", "--text", "x"][..],
        &["memory", "delete", "1111", "--yes"][..],
    ] {
        let mut client = stub.client().with_session_token(Some("synthetic-token"));
        let mut console = TestConsole::default();
        let error = run_at(parsed(line), &mut client, &mut console, now())
            .await
            .expect_err("refused");
        assert_eq!(
            error,
            "`seed memory` is refused inside an agent session: the seed's memory is the operator's to note, read, correct and delete."
        );
        assert!(!client.is_connected());
        assert_eq!(console.said, Vec::<String>::new());
        assert_eq!(console.inputs_read, 0);
    }
    assert_eq!(stub.methods_seen(), Vec::<String>::new());
}

#[tokio::test]
async fn a_daemon_that_does_not_serve_the_memory_says_so_and_is_asked_nothing_else() {
    let stub = stub_with_one_of_each().await;
    stub.serve_only(Some(&[
        "GetDaemonCapabilities",
        "ListProjects",
        "SeedMemoryList",
        "SeedMemoryShow",
    ]));
    for line in [
        &["memory", "list"][..],
        &["memory", "show", "1111"][..],
        &["memory", "note", "--text", "x"][..],
        &["memory", "correct", "1111", "--text", "x"][..],
        &["memory", "delete", "1111", "--yes"][..],
    ] {
        assert_eq!(
            refused(&stub, line).await,
            "`seed memory`: this daemon does not serve it"
        );
    }
    assert_eq!(stub.methods_seen(), ["GetDaemonCapabilities"; 5]);

    stub.serve_only(None);
    assert_eq!(printed(&stub, &["memory", "list"]).await.len(), 2);
}

const PROJECT_ID: &str = "00000000-0000-0000-0000-00000000beef";

/// What the daemon says of a personal note that speaks of a project.
const PERSONAL_REFUSAL_DETAIL: &str = "personal memory names a registered project, basename, or git remote token; store project-specific knowledge in a project scope instead";

#[test]
fn note_parses_its_scope_its_kind_and_its_text_and_refuses_the_rest_in_a_sentence() {
    assert_eq!(
        parsed(&["memory", "note", "--text", "the hub builds"]),
        MemoryCommand::Note {
            project: None,
            kind: SeedMemoryKind::Fact,
            text: TextSource::Given("the hub builds".into())
        }
    );
    assert_eq!(
        parsed(&["memory", "note", "--personal", "--text", "-"]),
        MemoryCommand::Note {
            project: None,
            kind: SeedMemoryKind::Fact,
            text: TextSource::StandardInput
        }
    );
    assert_eq!(
        parsed(&[
            "memory",
            "note",
            "--text",
            "ship first",
            "--kind",
            "decision",
            "--project",
            "seedling"
        ]),
        MemoryCommand::Note {
            project: Some("seedling".into()),
            kind: SeedMemoryKind::Decision,
            text: TextSource::Given("ship first".into())
        }
    );
    assert_eq!(
        parsed(&["memory", "note", "--kind", "obligation", "--text", "x"]),
        MemoryCommand::Note {
            project: None,
            kind: SeedMemoryKind::Obligation,
            text: TextSource::Given("x".into())
        }
    );

    assert_eq!(
        parse_error(&["memory", "note"]),
        "`seed memory note` needs `--text <TEXT|->`"
    );
    assert_eq!(
        parse_error(&["memory", "note", "--personal", "--kind", "fact"]),
        "`seed memory note` needs `--text <TEXT|->`"
    );
    assert_eq!(
        parse_error(&["memory", "note", "--text"]),
        "`--text` needs a value"
    );
    for both in [
        &[
            "memory",
            "note",
            "--personal",
            "--project",
            "x",
            "--text",
            "y",
        ][..],
        &[
            "memory",
            "note",
            "--project",
            "x",
            "--personal",
            "--text",
            "y",
        ][..],
    ] {
        assert_eq!(
            parse_error(both),
            "`seed memory note` takes one of `--personal` and `--project`"
        );
    }
    assert_eq!(
        parse_error(&["memory", "note", "--project"]),
        "`--project` needs a value"
    );
    assert_eq!(
        parse_error(&["memory", "note", "--kind", "rumour", "--text", "y"]),
        "unknown kind `rumour` (fact, decision or obligation)"
    );
    assert_eq!(
        parse_error(&["memory", "note", "--kind"]),
        "`--kind` needs a value"
    );
    for (twice, said) in [
        (
            &["memory", "note", "--text", "a", "--text", "b"][..],
            "`--text` is given twice",
        ),
        (
            &["memory", "note", "--kind", "fact", "--kind", "fact"][..],
            "`--kind` is given twice",
        ),
        (
            &["memory", "note", "--personal", "--personal"][..],
            "`--personal` is given twice",
        ),
        (
            &["memory", "note", "--project", "a", "--project", "b"][..],
            "`--project` is given twice",
        ),
    ] {
        assert_eq!(parse_error(twice), said);
    }
    assert_eq!(
        parse_error(&["memory", "note", "--text", "a", "--yes"]),
        "unknown flag `--yes` to `seed memory note`"
    );
    assert_eq!(
        parse_error(&["memory", "note", "--text", "a", "b"]),
        "unexpected argument `b`"
    );
    assert_eq!(
        parse_error(&["memory", "note", "a", "--text", "b"]),
        "unexpected argument `a`"
    );
}

#[test]
fn the_usage_of_the_binary_names_the_note_subcommand() {
    let line = "  seed memory note [--personal | --project <name-or-id>] [--kind fact|decision|obligation] --text <TEXT|->";
    assert!(
        crate::portable_cli::USAGE
            .lines()
            .any(|usage| usage == line),
        "the usage has no line `{line}`"
    );
}

#[tokio::test]
async fn a_personal_note_sends_its_scope_kind_text_and_the_operators_claim_and_nothing_else() {
    let stub = stub_with_one_of_each().await;
    assert_eq!(
        printed(&stub, &["memory", "note", "--text", "The hub builds."]).await,
        [format!("Noted {NEW_ID}: fact, verified, personal.")]
    );
    assert_eq!(
        stub.params_of("SeedMemoryNote"),
        [json!({
            "scope": {"kind": "personal"},
            "kind": "fact",
            "text": "The hub builds.",
            "claim_operator_direct": true,
        })]
    );
    assert_eq!(
        stub.methods_seen(),
        ["GetDaemonCapabilities", "SeedMemoryNote"],
        "a personal note asks for no project"
    );
    let stored = &stub.items()[0];
    assert_eq!(stored.id.to_string(), NEW_ID);
    assert_eq!(stored.verified_how.as_deref(), Some("operator_direct"));

    assert_eq!(
        printed(
            &stub,
            &[
                "memory",
                "note",
                "--personal",
                "--kind",
                "obligation",
                "--text",
                "Answer by Monday"
            ]
        )
        .await,
        ["Noted c0de0002-0000-0000-0000-000000000000: obligation, verified, personal."]
    );
    assert_eq!(
        stub.params_of("SeedMemoryNote")[1],
        json!({
            "scope": {"kind": "personal"},
            "kind": "obligation",
            "text": "Answer by Monday",
            "claim_operator_direct": true,
        })
    );
}

#[tokio::test]
async fn a_project_note_is_sent_with_the_id_of_the_project_its_name_or_its_id_finds() {
    let stub = stub_with_one_of_each().await;
    assert_eq!(
        printed(
            &stub,
            &[
                "memory",
                "note",
                "--project",
                "Seedling",
                "--kind",
                "decision",
                "--text",
                "Ship the terminal first"
            ]
        )
        .await,
        [format!(
            "Noted {NEW_ID}: decision, verified, project seedling."
        )]
    );
    assert_eq!(
        stub.params_of("SeedMemoryNote"),
        [json!({
            "scope": {"kind": "project", "project_id": PROJECT_ID},
            "kind": "decision",
            "text": "Ship the terminal first",
            "claim_operator_direct": true,
        })]
    );
    assert_eq!(
        stub.methods_seen(),
        ["GetDaemonCapabilities", "ListProjects", "SeedMemoryNote"],
        "the project is found after the daemon said what it serves and before the note is sent"
    );

    printed(
        &stub,
        &["memory", "note", "--project", PROJECT_ID, "--text", "by id"],
    )
    .await;
    assert_eq!(
        stub.params_of("SeedMemoryNote")[1],
        json!({
            "scope": {"kind": "project", "project_id": PROJECT_ID},
            "kind": "fact",
            "text": "by id",
            "claim_operator_direct": true,
        })
    );
}

#[tokio::test]
async fn a_note_for_a_project_no_name_or_more_than_one_name_fits_sends_nothing() {
    let stub = stub_with_one_of_each().await;
    assert_eq!(
        refused(
            &stub,
            &["memory", "note", "--project", "orchard", "--text", "x"]
        )
        .await,
        "no project is named `orchard`"
    );
    stub.set_projects(&[
        (PROJECT, "seedling"),
        (uuid::Uuid::from_u128(0xFEED), "Seedling"),
    ]);
    assert_eq!(
        refused(
            &stub,
            &["memory", "note", "--project", "seedling", "--text", "x"]
        )
        .await,
        "more than one project is named `seedling`; give its id"
    );
    assert_eq!(
        stub.methods_seen(),
        [
            "GetDaemonCapabilities",
            "ListProjects",
            "GetDaemonCapabilities",
            "ListProjects"
        ]
    );
}

#[tokio::test]
async fn a_note_reads_standard_input_whole_and_takes_one_line_end_off() {
    let stub = stub_with_one_of_each().await;
    let mut console = TestConsole {
        input: "The hub builds.\nNever the laptop.\r\n".to_string(),
        ..TestConsole::default()
    };
    run_on(&stub, &mut console, &["memory", "note", "--text", "-"])
        .await
        .expect("the note is accepted");
    assert_eq!(console.inputs_read, 1);
    assert_eq!(
        stub.params_of("SeedMemoryNote"),
        [json!({
            "scope": {"kind": "personal"},
            "kind": "fact",
            "text": "The hub builds.\nNever the laptop.",
            "claim_operator_direct": true,
        })]
    );
}

#[tokio::test]
async fn a_note_whose_text_the_daemon_would_refuse_is_not_sent_and_nothing_connects() {
    let stub = stub_with_one_of_each().await;
    assert_eq!(
        refused(&stub, &["memory", "note", "--text", " \t "]).await,
        "the text was not sent: memory text must not be blank"
    );
    let mut console = TestConsole {
        input: "\n".to_string(),
        ..TestConsole::default()
    };
    assert_eq!(
        run_on(
            &stub,
            &mut console,
            &["memory", "note", "--project", "seedling", "--text", "-"]
        )
        .await,
        Err("the text was not sent: memory text must not be blank".to_string())
    );
    let long = "x".repeat(4097);
    assert_eq!(
        refused(&stub, &["memory", "note", "--text", &long]).await,
        "the text was not sent: memory text exceeds 4096 UTF-8 bytes"
    );
    assert_eq!(stub.methods_seen(), Vec::<String>::new());
}

#[tokio::test]
async fn a_refused_personal_note_that_speaks_of_a_project_is_followed_by_the_way_out() {
    let stub = stub_with_one_of_each().await;
    stub.script(&[
        Write::Refused(
            "personal_memory_contains_project_content",
            PERSONAL_REFUSAL_DETAIL,
        ),
        Write::Refused(
            "memory_author_conflict",
            "claim_operator_direct requires operator authentication",
        ),
        Write::Refused(
            "personal_memory_contains_project_content",
            "personal memory names a project; give --project <name> instead",
        ),
    ]);
    assert_eq!(
        refused(&stub, &["memory", "note", "--text", "seedling ships"]).await,
        format!(
            "personal_memory_contains_project_content: {PERSONAL_REFUSAL_DETAIL}\n`seed memory note --project <name>` keeps the note with a project."
        )
    );
    assert_eq!(
        stub.params_of("SeedMemoryNote").len(),
        1,
        "the refused note is not sent again with another scope"
    );
    assert_eq!(
        refused(&stub, &["memory", "note", "--text", "seedling ships"]).await,
        "memory_author_conflict: claim_operator_direct requires operator authentication"
    );
    assert_eq!(
        refused(&stub, &["memory", "note", "--text", "seedling ships"]).await,
        "personal_memory_contains_project_content: personal memory names a project; give --project <name> instead",
        "the daemon's own words name the way out: nothing is added"
    );
    assert_eq!(stub.items().len(), 5, "no refused note was stored");
}

#[tokio::test]
async fn a_note_whose_answer_is_lost_is_sent_once_and_names_no_id() {
    let stub = stub_with_one_of_each().await;
    stub.script(&[Write::StoredThenLost]);
    assert_eq!(
        refused(&stub, &["memory", "note", "--text", "The hub builds."]).await,
        "Memory note not confirmed by the daemon (Connection closed by daemon); it was not sent again. The daemon may hold it: `seed memory list` shows it if it does."
    );
    assert_eq!(stub.params_of("SeedMemoryNote").len(), 1);
    assert_eq!(stub.items()[0].text, "The hub builds.");
    assert_eq!(
        printed(&stub, &["memory", "list"]).await[0],
        row(&[
            "c0de0001",
            "fact    ",
            "verified           ",
            "personal",
            "The hub builds."
        ])
    );
}

#[tokio::test]
async fn a_daemon_that_serves_the_memory_without_the_note_says_so_in_one_line() {
    let stub = stub_with_one_of_each().await;
    stub.serve_only(Some(&[
        "GetDaemonCapabilities",
        "ListProjects",
        "SeedMemoryList",
        "SeedMemoryShow",
        "SeedMemoryCorrect",
        "SeedMemoryDelete",
    ]));
    for line in [
        &["memory", "note", "--text", "x"][..],
        &["memory", "note", "--project", "orchard", "--text", "x"][..],
    ] {
        assert_eq!(
            refused(&stub, line).await,
            "`seed memory note`: this daemon does not serve it"
        );
    }
    assert_eq!(stub.methods_seen(), ["GetDaemonCapabilities"; 2]);
    assert_eq!(printed(&stub, &["memory", "list"]).await.len(), 2);

    // A daemon that sends no list is asked, and answers that it has no such
    // method.
    stub.serve_only(None);
    stub.forget_the_note_method();
    assert_eq!(
        refused(&stub, &["memory", "note", "--text", "x"]).await,
        "`seed memory note`: this daemon does not serve it"
    );
    assert_eq!(stub.params_of("SeedMemoryNote").len(), 1);
    assert_eq!(stub.items().len(), 5);
}
