//! `seed memory` (#1380 lane 24, D2): the operator reads, writes, corrects and
//! deletes the seed's memory from the command line. Five subcommands, each one
//! or two requests to the daemon; nothing of an item's text is run or written
//! to a file here.

use crate::client::{ClientError, DaemonClient};
use crate::seed_memory::{
    DELETE_QUESTION, KnownProject, field_lines, first_line, list_params, pick_item, refusal_line,
    scope_label, short_id, state_label,
};
use crate::served_methods::DaemonFeature;
use rsi_common::seed_memory::{
    ERR_PERSONAL_CONTAINS_PROJECT, SEED_MEMORY_LIST_DEFAULT_LIMIT, SEED_MEMORY_LIST_MAX_LIMIT,
    SeedMemoryCorrectParams, SeedMemoryItem, SeedMemoryKind, SeedMemoryNoteParams, SeedMemoryScope,
    SeedMemoryScopeKind, SeedMemoryState, validate_memory_text,
};
use std::io::{IsTerminal, Read, Write};

/// The one sentence an agent session reads for every `seed memory` command.
pub const AGENT_REFUSAL: &str = "`seed memory` is refused inside an agent session: the seed's memory is the operator's to note, read, correct and delete.";

/// The most characters of an item's first line a `seed memory list` row shows.
const LIST_TEXT_CHARS: usize = 72;

/// Where the text of a correction or of a new note comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextSource {
    /// The text given after `--text`.
    Given(String),
    /// `--text -`: all of standard input.
    StandardInput,
}

/// The scope `seed memory list` asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopeChoice {
    All,
    Personal,
    /// A project by its name or its id.
    Project(String),
}

/// One parsed `seed memory` subcommand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemoryCommand {
    List {
        scope: ScopeChoice,
        kind: Option<SeedMemoryKind>,
        all: bool,
    },
    Show {
        id: String,
    },
    Note {
        /// The project by its name or its id; `None` is the personal scope.
        project: Option<String>,
        kind: SeedMemoryKind,
        text: TextSource,
    },
    Correct {
        id: String,
        text: TextSource,
    },
    Delete {
        id: String,
        yes: bool,
    },
}

/// The value that follows `flag`.
fn value_of<'a>(flag: &str, rest: &mut std::slice::Iter<'a, String>) -> Result<&'a str, String> {
    rest.next()
        .map(String::as_str)
        .ok_or_else(|| format!("`{flag}` needs a value"))
}

fn parse_list(args: &[String]) -> Result<MemoryCommand, String> {
    let mut scope = ScopeChoice::All;
    let mut kind = None;
    let mut all = false;
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--all" => all = true,
            "--personal" | "--project" if scope != ScopeChoice::All => {
                return Err("`seed memory list` takes one of `--personal` and `--project`".into());
            }
            "--personal" => scope = ScopeChoice::Personal,
            "--project" => scope = ScopeChoice::Project(value_of("--project", &mut rest)?.into()),
            "--kind" => {
                let raw = value_of("--kind", &mut rest)?;
                kind =
                    Some(SeedMemoryKind::parse(raw).map_err(|_| {
                        format!("unknown kind `{raw}` (fact, decision or obligation)")
                    })?);
            }
            other => return Err(format!("unknown argument `{other}` to `seed memory list`")),
        }
    }
    Ok(MemoryCommand::List { scope, kind, all })
}

/// The one `<id>` of a subcommand that takes nothing else.
fn parse_show(args: &[String]) -> Result<MemoryCommand, String> {
    match args {
        [id] if !id.starts_with('-') => Ok(MemoryCommand::Show { id: id.clone() }),
        [] => Err("`seed memory show` needs an id".into()),
        [flag] => Err(format!("unknown flag `{flag}` to `seed memory show`")),
        [_, extra, ..] => Err(format!("unexpected argument `{extra}`")),
    }
}

fn parse_correct(args: &[String]) -> Result<MemoryCommand, String> {
    let mut id = None;
    let mut text = None;
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--text" if text.is_some() => return Err("`--text` is given twice".into()),
            "--text" => {
                text = Some(match value_of("--text", &mut rest)? {
                    "-" => TextSource::StandardInput,
                    given => TextSource::Given(given.to_string()),
                });
            }
            flag if flag.starts_with('-') => {
                return Err(format!("unknown flag `{flag}` to `seed memory correct`"));
            }
            value if id.is_none() => id = Some(value.to_string()),
            extra => return Err(format!("unexpected argument `{extra}`")),
        }
    }
    let id = id.ok_or("`seed memory correct` needs an id")?;
    let text = text.ok_or("`seed memory correct` needs `--text <TEXT|->`")?;
    Ok(MemoryCommand::Correct { id, text })
}

