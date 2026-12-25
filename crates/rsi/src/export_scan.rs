//! `seed export-scan` (#6186): refuse a public export whose files carry this
//! install's registered project names or ticket keys.
//!
//! `scripts/export-rsi-cli.sh` runs it on the tree it is about to publish
//! (through `scripts/export-scan.sh`). The scan itself is
//! `rsi_common::export_scan`; this module supplies what it checks against
//! (the same redactions `seed report-issue` applies, [`local_redactions`]) and
//! fails closed: no readable project registry, no registered project, or an
//! unreadable allow list or file is a refusal, never a pass. The output names
//! files and the kind of match only, never the matched value.

use crate::report_issue::{local_redactions, registered_projects};
use rsi_common::export_scan::{Allow, redacted_path, scan_tree};
use rsi_common::external_report::{Redactions, is_scrubbable_identifier};
use std::path::{Path, PathBuf};

pub const USAGE: &str = "\
  seed export-scan [--allow FILE] DIR
      Refuse (exit 1) when a file or path under DIR carries a registered
      project name (name, path basename, git remote part, cloud profile) or a
      ticket key (PROJ-1234). The refusal names the file and the kind of match,
      never the matched value. Fails closed: an unreadable project registry, no
      registered project, or an unreadable file also refuses. --allow FILE
      lists public look-alikes (`ticket-prefix: UTF`, one exact `ticket-key: KEY`,
      `identifier: NAME`).
      Prints `export-scan: clean` on success.";

/// What the success line starts with; `scripts/export-scan.sh` requires it.
pub const CLEAN_MARKER: &str = "export-scan: clean";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportScanArgs {
    pub dir: PathBuf,
    pub allow: Option<PathBuf>,
}

/// `None` when `args` is not `export-scan`.
#[must_use]
pub fn parse(args: &[String]) -> Option<Result<ExportScanArgs, String>> {
    let (command, rest) = args.split_first()?;
    (command == "export-scan").then(|| parse_flags(rest))
}

fn parse_flags(args: &[String]) -> Result<ExportScanArgs, String> {
    let mut dir = None;
    let mut allow = None;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--allow" => {
                let value = args.next().ok_or("--allow needs a file")?;
                if allow.replace(PathBuf::from(value)).is_some() {
                    return Err("--allow given twice".into());
                }
            }
            flag if flag.starts_with("--") => return Err(format!("unknown flag {flag}")),
            path => {
                if dir.replace(PathBuf::from(path)).is_some() {
                    return Err("export-scan takes one directory".into());
                }
            }
        }
    }
    Ok(ExportScanArgs {
        dir: dir.ok_or("export-scan needs the directory to scan")?,
        allow,
    })
}

/// Scan `args.dir` against `redactions`.
pub fn run(args: &ExportScanArgs, redactions: &Redactions) -> Result<String, String> {
    let allow = match &args.allow {
        Some(path) => {
            let text = std::fs::read_to_string(path)
                .map_err(|error| format!("cannot read the allow list ({error}); export refused"))?;
            Allow::parse(&text).map_err(|error| format!("{error}; export refused"))?
        }
        None => Allow::default(),
    };
    let findings = scan_tree(&args.dir, redactions, &allow)?;
    if findings.is_empty() {
        return Ok(format!(
            "{CLEAN_MARKER} ({})",
            redacted_path(&args.dir, redactions, &allow)
        ));
    }
    let mut message = format!(
        "export refused: {} finding(s) carry registered project names or ticket keys \
(the matched values are not printed):",
        findings.len()
    );
    for finding in &findings {
        message.push_str("\n  ");
        message.push_str(&finding.line());
    }
    Err(message)
}

/// The registry the scan needs to exist: at least one registered project with a
/// usable identifier in the readable database at `db`. A missing, unreadable or
/// empty one refuses, and so does a registry of blank rows (#6200): it counts
/// the identifiers the scan would check (a name or path basename of
/// `MIN_IDENTIFIER_CHARS` or more that RSI does not itself publish), not the rows.
fn require_projects(db: &Path) -> Result<(), String> {
    let mut registered = Redactions::default();
    for (name, path) in registered_projects(db)? {
        registered.add_project(&name, path.as_deref(), &[]);
    }
    let usable = registered
        .identifiers
        .iter()
        .any(|identifier| is_scrubbable_identifier(identifier));
    if !usable {
        return Err(format!(
            "the RSI database {} has no registered project with a usable name, so there are no \
names to check the export against; export refused",
            db.display()
        ));
    }
    Ok(())
}

