//! `rsi-scorecard`: render one weekly scorecard edition (#5232) from a copy of
//! the daemon database, with no daemon. Opens the copy read-only
//! (`Store::open_read_only_observer`: no schema initialisation, every write
//! refused) and prints the Markdown edition, or the typed JSON with `--json`.
//! Take the copy with `rsi-db-snapshot --out <PATH>`; the live daemon serves
//! the same read as `GetWeeklyScorecard` (`rsi scorecard`).

use std::path::PathBuf;
use std::process::ExitCode;

use rsid_store::store::Store;

const USAGE: &str = "\
rsi-scorecard --db <PATH> [--days N] [--until RFC3339] [--project UUID]
              [--harness-project UUID] [--journal PATH] [--json]

Print the weekly scorecard of the database copy at <PATH> as Markdown.

  --db <PATH>               Database copy to read (opened read-only).
  --days N                  Window length, 1..31 (default 7).
  --until RFC3339           Exclusive end of the window (default now).
  --project UUID            Only this project's row.
  --harness-project UUID    Mark this project as the RSI harness row.
  --journal PATH            A copy of daemon-lifecycle.jsonl for the restart count.
  --json                    Print the typed JSON instead of Markdown.
";

#[derive(Debug, PartialEq)]
struct Args {
    db: PathBuf,
    params: rsi_common::scorecard::GetWeeklyScorecardParams,
    harness: Option<uuid::Uuid>,
    journal: Option<PathBuf>,
    json: bool,
}

fn parse(args: &[String]) -> Result<Option<Args>, String> {
    let mut db = None;
    let mut params = rsi_common::scorecard::GetWeeklyScorecardParams::default();
    let mut harness = None;
    let mut journal = None;
    let mut json = false;
    let mut iter = args.iter();
    let uuid = |text: &str, flag: &str| {
        uuid::Uuid::parse_str(text).map_err(|_| format!("{flag} needs a UUID, got `{text}`"))
    };
    while let Some(arg) = iter.next() {
        let mut value = |flag: &str| {
            iter.next()
                .cloned()
                .ok_or_else(|| format!("{flag} requires a value"))
        };
        match arg.as_str() {
            "-h" | "--help" => return Ok(None),
            "--db" => db = Some(PathBuf::from(value("--db")?)),
            "--days" => {
                let text = value("--days")?;
                params.days = Some(
                    text.parse()
                        .map_err(|_| format!("--days needs a number, got `{text}`"))?,
                );
            }
            "--until" => {
                let text = value("--until")?;
                params.until = Some(
                    chrono::DateTime::parse_from_rfc3339(&text)
                        .map_err(|_| format!("--until needs RFC3339, got `{text}`"))?
                        .with_timezone(&chrono::Utc),
                );
            }
            "--project" => params.project_id = Some(uuid(&value("--project")?, "--project")?),
            "--harness-project" => {
                harness = Some(uuid(&value("--harness-project")?, "--harness-project")?);
            }
            "--journal" => journal = Some(PathBuf::from(value("--journal")?)),
            "--json" => json = true,
            other => return Err(format!("unknown argument `{other}`")),
        }
    }
    params.validate().map_err(str::to_string)?;
    Ok(Some(Args {
        db: db.ok_or("--db <PATH> is required")?,
        params,
        harness,
        journal,
        json,
    }))
}

fn run(args: &Args) -> Result<String, String> {
    let mut store = Store::open_read_only_observer(&args.db)
        .map_err(|error| format!("cannot open {}: {error}", args.db.display()))?;
    let journal = match &args.journal {
        Some(path) => rsid_ops::daemon_lifecycle::parse_journal_records(
            &std::fs::read_to_string(path)
                .map_err(|error| format!("cannot read {}: {error}", path.display()))?,
        ),
        None => Vec::new(),
    };
    let card = rsid_ops::scorecard::operator_scorecard(
        &mut store,
        &args.params,
        chrono::Utc::now(),
        args.harness,
        &journal,
    )
    .map_err(|error| format!("scorecard read failed: {error}"))?;
    if args.json {
        serde_json::to_string_pretty(&card).map_err(|error| error.to_string())
    } else {
        Ok(card.markdown)
    }
}

fn main() -> ExitCode {
    // #9517: first, before anything is read or started: shed the old harness's environment.
    rsi_common::identity::enter_process();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let parsed = match parse(&args) {
        Ok(Some(parsed)) => parsed,
        Ok(None) => {
            print!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(error) => {
            eprintln!("{error}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    match run(&parsed) {
        Ok(text) => {
            println!("{text}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_string()).collect()
    }

    #[test]
    fn db_is_required_and_flags_parse() {
        assert!(parse(&strings(&["--days", "7"])).is_err());
        assert!(parse(&strings(&["--db", "/tmp/x", "--days", "40"])).is_err());
        assert_eq!(parse(&strings(&["--help"])), Ok(None));
        let parsed = parse(&strings(&[
            "--db",
            "/tmp/copy.db",
            "--days",
            "14",
            "--until",
            "2026-10-29T06:30:00Z",
            "--json",
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(parsed.db, PathBuf::from("/tmp/copy.db"));
        assert_eq!(parsed.params.window_days(), 14);
        assert!(parsed.params.until.is_some());
        assert!(parsed.json);
    }
}
