//! #9707: `seed goal` operator CLI subcommands:
//! `seed goal status|run|answer|show|link`.
//! Thin operator client talking to `seedd`'s operator-only `GoalTree*` RPCs.

use std::io::Read;
use std::path::{Path, PathBuf};

use rsi_common::goal_tree::{GoalTreeAnswerParams, GoalTreeLinkIssueParams, GoalTreeSnapshot};
use rsi_common::types::Project;
use uuid::Uuid;

use crate::client::DaemonClient;

/// Message returned when an agent session attempts `seed goal`.
pub const AGENT_REFUSAL: &str =
    "`seed goal` is operator-only and is refused inside an agent session.";

/// Where the operator's answer text comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnswerText {
    Given(String),
    StandardInput,
}

/// One parsed `seed goal` subcommand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoalCommand {
    Status {
        project: Option<String>,
    },
    Run {
        project: Option<String>,
    },
    Answer {
        project: Option<String>,
        leaf_id: String,
        commit: String,
        text: AnswerText,
        approved: bool,
        question: Option<String>,
    },
    Show {
        project: Option<String>,
        out: Option<PathBuf>,
    },
    Link {
        project: Option<String>,
        leaf_id: String,
        display_number: u64,
    },
}

fn value_of<'a>(flag: &str, rest: &mut std::slice::Iter<'a, String>) -> Result<&'a str, String> {
    rest.next()
        .map(String::as_str)
        .ok_or_else(|| format!("`{flag}` needs a value"))
}

/// Parse `args` (without program name). Returns `None` if the first argument is not `goal`.
#[must_use]
pub fn parse(args: &[String]) -> Option<Result<GoalCommand, String>> {
    let (command, rest) = args.split_first()?;
    if command != "goal" {
        return None;
    }
    Some(parse_goal(rest))
}

fn parse_goal(args: &[String]) -> Result<GoalCommand, String> {
    let (sub, rest) = args
        .split_first()
        .ok_or("`seed goal` needs `status`, `run`, `answer`, `show`, or `link`")?;
    match sub.as_str() {
        "status" => {
            parse_project_only(rest, "status").map(|project| GoalCommand::Status { project })
        }
        "run" => parse_project_only(rest, "run").map(|project| GoalCommand::Run { project }),
        "show" => parse_show(rest),
        "answer" => parse_answer(rest),
        "link" => parse_link(rest),
        other => Err(format!(
            "unknown `seed goal` subcommand `{other}` (try `status`, `run`, `answer`, `show`, or `link`)"
        )),
    }
}

fn parse_project_only(args: &[String], sub: &str) -> Result<Option<String>, String> {
    let mut project = None;
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--project" if project.is_some() => return Err("`--project` is given twice".into()),
            "--project" => project = Some(value_of("--project", &mut rest)?.to_string()),
            other => return Err(format!("unknown argument `{other}` to `seed goal {sub}`")),
        }
    }
    Ok(project)
}

fn parse_show(args: &[String]) -> Result<GoalCommand, String> {
    let mut project = None;
    let mut out = None;
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--project" if project.is_some() => return Err("`--project` is given twice".into()),
            "--project" => project = Some(value_of("--project", &mut rest)?.to_string()),
            "--out" if out.is_some() => return Err("`--out` is given twice".into()),
            "--out" => out = Some(PathBuf::from(value_of("--out", &mut rest)?)),
            other => return Err(format!("unknown argument `{other}` to `seed goal show`")),
        }
    }
    Ok(GoalCommand::Show { project, out })
}