/// The `seed export-scan` entry point.
pub fn run_cli(args: &ExportScanArgs) -> Result<String, String> {
    crate::report_issue::refuse_here()?;
    let db = rsi_common::identity::data_dir().join(rsi_common::identity::DB_FILENAME);
    require_projects(&db).map_err(|error| error.replace("nothing was sent", "export refused"))?;
    let redactions =
        local_redactions().map_err(|error| error.replace("nothing was sent", "export refused"))?;
    run(args, &redactions)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Synthetic names only (#6186).
    const PROJECT: &str = "zephyrquill";
    // Assembled so this source file itself carries no ticket-key-shaped text.
    const TICKET: &str = concat!("QZXW", "-", "4821");

    fn redactions() -> Redactions {
        let mut redactions = Redactions::default();
        redactions.add_project(PROJECT, Some("/srv/fixtures/quillbase-core"), &[]);
        redactions
    }

    fn args_for(dir: &Path, allow: Option<PathBuf>) -> ExportScanArgs {
        ExportScanArgs {
            dir: dir.to_path_buf(),
            allow,
        }
    }

    fn words(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|part| part.to_string()).collect()
    }

    #[test]
    fn parse_reads_directory_and_allow_file() {
        assert_eq!(parse(&words(&["report-issue"])), None);
        assert_eq!(
            parse(&words(&["export-scan", "--allow", "a.txt", "out"])),
            Some(Ok(ExportScanArgs {
                dir: "out".into(),
                allow: Some("a.txt".into())
            }))
        );
        for bad in [
            vec!["export-scan"],
            vec!["export-scan", "a", "b"],
            vec!["export-scan", "--allow"],
            vec!["export-scan", "--bogus", "a"],
            vec!["export-scan", "--allow", "x", "--allow", "y", "a"],
        ] {
            assert!(parse(&words(&bad)).unwrap().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_clean_tree_prints_the_marker() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.md"), "UTF-8 text").unwrap();
        let allow_file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(allow_file.path(), "ticket-prefix: UTF\n").unwrap();
        let out = run(
            &args_for(dir.path(), Some(allow_file.path().to_path_buf())),
            &redactions(),
        )
        .unwrap();
        assert!(out.starts_with(CLEAN_MARKER), "{out}");
    }

    #[test]
    fn refusal_names_file_and_kind_and_never_the_value() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("notes.md"), format!("{PROJECT} {TICKET}")).unwrap();
        let error = run(&args_for(dir.path(), None), &redactions()).unwrap_err();
        assert!(error.contains("notes.md: project name"), "{error}");
        assert!(error.contains("notes.md: ticket key"), "{error}");
        for value in [PROJECT, TICKET, "quillbase-core"] {
            assert!(!error.contains(value), "value leaked: {error}");
        }
    }

    #[test]
    fn an_unreadable_allow_list_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("no-such-allow-list");
        let error = run(&args_for(dir.path(), Some(missing)), &redactions()).unwrap_err();
        assert!(error.contains("export refused"), "{error}");
    }

    #[test]
    fn a_missing_database_refuses_instead_of_passing() {
        let dir = tempfile::tempdir().unwrap();
        let error = require_projects(&dir.path().join("rsi.db")).unwrap_err();
        assert!(error.contains("does not exist"), "{error}");
    }

    #[test]
    fn a_database_with_no_project_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("rsi.db");
        let connection = rusqlite::Connection::open(&db).unwrap();
        connection
            .execute("CREATE TABLE projects (name TEXT, path TEXT)", [])
            .unwrap();
        drop(connection);
        let error = require_projects(&db).unwrap_err();
        assert!(error.contains("no registered project"), "{error}");
    }

    #[test]
    fn a_registry_of_only_rsis_own_published_names_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("rsi.db");
        let connection = rusqlite::Connection::open(&db).unwrap();
        connection
            .execute("CREATE TABLE projects (name TEXT, path TEXT)", [])
            .unwrap();
        connection
            .execute(
                "INSERT INTO projects VALUES ('rsi', '/srv/fixtures/rsi')",
                [],
            )
            .unwrap();
        drop(connection);
        let error = require_projects(&db).unwrap_err();
        assert!(error.contains("no registered project"), "{error}");
    }

    #[test]
    fn a_database_without_a_projects_table_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("rsi.db");
        drop(rusqlite::Connection::open(&db).unwrap());
        assert!(require_projects(&db).is_err());
    }

    #[test]
    fn a_registered_project_passes_the_registry_check() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("rsi.db");
        let connection = rusqlite::Connection::open(&db).unwrap();
        connection
            .execute("CREATE TABLE projects (name TEXT, path TEXT)", [])
            .unwrap();
        connection
            .execute("INSERT INTO projects VALUES (?1, NULL)", [PROJECT])
            .unwrap();
        drop(connection);
        require_projects(&db).unwrap();
    }

    #[test]
    fn the_clean_line_redacts_a_directory_named_after_a_project() {
        let parent = tempfile::tempdir().unwrap();
        let dir = parent.path().join(PROJECT);
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("a.md"), "plain text").unwrap();
        let out = run(&args_for(&dir, None), &redactions()).unwrap();
        assert!(out.starts_with(CLEAN_MARKER), "{out}");
        assert!(out.ends_with("/[REDACTED-NAME])"), "{out}");
        assert!(!out.contains(PROJECT), "value leaked: {out}");
    }

    #[test]
    fn a_registry_of_blank_rows_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("rsi.db");
        let connection = rusqlite::Connection::open(&db).unwrap();
        connection
            .execute("CREATE TABLE projects (name TEXT, path TEXT)", [])
            .unwrap();
        for (name, path) in [("", None), ("  ", Some("   ")), ("ab", Some("/"))] {
            connection
                .execute(
                    "INSERT INTO projects VALUES (?1, ?2)",
                    rusqlite::params![name, path],
                )
                .unwrap();
        }
        drop(connection);
        let error = require_projects(&db).unwrap_err();
        assert!(error.contains("no registered project"), "{error}");
    }

    #[test]
    fn a_project_known_only_by_its_path_basename_passes_the_registry_check() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("rsi.db");
        let connection = rusqlite::Connection::open(&db).unwrap();
        connection
            .execute("CREATE TABLE projects (name TEXT, path TEXT)", [])
            .unwrap();
        connection
            .execute(
                "INSERT INTO projects VALUES ('', '/srv/fixtures/quillbase-core')",
                [],
            )
            .unwrap();
        drop(connection);
        require_projects(&db).unwrap();
    }
}