/// `seed memory note`: a scope (personal when none is given), a kind (a fact
/// when none is given) and the text.
fn parse_note(args: &[String]) -> Result<MemoryCommand, String> {
    let mut personal = false;
    let mut project = None;
    let mut kind = None;
    let mut text = None;
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--personal" if personal => return Err("`--personal` is given twice".into()),
            "--project" if project.is_some() => return Err("`--project` is given twice".into()),
            "--personal" | "--project" if personal || project.is_some() => {
                return Err("`seed memory note` takes one of `--personal` and `--project`".into());
            }
            "--personal" => personal = true,
            "--project" => project = Some(value_of("--project", &mut rest)?.to_string()),
            "--kind" if kind.is_some() => return Err("`--kind` is given twice".into()),
            "--kind" => {
                let raw = value_of("--kind", &mut rest)?;
                kind =
                    Some(SeedMemoryKind::parse(raw).map_err(|_| {
                        format!("unknown kind `{raw}` (fact, decision or obligation)")
                    })?);
            }
            "--text" if text.is_some() => return Err("`--text` is given twice".into()),
            "--text" => {
                text = Some(match value_of("--text", &mut rest)? {
                    "-" => TextSource::StandardInput,
                    given => TextSource::Given(given.to_string()),
                });
            }
            flag if flag.starts_with('-') => {
                return Err(format!("unknown flag `{flag}` to `seed memory note`"));
            }
            extra => return Err(format!("unexpected argument `{extra}`")),
        }
    }
    let text = text.ok_or("`seed memory note` needs `--text <TEXT|->`")?;
    let kind = kind.unwrap_or(SeedMemoryKind::Fact);
    Ok(MemoryCommand::Note {
        project,
        kind,
        text,
    })
}

fn parse_delete(args: &[String]) -> Result<MemoryCommand, String> {
    let mut id = None;
    let mut yes = false;
    for arg in args {
        match arg.as_str() {
            "--yes" => yes = true,
            flag if flag.starts_with('-') => {
                return Err(format!("unknown flag `{flag}` to `seed memory delete`"));
            }
            value if id.is_none() => id = Some(value.to_string()),
            extra => return Err(format!("unexpected argument `{extra}`")),
        }
    }
    let id = id.ok_or("`seed memory delete` needs an id")?;
    Ok(MemoryCommand::Delete { id, yes })
}

/// Parse `args` (without the program name). `None` when the first argument is
/// not `memory`.
///
/// # Errors
///
/// A sentence for the operator; the caller prints the usage after it.
#[must_use]
pub fn parse(args: &[String]) -> Option<Result<MemoryCommand, String>> {
    let (command, rest) = args.split_first()?;
    if command != "memory" {
        return None;
    }
    Some(parse_memory(rest))
}

/// Parse what follows `seed memory`.
fn parse_memory(args: &[String]) -> Result<MemoryCommand, String> {
    let (sub, rest) = args
        .split_first()
        .ok_or("`seed memory` needs `list`, `show`, `note`, `correct` or `delete`")?;
    match sub.as_str() {
        "list" => parse_list(rest),
        "show" => parse_show(rest),
        "note" => parse_note(rest),
        "correct" => parse_correct(rest),
        "delete" => parse_delete(rest),
        other => Err(format!(
            "unknown `seed memory` subcommand `{other}` (try `list`, `show`, `note`, `correct` or `delete`)"
        )),
    }
}

/// Where `seed memory` prints, asks and reads.
pub trait MemoryConsole {
    /// Whether a person can answer here (standard input and output are
    /// terminals).
    fn interactive(&self) -> bool;
    /// Print one line.
    fn say(&mut self, line: &str);
    /// Print `question` and read one line; `None` at the end of the input.
    fn ask(&mut self, question: &str) -> Option<String>;
    /// All of standard input.
    ///
    /// # Errors
    ///
    /// The read error.
    fn read_input(&mut self) -> std::io::Result<String>;
}