fn parse_answer(args: &[String]) -> Result<GoalCommand, String> {
    let mut project = None;
    let mut leaf_id = None;
    let mut commit = None;
    let mut text = None;
    let mut approved = true;
    let mut question = None;
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--project" if project.is_some() => return Err("`--project` is given twice".into()),
            "--project" => project = Some(value_of("--project", &mut rest)?.to_string()),
            "--commit" if commit.is_some() => return Err("`--commit` is given twice".into()),
            "--commit" => commit = Some(value_of("--commit", &mut rest)?.to_owned()),
            "--text" if text.is_some() => return Err("`--text` is given twice".into()),
            "--text" => {
                text = Some(match value_of("--text", &mut rest)? {
                    "-" => AnswerText::StandardInput,
                    given => AnswerText::Given(given.to_string()),
                });
            }
            "--question" if question.is_some() => return Err("`--question` is given twice".into()),
            "--question" => question = Some(value_of("--question", &mut rest)?.to_string()),
            "--reject" => approved = false,
            flag if flag.starts_with('-') => {
                return Err(format!("unknown flag `{flag}` to `seed goal answer`"));
            }
            val if leaf_id.is_none() => leaf_id = Some(val.to_string()),
            extra => {
                return Err(format!(
                    "unexpected argument `{extra}` to `seed goal answer`"
                ));
            }
        }
    }
    let leaf_id = leaf_id.ok_or("`seed goal answer` needs `<leaf-id>`")?;
    let text = text.ok_or("`seed goal answer` needs `--text <TEXT|->`")?;
    Ok(GoalCommand::Answer {
        project,
        leaf_id,
        commit: commit.ok_or("missing `--commit <full-id>` from goal status or show")?,
        text,
        approved,
        question,
    })
}

fn parse_link(args: &[String]) -> Result<GoalCommand, String> {
    let mut project = None;
    let mut leaf_id = None;
    let mut display_number = None;
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--project" if project.is_some() => return Err("`--project` is given twice".into()),
            "--project" => project = Some(value_of("--project", &mut rest)?.to_string()),
            flag if flag.starts_with('-') => {
                return Err(format!("unknown flag `{flag}` to `seed goal link`"));
            }
            val if leaf_id.is_none() => leaf_id = Some(val.to_string()),
            val if display_number.is_none() => {
                let raw = val.strip_prefix('#').unwrap_or(val);
                let num: u64 = raw
                    .parse()
                    .map_err(|_| format!("expected positive Issue number, got `{val}`"))?;
                if num == 0 {
                    return Err("Issue number must be at least 1".into());
                }
                display_number = Some(num);
            }
            extra => return Err(format!("unexpected argument `{extra}` to `seed goal link`")),
        }
    }
    let leaf_id = leaf_id.ok_or("`seed goal link` needs `<leaf-id> <issue-number>`")?;
    let display_number =
        display_number.ok_or("`seed goal link` needs `<leaf-id> <issue-number>`")?;
    Ok(GoalCommand::Link {
        project,
        leaf_id,
        display_number,
    })
}

fn resolve_project_from_list(
    projects: &[Project],
    selector: Option<&str>,
    cwd: Option<&Path>,
) -> Result<Uuid, String> {
    if let Some(sel) = selector {
        if let Ok(id) = Uuid::parse_str(sel) {
            if projects.iter().any(|p| p.id == id) {
                return Ok(id);
            }
            return Err(format!("no registered project with id `{sel}`"));
        }
        let matches: Vec<&Project> = projects.iter().filter(|p| p.name == sel).collect();
        return match matches.as_slice() {
            [one] => Ok(one.id),
            [] => Err(format!("no registered project named `{sel}`")),
            _ => Err(format!(
                "multiple projects are named `{sel}`; pass the project UUID"
            )),
        };
    }
    let Some(cwd) = cwd else {
        return Err("pass `--project <name-or-id>` (could not inspect current directory)".into());
    };
    let canon_cwd = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let mut best: Option<(usize, Uuid)> = None;
    for p in projects {
        let Some(ref path) = p.path else { continue };
        let canon_path = std::fs::canonicalize(path).unwrap_or_else(|_| path.clone());
        if canon_cwd.starts_with(&canon_path) {
            let depth = canon_path.as_os_str().len();
            if best.is_none_or(|(best_len, _)| depth > best_len) {
                best = Some((depth, p.id));
            }
        }
    }
    best.map(|(_, id)| id).ok_or_else(|| {
        format!(
            "no registered project matches `{}`; pass `--project <name-or-id>`",
            canon_cwd.display()
        )
    })
}