/// The operator's own terminal.
pub struct TerminalConsole;

impl MemoryConsole for TerminalConsole {
    fn interactive(&self) -> bool {
        std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
    }

    fn say(&mut self, line: &str) {
        println!("{line}");
    }

    fn ask(&mut self, question: &str) -> Option<String> {
        print!("{question}");
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        match std::io::stdin().read_line(&mut line) {
            Ok(0) | Err(_) => None,
            Ok(_) => Some(line),
        }
    }

    fn read_input(&mut self) -> std::io::Result<String> {
        let mut text = String::new();
        std::io::stdin().read_to_string(&mut text)?;
        Ok(text)
    }
}

/// The projects the daemon knows, for the scope of a row. A daemon that does
/// not answer the list leaves every project to be shown by its id.
async fn known_projects(client: &mut DaemonClient) -> Vec<KnownProject> {
    let Ok(projects) = client.list_projects().await else {
        return Vec::new();
    };
    crate::seed_memory::known_projects(&projects)
}

/// The projects, read only when an item of `items` belongs to one.
async fn projects_for(client: &mut DaemonClient, items: &[SeedMemoryItem]) -> Vec<KnownProject> {
    if items.iter().all(|item| item.scope_project_id.is_none()) {
        return Vec::new();
    }
    known_projects(client).await
}

/// The project `name` names: its id, or its name whatever the case.
fn pick_project(projects: &[KnownProject], name: &str) -> Result<uuid::Uuid, String> {
    let by_id = uuid::Uuid::parse_str(name.trim()).ok();
    let matches: Vec<&KnownProject> = projects
        .iter()
        .filter(|project| Some(project.id) == by_id || project.name.eq_ignore_ascii_case(name))
        .collect();
    match matches.as_slice() {
        [one] => Ok(one.id),
        [] => Err(format!("no project is named `{name}`")),
        _ => Err(format!(
            "more than one project is named `{name}`; give its id"
        )),
    }
}

/// The widest of `cells`, in characters.
fn widest(cells: impl Iterator<Item = usize>) -> usize {
    cells.max().unwrap_or(0)
}

/// The `seed memory list` rows of `items`: the start of the id, the kind, the
/// state, the scope and the first line of the text, in columns two spaces
/// apart.
fn list_rows(
    items: &[SeedMemoryItem],
    projects: &[KnownProject],
    now: chrono::DateTime<chrono::Utc>,
) -> Vec<String> {
    let states: Vec<String> = items.iter().map(|item| state_label(item, now)).collect();
    let scopes: Vec<String> = items
        .iter()
        .map(|item| scope_label(item, projects))
        .collect();
    let kind_width = widest(items.iter().map(|item| item.kind.as_str().len()));
    let state_width = widest(states.iter().map(|state| state.chars().count()));
    let scope_width = widest(scopes.iter().map(|scope| scope.chars().count()));
    items
        .iter()
        .zip(states.iter().zip(&scopes))
        .map(|(item, (state, scope))| {
            let row = format!(
                "{}  {:<kind_width$}  {state:<state_width$}  {scope:<scope_width$}  {}",
                short_id(item.id),
                item.kind.as_str(),
                first_line(&item.text, LIST_TEXT_CHARS),
            );
            row.trim_end().to_string()
        })
        .collect()
}

/// The filters of a list, in words, for the line of an empty list.
fn filters_in_words(scope: &ScopeChoice, kind: Option<SeedMemoryKind>, all: bool) -> String {
    let scope = match scope {
        ScopeChoice::All => "every scope".to_string(),
        ScopeChoice::Personal => "the personal scope".to_string(),
        ScopeChoice::Project(name) => format!("the project `{name}`"),
    };
    let kind = match kind {
        Some(kind) => format!("kind {}", kind.as_str()),
        None => "every kind".to_string(),
    };
    let history = if all {
        "with expired, superseded and deleted items"
    } else {
        "without expired, superseded and deleted items (`--all` adds them)"
    };
    format!("{scope}, {kind}, {history}")
}

async fn run_list(
    client: &mut DaemonClient,
    console: &mut dyn MemoryConsole,
    scope: ScopeChoice,
    kind: Option<SeedMemoryKind>,
    all: bool,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<(), String> {
    let mut projects = Vec::new();
    let wire_scope = match &scope {
        ScopeChoice::All => None,
        ScopeChoice::Personal => Some(SeedMemoryScope::Personal),
        ScopeChoice::Project(name) => {
            projects = known_projects(client).await;
            let project_id = pick_project(&projects, name)?;
            Some(SeedMemoryScope::Project { project_id })
        }
    };
    let shown = SEED_MEMORY_LIST_DEFAULT_LIMIT;
    let params = list_params(wire_scope, kind, all, Some(shown + 1));
    let mut items = client
        .seed_memory_list(&params)
        .await
        .map_err(|error| refusal_line(&error))?
        .items;
    let cut = items.len() > shown;
    items.truncate(shown);
    if items.is_empty() {
        console.say(&format!(
            "No memory item: {}.",
            filters_in_words(&scope, kind, all)
        ));
        return Ok(());
    }
    if projects.is_empty() {
        projects = projects_for(client, &items).await;
    }
    for row in list_rows(&items, &projects, now) {
        console.say(&row);
    }
    if cut {
        console.say(&format!(
            "The list is cut at {shown} items: there are more. Narrow it with --personal, --project or --kind."
        ));
    }
    Ok(())
}

/// The item `name` names. A full id is asked for by itself; a prefix is
/// looked up among every item the daemon lists, the history included.
async fn resolve(client: &mut DaemonClient, name: &str) -> Result<uuid::Uuid, String> {
    if let Ok(id) = uuid::Uuid::parse_str(name.trim()) {
        return Ok(id);
    }
    let params = list_params(None, None, true, Some(SEED_MEMORY_LIST_MAX_LIMIT));
    let items = client
        .seed_memory_list(&params)
        .await
        .map_err(|error| refusal_line(&error))?
        .items;
    let picked = pick_item(&items, name).map(|item| item.id);
    if picked.is_err() && items.len() >= SEED_MEMORY_LIST_MAX_LIMIT {
        return Err(format!(
            "`{}` was looked for among the newest {SEED_MEMORY_LIST_MAX_LIMIT} items only: give the full id",
            name.trim()
        ));
    }
    picked
}

/// The state of a shown item: the daemon says whether it is expired.
fn shown_state(item: &SeedMemoryItem, is_expired: bool) -> String {
    if is_expired {
        return "expired".to_string();
    }
    match item.state {
        SeedMemoryState::Unverified => "unverified".to_string(),
        SeedMemoryState::Verified => "verified".to_string(),
        SeedMemoryState::Superseded => "superseded".to_string(),
        SeedMemoryState::DeletedStub => "deleted".to_string(),
    }
}

/// Read one item and print every field that is set, then the text whole.
async fn show(
    client: &mut DaemonClient,
    console: &mut dyn MemoryConsole,
    id: uuid::Uuid,
) -> Result<SeedMemoryItem, String> {
    let shown = client
        .seed_memory_show(id)
        .await
        .map_err(|error| refusal_line(&error))?;
    let item = shown.item;
    let projects = projects_for(client, std::slice::from_ref(&item)).await;
    let state = shown_state(&item, shown.is_expired);
    for (name, value) in field_lines(&item, &state, &projects) {
        console.say(&format!("{name}: {value}"));
    }
    if item.state == SeedMemoryState::DeletedStub {
        console.say("text: (erased)");
        return Ok(item);
    }
    console.say("text:");
    for line in item.text.lines() {
        console.say(line);
    }
    Ok(item)
}

/// What the operator reads after a write (`what`) whose answer did not come.
/// The daemon may have applied it, so it is not called failed and is not sent
/// again.
fn not_confirmed(what: &str, id: uuid::Uuid, error: &ClientError) -> String {
    format!(
        "{what} not confirmed by the daemon ({error}); it was not sent again. `seed memory show {id}` tells what the daemon holds."
    )
}

/// A failed write as the operator reads it.
fn write_failure(what: &str, id: uuid::Uuid, error: &ClientError) -> String {
    if error.outcome_unknown() {
        return not_confirmed(what, id, error);
    }
    refusal_line(error)
}

/// The text of a correction or of a new note, checked as the daemon checks
/// it.
fn correction_text(console: &mut dyn MemoryConsole, source: TextSource) -> Result<String, String> {
    let text = match source {
        TextSource::Given(text) => text,
        TextSource::StandardInput => {
            let read = console
                .read_input()
                .map_err(|error| format!("standard input could not be read: {error}"))?;
            read.strip_suffix('\n')
                .map(|text| text.strip_suffix('\r').unwrap_or(text))
                .unwrap_or(&read)
                .to_string()
        }
    };
    validate_memory_text(&text).map_err(|why| format!("the text was not sent: {why}"))?;
    Ok(text)
}

async fn run_correct(
    client: &mut DaemonClient,
    console: &mut dyn MemoryConsole,
    name: &str,
    text: String,
) -> Result<(), String> {
    let target_id = resolve(client, name).await?;
    let params = SeedMemoryCorrectParams {
        target_id,
        text,
        kind: None,
        scope: None,
    };
    let result = client
        .seed_memory_correct(&params)
        .await
        .map_err(|error| write_failure("Memory correction", target_id, &error))?;
    console.say(&format!(
        "Corrected: the new item {} replaces {}.",
        result.item.id, result.superseded_item.id
    ));
    Ok(())
}

/// The method a new note is sent with.
const NOTE_METHOD: &str = "SeedMemoryNote";

/// The way out the operator reads after the daemon refused a personal note
/// for what it says of a project.
const PROJECT_WAY_OUT: &str = "`seed memory note --project <name>` keeps the note with a project.";

/// What the operator reads from a daemon that serves the memory's other
/// methods and not the one a new note is sent with.
fn note_not_served() -> String {
    format!(
        "`seed memory note`: {}",
        crate::action_registry::NOT_SERVED_REASON
    )
}

/// A note the daemon did not answer with an item, as the operator reads it.
/// A lost answer is not called a failure and names no id: the daemon may hold
/// the note, and the list shows it. A refused personal note that speaks of a
/// project is followed by the way out, unless the daemon's words name it.
fn note_failure(error: &ClientError) -> String {
    if error.outcome_unknown() {
        return format!(
            "Memory note not confirmed by the daemon ({error}); it was not sent again. The daemon may hold it: `seed memory list` shows it if it does."
        );
    }
    if error.is_method_not_found() {
        return note_not_served();
    }
    let refusal = refusal_line(error);
    if error.data_code() != Some(ERR_PERSONAL_CONTAINS_PROJECT) || refusal.contains("--project") {
        return refusal;
    }
    format!("{refusal}\n{PROJECT_WAY_OUT}")
}

/// The scope the daemon answered for a new note: `personal`, or the project
/// by its name.
fn noted_scope(item: &SeedMemoryItem, projects: &[KnownProject]) -> String {
    if item.scope_kind == SeedMemoryScopeKind::Personal {
        return "personal".to_string();
    }
    format!("project {}", scope_label(item, projects))
}

/// Sends one new note as the operator's own and prints what the daemon
/// answered. `project` is looked up as `seed memory list --project` does.
async fn run_note(
    client: &mut DaemonClient,
    console: &mut dyn MemoryConsole,
    project: Option<&str>,
    kind: SeedMemoryKind,
    text: String,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<(), String> {
    if client.method_refused(NOTE_METHOD) {
        return Err(note_not_served());
    }
    let mut projects = Vec::new();
    let scope = match project {
        None => SeedMemoryScope::Personal,
        Some(name) => {
            projects = known_projects(client).await;
            let project_id = pick_project(&projects, name)?;
            SeedMemoryScope::Project { project_id }
        }
    };
    let params = SeedMemoryNoteParams {
        scope,
        kind,
        text,
        author_kind: None,
        claim_operator_direct: true,
        author_session_id: None,
        author_model: None,
        source_session_id: None,
        source_event_sequence: None,
        source_byte_start: None,
        source_byte_end: None,
    };
    let item = client
        .seed_memory_note(&params)
        .await
        .map_err(|error| note_failure(&error))?
        .item;
    console.say(&format!(
        "Noted {}: {}, {}, {}.",
        item.id,
        item.kind.as_str(),
        state_label(&item, now),
        noted_scope(&item, &projects)
    ));
    Ok(())
}

/// Whether the operator answered yes to the deletion.
fn confirmed(console: &mut dyn MemoryConsole) -> bool {
    let Some(answer) = console.ask(&format!("{DELETE_QUESTION} [y/N] ")) else {
        return false;
    };
    matches!(answer.trim(), "y" | "Y" | "yes")
}

async fn run_delete(
    client: &mut DaemonClient,
    console: &mut dyn MemoryConsole,
    name: &str,
    yes: bool,
) -> Result<(), String> {
    let id = resolve(client, name).await?;
    show(client, console, id).await?;
    if !yes && !confirmed(console) {
        console.say("Not deleted.");
        return Ok(());
    }
    let result = client
        .seed_memory_delete(id)
        .await
        .map_err(|error| write_failure("Memory deletion", id, &error))?;
    if result.already_deleted {
        console.say(&format!("{id} was already deleted."));
        return Ok(());
    }
    console.say(&format!("Deleted {id}: its text is erased."));
    Ok(())
}

/// Read what the daemon serves, so that a daemon without the memory methods
/// is told apart before anything is asked of it. A daemon that does not
/// answer the capabilities sends no list, and the commands are tried.
async fn served(client: &mut DaemonClient) -> bool {
    let _ = client.get_daemon_capabilities().await;
    DaemonFeature::SeedMemory.offered(client.socket_path())
}

async fn connect(client: &mut DaemonClient) -> Result<(), String> {
    client.connect().await.map_err(|error| {
        format!(
            "{} ({error})",
            crate::app::daemon_recovery::daemon_unreachable_line(client.socket_path())
        )
    })
}

/// Run one `seed memory` subcommand against the daemon.
///
/// Every subcommand is refused when the process is inside an agent session
/// ([`crate::agent_session::inside_agent_session`]), before anything else
/// and before anything connects.
///
/// # Errors
///
/// A message for the operator: the refusal inside an agent session, a
/// connection that failed, the daemon's refusal, or a write the daemon did
/// not confirm.
pub async fn run(
    command: MemoryCommand,
    client: &mut DaemonClient,
    console: &mut dyn MemoryConsole,
) -> Result<(), String> {
    let inside_agent_session = crate::agent_session::inside_agent_session();
    run_in(
        command,
        client,
        console,
        chrono::Utc::now(),
        inside_agent_session,
    )
    .await
}

/// [`run`], given the time and whether the process is inside an agent
/// session.
async fn run_in(
    command: MemoryCommand,
    client: &mut DaemonClient,
    console: &mut dyn MemoryConsole,
    now: chrono::DateTime<chrono::Utc>,
    inside_agent_session: bool,
) -> Result<(), String> {
    if inside_agent_session {
        return Err(AGENT_REFUSAL.to_string());
    }
    run_at(command, client, console, now).await
}

/// A `seed memory` subcommand outside an agent session, with the time an
/// unverified item's remaining days are counted from. A client that carries
/// a session token is an agent's and is refused here.
async fn run_at(
    command: MemoryCommand,
    client: &mut DaemonClient,
    console: &mut dyn MemoryConsole,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<(), String> {
    if client.is_session_attributed() {
        return Err(AGENT_REFUSAL.to_string());
    }
    if matches!(command, MemoryCommand::Delete { yes: false, .. }) && !console.interactive() {
        return Err(
            "`seed memory delete` asks before it deletes and this is not an interactive terminal: nothing was deleted. Give --yes to delete without the question."
                .to_string(),
        );
    }
    let correction = match &command {
        MemoryCommand::Correct { text, .. } | MemoryCommand::Note { text, .. } => {
            Some(correction_text(console, text.clone())?)
        }
        _ => None,
    };
    connect(client).await?;
    if !served(client).await {
        return Err(format!(
            "`seed memory`: {}",
            crate::action_registry::NOT_SERVED_REASON
        ));
    }
    match command {
        MemoryCommand::List { scope, kind, all } => {
            run_list(client, console, scope, kind, all, now).await
        }
        MemoryCommand::Show { id } => {
            let id = resolve(client, &id).await?;
            show(client, console, id).await.map(|_| ())
        }
        MemoryCommand::Correct { id, .. } => {
            run_correct(client, console, &id, correction.unwrap_or_default()).await
        }
        MemoryCommand::Note { project, kind, .. } => {
            let text = correction.unwrap_or_default();
            run_note(client, console, project.as_deref(), kind, text, now).await
        }
        MemoryCommand::Delete { id, yes } => run_delete(client, console, &id, yes).await,
    }
}

#[cfg(test)]
#[path = "seed_memory_cli_tests.rs"]
mod tests;