fn printable(text: &str) -> String {
    text.chars().filter(|ch| !ch.is_control()).collect()
}

fn print_snapshot_summary(snap: &GoalTreeSnapshot) {
    let commit = &snap.commit;
    let root_status = snap
        .nodes
        .get(&snap.tree.goal.id)
        .map_or("unknown", |n| n.status.label());
    println!(
        "{} ({}) · commit {commit} · {} ({} passing, {} failing, {} not run, {} waiting for you)",
        printable(&snap.tree.project),
        snap.tree.goal.id,
        root_status,
        snap.tally.passing,
        snap.tally.failing,
        snap.tally.not_run,
        snap.tally.waiting,
    );
    for leaf in snap.tree.leaves() {
        if let Some(derived) = snap.nodes.get(&leaf.id) {
            let issue_note = derived
                .issue
                .map_or_else(String::new, |n| format!("  [#{n}]"));
            println!(
                "  {:<10} {:<16} {}{issue_note}",
                leaf.id,
                derived.status.label(),
                printable(&leaf.intent)
            );
        }
    }
}

/// Run one `seed goal` subcommand against the daemon.
pub async fn run(command: GoalCommand, client: &mut DaemonClient) -> Result<(), String> {
    let inside_agent = crate::agent_session::inside_agent_session();
    run_in(command, client, inside_agent).await
}

async fn run_in(
    command: GoalCommand,
    client: &mut DaemonClient,
    inside_agent_session: bool,
) -> Result<(), String> {
    if inside_agent_session || client.is_session_attributed() {
        return Err(AGENT_REFUSAL.to_string());
    }
    client.connect().await.map_err(|error| {
        format!(
            "{} ({error})",
            crate::app::daemon_recovery::daemon_unreachable_line(client.socket_path())
        )
    })?;
    let projects = client
        .list_projects()
        .await
        .map_err(|error| error.to_string())?;
    let cwd = std::env::current_dir().ok();
    let selector = match &command {
        GoalCommand::Status { project }
        | GoalCommand::Run { project }
        | GoalCommand::Answer { project, .. }
        | GoalCommand::Show { project, .. }
        | GoalCommand::Link { project, .. } => project.as_deref(),
    };
    let project_id = resolve_project_from_list(&projects, selector, cwd.as_deref())?;

    match command {
        GoalCommand::Status { .. } => {
            let snap = client
                .goal_tree_get(project_id)
                .await
                .map_err(|e| e.to_string())?;
            print_snapshot_summary(&snap);
            Ok(())
        }
        GoalCommand::Run { .. } => {
            let res = client
                .goal_tree_run(project_id)
                .await
                .map_err(|e| e.to_string())?;
            print_snapshot_summary(&res.snapshot);
            for ev in &res.regressed {
                println!(
                    "REGRESSED {}: was passing, now failing at {}",
                    ev.leaf_id,
                    &ev.commit[..ev.commit.len().min(10)]
                );
            }
            Ok(())
        }
        GoalCommand::Answer {
            leaf_id,
            commit,
            text,
            approved,
            question,
            ..
        } => {
            let answer = match text {
                AnswerText::Given(s) => s,
                AnswerText::StandardInput => {
                    let mut buf = String::new();
                    std::io::stdin()
                        .take(rsi_common::goal_tree::POLICY.answer_bytes as u64 + 1)
                        .read_to_string(&mut buf)
                        .map_err(|e| format!("failed to read answer from stdin: {e}"))?;
                    buf
                }
            };
            let res = client
                .goal_tree_answer(&GoalTreeAnswerParams {
                    project_id,
                    leaf_id,
                    commit,
                    answer,
                    approved,
                    question,
                })
                .await
                .map_err(|e| e.to_string())?;
            println!(
                "Recorded operator answer for {} at {}",
                res.leaf_id, res.answer.answered_at
            );
            print_snapshot_summary(&res.snapshot);
            Ok(())
        }
        GoalCommand::Show { out, .. } => {
            let res = client
                .goal_tree_render(project_id)
                .await
                .map_err(|e| e.to_string())?;
            match out {
                Some(path) => {
                    std::fs::write(&path, &res.html)
                        .map_err(|e| format!("failed to write {}: {e}", path.display()))?;
                    println!("{}", path.display());
                }
                None => print!("{}", res.html),
            }
            Ok(())
        }
        GoalCommand::Link {
            leaf_id,
            display_number,
            ..
        } => {
            let res = client
                .goal_tree_link_issue(&GoalTreeLinkIssueParams {
                    project_id,
                    leaf_id,
                    display_number,
                })
                .await
                .map_err(|e| e.to_string())?;
            println!(
                "Linked leaf {} to Issue #{} (label `{}`)",
                res.leaf_id, res.issue.display_number, res.label
            );
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|i| (*i).to_string()).collect()
    }

    #[test]
    fn parses_all_goal_subcommands() {
        assert!(parse(&s(&["other"])).is_none());
        assert!(
            parse(&s(&["goal", "answer", "L2.1", "--text", "yes"]))
                .unwrap()
                .is_err()
        );
        assert_eq!(
            parse(&s(&["goal", "run", "--project", "Lantern"]))
                .unwrap()
                .unwrap(),
            GoalCommand::Run {
                project: Some("Lantern".into())
            }
        );
        assert_eq!(
            parse(&s(&["goal", "show", "--out", "/tmp/tree.html"]))
                .unwrap()
                .unwrap(),
            GoalCommand::Show {
                project: None,
                out: Some(PathBuf::from("/tmp/tree.html")),
            }
        );
        assert_eq!(
            parse(&s(&[
                "goal",
                "answer",
                "L2.1",
                "--commit",
                "abc",
                "--text",
                "Looks great"
            ]))
            .unwrap()
            .unwrap(),
            GoalCommand::Answer {
                project: None,
                leaf_id: "L2.1".into(),
                commit: "abc".into(),
                text: AnswerText::Given("Looks great".into()),
                approved: true,
                question: None,
            }
        );
        assert_eq!(
            parse(&s(&["goal", "link", "L1.2", "#42"]))
                .unwrap()
                .unwrap(),
            GoalCommand::Link {
                project: None,
                leaf_id: "L1.2".into(),
                display_number: 42,
            }
        );
    }

    #[tokio::test]
    async fn refuses_answer_inside_agent_session_before_connecting() {
        let mut client = DaemonClient::new(PathBuf::from("/nonexistent/seed.sock"));
        let cmd = GoalCommand::Answer {
            project: Some("Lantern".into()),
            leaf_id: "L2.1".into(),
            commit: "abc".into(),
            text: AnswerText::Given("Bypass".into()),
            approved: true,
            question: None,
        };
        let err = run_in(cmd, &mut client, true).await.unwrap_err();
        assert_eq!(err, AGENT_REFUSAL);
    }

    #[tokio::test]
    async fn all_goal_commands_refuse_agent_sessions_before_connecting() {
        let mut client = DaemonClient::new(PathBuf::from("/nonexistent/seed.sock"));
        for args in [
            &["goal", "run"][..],
            &["goal", "status"],
            &["goal", "show"],
            &["goal", "link", "L1", "1"],
        ] {
            let cmd = parse(&s(args)).unwrap().unwrap();
            let err = run_in(cmd, &mut client, true).await.unwrap_err();
            assert!(err.contains("operator-only"), "{err}");
        }
    }
}
