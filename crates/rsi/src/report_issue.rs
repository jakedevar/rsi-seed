//! `seed report-issue` (#3789): file a harness defect upstream as a GitHub Issue.
//!
//! Works on any install, paired with the hub or not: it needs only the
//! GitHub CLI `gh`, signed in on THIS machine. Every field is scrubbed (tokens,
//! credentials, e-mail addresses, home-directory user names, this machine's
//! secret environment values) before it reaches `gh`; #6168 adds every
//! registered project's name, path and git remote parts, the current
//! repository's remotes, cloud profile names and ticket keys (`ABC-123`). The
//! report goes only to a repository `gh` reports as private. It carries the
//! versioned template marker and title prefix the hub imports. rsi never asks
//! for or stores a token. The pure logic is `rsi_common::external_report`.
//! Agent shells cannot file to the report repository any other way
//! (`rsi_common::report_repo_guard`).

use rsi_common::external_report::{
    GhError, GhRunner, Redactions, ReportDraft, aws_profile_names, create_args, default_repo,
    local_identity_literals, remote_identifiers, render_report, require_private_repo,
    validate_repo,
};
use rsi_common::outbound_guard::{
    OutboundPolicy, operator_list_path, project_remote_urls, remote_probe_refusal,
};
use std::io::Read;
use std::path::{Path, PathBuf};

pub const USAGE: &str = "\
  seed report-issue --title TEXT --failure TEXT [--steps TEXT] [--evidence TEXT | --evidence-file PATH|-]
                   [--repo OWNER/REPO] [--dry-run]
      Report a harness defect to https://github.com/RSI-Systems/rsi/issues
      with this machine's own `gh` login; no repository write access or label
      permission is needed. The hub recognizes the versioned template marker
      and [rsi-report] title prefix. --failure is what
      failed, as someone would search for it (an error line, a refusal code);
      reports of the same failure are deduplicated by it. Tokens, e-mail
      addresses, home-directory names, every registered project's name, path
      and git remotes, cloud profile names and ticket keys (ABC-123) are
      redacted before sending; the report is filed only to a private
      repository. A draft naming a registered project, a term in
      ~/.rsi-seed/outbound-denylist.txt or another project's Issue is refused.
      --dry-run prints the redacted report and sends nothing.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportIssueArgs {
    pub title: String,
    pub failure: String,
    pub steps: String,
    pub evidence: Evidence,
    pub repo: String,
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Evidence {
    None,
    Text(String),
    File(String),
}

/// `None` when `args` is not `report-issue`.
#[must_use]
pub fn parse(args: &[String]) -> Option<Result<ReportIssueArgs, String>> {
    let (command, rest) = args.split_first()?;
    (command == "report-issue").then(|| parse_flags(rest))
}

fn parse_flags(args: &[String]) -> Result<ReportIssueArgs, String> {
    let mut title = None;
    let mut failure = None;
    let mut steps = String::new();
    let mut evidence = Evidence::None;
    let mut repo = default_repo().to_string();
    let mut dry_run = false;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let mut value = |flag: &str| {
            args.next()
                .cloned()
                .ok_or_else(|| format!("{flag} needs a value"))
        };
        match arg.as_str() {
            "--title" => title = Some(value("--title")?),
            "--failure" => failure = Some(value("--failure")?),
            "--steps" => steps = value("--steps")?,
            "--evidence" => evidence = Evidence::Text(value("--evidence")?),
            "--evidence-file" => evidence = Evidence::File(value("--evidence-file")?),
            "--repo" => repo = value("--repo")?,
            "--dry-run" => dry_run = true,
            other => return Err(format!("unexpected argument `{other}`")),
        }
    }
    validate_repo(&repo)?;
    Ok(ReportIssueArgs {
        title: title
            .filter(|title| !title.trim().is_empty())
            .ok_or("`seed report-issue` needs --title")?,
        failure: failure
            .filter(|failure| !failure.trim().is_empty())
            .ok_or("`seed report-issue` needs --failure")?,
        steps,
        evidence,
        repo,
        dry_run,
    })
}

/// Secret values in this process's environment (`SEED_SESSION_TOKEN`, `GH_TOKEN`,
/// any variable named like a credential) to remove by value from the report.
fn secret_env_values() -> Vec<String> {
    rsi_common::identity::env_names()
        .into_iter()
        .filter_map(|name| name.into_string().ok())
        .filter_map(|name| {
            let value = rsi_common::identity::env_var(&name).ok()?;
            Some((name, value))
        })
        .filter(|(name, value)| {
            let name = name.to_ascii_uppercase();
            value.len() >= 8
                && [
                    "TOKEN",
                    "SECRET",
                    "PASSWORD",
                    "PASSWD",
                    "API_KEY",
                    "APIKEY",
                    "CREDENTIAL",
                ]
                .iter()
                .any(|needle| name.contains(needle))
        })
        .map(|(_, value)| value)
        .collect()
}

fn read_evidence(evidence: &Evidence) -> Result<String, String> {
    match evidence {
        Evidence::None => Ok(String::new()),
        Evidence::Text(text) => Ok(text.clone()),
        Evidence::File(path) if path == "-" => {
            let mut text = String::new();
            std::io::stdin()
                .read_to_string(&mut text)
                .map_err(|error| format!("cannot read evidence from stdin: {error}"))?;
            Ok(text)
        }
        Evidence::File(path) => std::fs::read_to_string(path)
            .map_err(|error| format!("cannot read evidence file {path}: {error}")),
    }
}

/// The draft for this machine: version, build and platform are filled in here.
#[must_use]
pub fn draft_for(args: &ReportIssueArgs, evidence: String) -> ReportDraft {
    ReportDraft {
        title: args.title.clone(),
        failure: args.failure.clone(),
        steps: args.steps.clone(),
        evidence,
        rsi_version: env!("CARGO_PKG_VERSION").to_string(),
        build_sha: option_env!("SEED_BUILD_SHA")
            .unwrap_or("unknown")
            .to_string(),
        platform: format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
    }
}

/// Render, scrub and (unless `--dry-run`) file the report. Returns the text to
/// print: the redacted report for a dry run, else the Issue URL `gh` printed.
/// `redactions` is everything this install must not publish
/// ([`local_redactions`]). A repository that is not provably private refuses
/// before the report is sent (#6168). #6864: a draft that names a registered
/// project, an operator-local term or another project's Issue (`policy`) is
/// refused before anything else, dry run included, and before `gh` runs.
pub fn run(
    args: &ReportIssueArgs,
    evidence: String,
    redactions: &Redactions,
    policy: &OutboundPolicy,
    gh: &dyn GhRunner,
) -> Result<String, GhError> {
    policy
        .check_fields(&[
            ("--title", &args.title),
            ("--failure", &args.failure),
            ("--steps", &args.steps),
            ("evidence", &evidence),
        ])
        .map_err(GhError::OutboundRefused)?;
    let report = render_report(&draft_for(args, evidence), redactions);
    if args.dry_run {
        return Ok(format!(
            "title: {}\nsignature: {}\n\n{}",
            report.title, report.signature, report.body
        ));
    }
    require_private_repo(gh, &args.repo)?;
    let output = gh
        .run(&create_args(&args.repo, &report), Some(&report.body))?
        .checked()?;
    Ok(output.stdout.trim().to_string())
}

/// The registered projects (`name`, `path`) in the database at `db`. A missing
/// database (#6180), or one that cannot be read, is an error: a report must not
/// leave without its project redactions, and a missing file more often means a
/// wrong data directory than an install with no projects.
pub fn registered_projects(db: &Path) -> Result<Vec<(String, Option<String>)>, String> {
    if !db.is_file() {
        return Err(format!(
            "the RSI database {} does not exist, so the registered project names cannot be \
redacted; nothing was sent. Start {} once on this install (it creates the database), or \
run `{} report-issue` as the user whose home holds it",
            db.display(),
            rsi_common::identity::DAEMON_BINARY,
            rsi_common::identity::CLI_BINARY
        ));
    }
    let refuse = |error: rusqlite::Error| {
        format!(
            "cannot read the registered projects in {} to redact them ({error}); nothing was sent",
            db.display()
        )
    };
    let connection = rusqlite::Connection::open_with_flags(
        db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(refuse)?;
    connection
        .busy_timeout(std::time::Duration::from_secs(5))
        .map_err(refuse)?;
    let mut statement = connection
        .prepare("SELECT name, path FROM projects")
        .map_err(refuse)?;
    let rows = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .map_err(refuse)?;
    rows.collect::<Result<Vec<_>, _>>().map_err(refuse)
}

/// Cloud profile names on this machine: AWS `config` and `credentials`
/// sections and the `AWS_PROFILE`/`AWS_DEFAULT_PROFILE` values.
fn cloud_profile_names() -> Vec<String> {
    let home = dirs::home_dir().unwrap_or_default();
    let file = |variable: &str, default: &str| {
        rsi_common::identity::env_var_os(variable)
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".aws").join(default))
    };
    let mut names: Vec<String> = [
        file("AWS_CONFIG_FILE", "config"),
        file("AWS_SHARED_CREDENTIALS_FILE", "credentials"),
    ]
    .iter()
    .filter_map(|path| std::fs::read_to_string(path).ok())
    .flat_map(|text| aws_profile_names(&text))
    .collect();
    names.extend(
        ["AWS_PROFILE", "AWS_DEFAULT_PROFILE"]
            .iter()
            .filter_map(|variable| rsi_common::identity::env_var(variable).ok())
            .filter(|name| !name.is_empty() && name != "default"),
    );
    names
}

/// Whether `path` is a checkout of the seed's own source (the daemon crate is
/// in it): the seed may name itself.
fn is_harness_checkout(path: &str) -> bool {
    Path::new(path)
        .join("crates")
        .join("seedd")
        .join("Cargo.toml")
        .is_file()
}

/// The one line a report or an export scan refuses with when it was started
/// inside the old harness's property.
pub const OLD_PROPERTY_REFUSAL: &str = "Refused: this was started inside an earlier installation's directories; nothing was read or sent.";

/// Refuse when `cwd` lies in, or holds, property of the old harness
/// (`rsi_tui_base::cwd_scan`). A report built there would leave that
/// directory's remotes unredacted, so nothing is read at all. No current
/// directory (it was removed) is not a refusal.
pub fn refuse_started_in_old_property(
    cwd: Option<&Path>,
    property: &rsi_common::identity::old_harness::Property,
) -> Result<(), String> {
    let Some(cwd) = cwd else {
        return Ok(());
    };
    if rsi_tui_base::cwd_scan::readable_beside(cwd, property) {
        return Ok(());
    }
    Err(OLD_PROPERTY_REFUSAL.to_string())
}

/// [`refuse_started_in_old_property`] for this process's own directory. Each
/// entry point asks it before its first read.
pub fn refuse_here() -> Result<(), String> {
    refuse_started_in_old_property(
        std::env::current_dir().ok().as_deref(),
        rsi_common::identity::old_harness_property(),
    )
}

/// Everything this install must not publish (#6168): this machine's identity
/// and secret values, every registered project (name, path, basename, git
/// remote parts), the current repository's remotes, cloud profile names and
/// (#6864) the operator-local outbound terms.
pub fn local_redactions() -> Result<Redactions, String> {
    local_policies().map(|(redactions, _)| redactions)
}

/// [`local_redactions`] and the #6864 [`OutboundPolicy`] a report must pass
/// before anything is sent: every registered project except the RSI harness
/// checkout, and the operator-local list (`~/.rsi-seed/outbound-denylist.txt`, never
/// committed). An unreadable database or list, or a git remote probe that
/// errors (#6873), refuses.
pub fn local_policies() -> Result<(Redactions, OutboundPolicy), String> {
    refuse_here()?;
    let mut redactions = Redactions::literals(local_identity_literals());
    redactions.literals.extend(secret_env_values());
    redactions.identifiers.extend(cloud_profile_names());
    let policy = OutboundPolicy::load(&operator_list_path())?;
    let db = rsi_common::identity::data_dir().join(rsi_common::identity::DB_FILENAME);
    let cwd = std::env::current_dir().ok();
    add_projects(
        redactions,
        policy,
        registered_projects(&db)?,
        cwd.as_deref(),
        &project_remote_urls,
    )
}

/// Add every registered project and the current repository's remotes to the
/// redactions, every project but the harness checkout to the policy, and the
/// policy's operator terms to the redactions. A remote probe error refuses
/// (#6873): a project's remote owner must not silently go unprotected. No
/// current directory (it was removed) has no repository to read.
fn add_projects(
    mut redactions: Redactions,
    mut policy: OutboundPolicy,
    projects: Vec<(String, Option<String>)>,
    cwd: Option<&Path>,
    remotes_of: &dyn Fn(&Path) -> Result<Vec<String>, String>,
) -> Result<(Redactions, OutboundPolicy), String> {
    for (name, path) in projects {
        let remotes = match path.as_deref() {
            Some(path) => remotes_of(Path::new(path)).map_err(|why| remote_probe_refusal(&why))?,
            None => Vec::new(),
        };
        if policy.is_home_project(path.as_deref()) {
            // A project rooted at a home directory protects nothing by name
            // (#6907): the scrub adds no name, path or basename for it, only
            // its remote parts, like the policy.
            for url in &remotes {
                redactions.identifiers.extend(remote_identifiers(url));
            }
        } else {
            redactions.add_project(&name, path.as_deref(), &remotes);
        }
        if !path.as_deref().is_some_and(is_harness_checkout) {
            policy.add_project(&name, path.as_deref(), &remotes);
        }
    }
    if let Some(cwd) = cwd {
        let remotes = remotes_of(cwd).map_err(|why| {
            format!(
                "cannot read the git remotes of the current directory ({why}); nothing was sent"
            )
        })?;
        for url in remotes {
            redactions.identifiers.extend(remote_identifiers(&url));
        }
    }
    redactions
        .identifiers
        .extend(policy.operator_terms().iter().cloned());
    Ok((redactions, policy))
}

/// The `seed report-issue` entry point: read evidence, then [`run`] with `gh`.
pub fn run_cli(args: &ReportIssueArgs) -> Result<String, String> {
    refuse_here()?;
    let evidence = read_evidence(&args.evidence)?;
    let (redactions, policy) = local_policies()?;
    let gh = rsi_common::external_report::SystemGh::new(policy.clone());
    run(args, evidence, &redactions, &policy, &gh).map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsi_common::external_report::GhOutput;
    use std::sync::Mutex;

    struct FakeGh {
        calls: Mutex<Vec<(Vec<String>, Option<String>)>>,
        reply: GhOutput,
        /// What `gh repo view --json visibility` prints; `None` answers it with `reply`.
        visibility: Option<&'static str>,
    }

    impl GhRunner for FakeGh {
        fn run(&self, args: &[String], stdin: Option<&str>) -> Result<GhOutput, GhError> {
            self.calls
                .lock()
                .unwrap()
                .push((args.to_vec(), stdin.map(str::to_string)));
            match self.visibility {
                Some(visibility) if args.first().map(String::as_str) == Some("repo") => {
                    Ok(GhOutput {
                        success: true,
                        stdout: format!("{visibility}\n"),
                        stderr: String::new(),
                    })
                }
                _ => Ok(self.reply.clone()),
            }
        }
    }

    fn args(flags: &[&str]) -> Vec<String> {
        std::iter::once("report-issue")
            .chain(flags.iter().copied())
            .map(str::to_string)
            .collect()
    }

    fn ok_gh() -> FakeGh {
        FakeGh {
            calls: Mutex::new(Vec::new()),
            reply: GhOutput {
                success: true,
                stdout: "https://github.com/o/r/issues/7\n".into(),
                stderr: String::new(),
            },
            visibility: Some("PRIVATE"),
        }
    }

    /// A policy with no operator list and no project (a missing list adds no
    /// terms); there is no `OutboundPolicy::default()` (#6873).
    fn empty_policy() -> OutboundPolicy {
        let dir = tempfile::tempdir().unwrap();
        OutboundPolicy::load(&dir.path().join("outbound-denylist.txt")).unwrap()
    }

    #[test]
    fn only_report_issue_is_parsed() {
        assert!(parse(&["land".to_string()]).is_none());
        assert!(parse(&args(&["--title", "t"])).unwrap().is_err());
        assert!(
            parse(&args(&[
                "--title",
                "t",
                "--failure",
                "f",
                "--repo",
                "--web"
            ]))
            .unwrap()
            .is_err()
        );
    }

    #[test]
    fn report_is_scrubbed_and_sent_to_a_private_repo_without_label_permissions() {
        // Built at run time so no secret-shaped literal sits in the source.
        let token = format!("ghp_{}", "A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6Q7r8");
        let session_token = "sessiontok-0123456789";
        let parsed = parse(&args(&[
            "--title",
            &format!("stall for dev@example.com using {token}"),
            "--failure",
            "queue_gate_stalled",
            "--steps",
            "enqueue then wait",
        ]))
        .unwrap()
        .unwrap();
        let gh = ok_gh();
        let evidence = format!(
            "log from /home/someone/rsi\nRSI_SESSION_TOKEN={session_token}\ncontact dev@example.com\n{token}\nacme-ml lane PROJ-1234 failed under profile sso_dev"
        );
        let mut redactions = Redactions::literals(vec![session_token.to_string()]);
        redactions.add_project(
            "acme-ml",
            Some("/srv/acme-ml"),
            &["git@github.com:acme-org/acme-ml.git".to_string()],
        );
        redactions.identifiers.push("sso_dev".to_string());
        let url = run(&parsed, evidence, &redactions, &empty_policy(), &gh).unwrap();
        assert_eq!(url, "https://github.com/o/r/issues/7");

        let calls = gh.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(
            calls[0].0,
            rsi_common::external_report::visibility_args(default_repo())
        );
        let (argv, body) = &calls[1];
        let expected_repo = "https://github.com/RSI-Systems/rsi"
            .strip_prefix("https://github.com/")
            .unwrap();
        assert_eq!(
            argv,
            &vec![
                "issue",
                "create",
                "--repo",
                expected_repo,
                "--title",
                &argv[5],
                "--body-file",
                "-"
            ]
        );
        assert!(argv[5].starts_with(rsi_common::external_report::REPORT_TITLE_PREFIX));
        let sent = format!("{} {}", argv.join(" "), body.as_deref().unwrap());
        for leaked in [
            token.as_str(),
            session_token,
            "example.com",
            "someone",
            "acme",
            "PROJ-1234",
            "sso_dev",
        ] {
            assert!(!sent.contains(leaked), "`{leaked}` reached gh: {sent}");
        }
        let body = body.as_deref().unwrap();
        assert!(body.contains("## Failure signature"));
        assert!(body.contains("rsi version:"));
        assert!(body.contains("platform:"));
        // No credential flag or env is ever passed on the command line.
        assert!(!argv.iter().any(|arg| arg.contains("token")));
    }

    #[test]
    fn dry_run_sends_nothing_and_unauthenticated_gh_says_how_to_log_in() {
        let mut parsed = parse(&args(&["--title", "t", "--failure", "f", "--dry-run"]))
            .unwrap()
            .unwrap();
        let gh = ok_gh();
        let shown = run(
            &parsed,
            String::new(),
            &Redactions::default(),
            &empty_policy(),
            &gh,
        )
        .unwrap();
        assert!(shown.contains(rsi_common::external_report::REPORT_MARKER));
        assert!(shown.starts_with("title: [rsi-report] t\n"));
        assert!(gh.calls.lock().unwrap().is_empty());

        parsed.dry_run = false;
        let denied = FakeGh {
            calls: Mutex::new(Vec::new()),
            reply: GhOutput {
                success: false,
                stdout: String::new(),
                stderr: "To get started with GitHub CLI, please run:  gh auth login".into(),
            },
            visibility: None,
        };
        let error = run(
            &parsed,
            String::new(),
            &Redactions::default(),
            &empty_policy(),
            &denied,
        )
        .unwrap_err();
        assert_eq!(error, GhError::Unauthenticated);
    }

    #[test]
    fn missing_and_expired_auth_refuse_once_without_credential_fallback() {
        struct RefusedGh {
            error: GhError,
            calls: Mutex<usize>,
        }
        impl GhRunner for RefusedGh {
            fn run(&self, _: &[String], _: Option<&str>) -> Result<GhOutput, GhError> {
                *self.calls.lock().unwrap() += 1;
                Err(self.error)
            }
        }
        let parsed = parse(&args(&["--title", "t", "--failure", "f"]))
            .unwrap()
            .unwrap();
        for error in [GhError::Missing, GhError::Unauthenticated, GhError::Expired] {
            let gh = RefusedGh {
                error,
                calls: Mutex::new(0),
            };
            assert_eq!(
                run(
                    &parsed,
                    String::new(),
                    &Redactions::default(),
                    &empty_policy(),
                    &gh
                ),
                Err(error)
            );
            assert_eq!(*gh.calls.lock().unwrap(), 1);
        }
        let denied = FakeGh {
            calls: Mutex::new(Vec::new()),
            reply: GhOutput {
                success: false,
                stdout: String::new(),
                stderr: "token expired: nonstandard!short~credential".into(),
            },
            visibility: None,
        };
        assert_eq!(
            run(
                &parsed,
                String::new(),
                &Redactions::default(),
                &empty_policy(),
                &denied
            ),
            Err(GhError::Expired)
        );
        assert_eq!(denied.calls.lock().unwrap().len(), 1);
    }

    /// #7098 acceptance 2: with no `--repo`, the report goes to the private RSI
    /// repository, the visibility probe names it and, answered PRIVATE, the
    /// issue is created there; the public code export is never the target.
    #[test]
    fn a_report_with_the_default_repo_passes_the_private_check_and_files_there() {
        let parsed = parse(&args(&["--title", "t", "--failure", "f"]))
            .unwrap()
            .unwrap();
        assert_eq!(parsed.repo, default_repo());
        assert_ne!(parsed.repo, rsi_common::external_report::code_repo());
        let gh = ok_gh();
        assert_eq!(
            run(
                &parsed,
                String::new(),
                &Redactions::default(),
                &empty_policy(),
                &gh
            ),
            Ok("https://github.com/o/r/issues/7".to_string())
        );
        let calls = gh.calls.lock().unwrap();
        assert_eq!(
            calls[0].0,
            rsi_common::external_report::visibility_args(default_repo())
        );
        assert!(calls[1].0.contains(&default_repo().to_string()));
        assert!(
            !calls[1]
                .0
                .contains(&rsi_common::external_report::code_repo().to_string())
        );
    }
    /// #6168: a public (or unprovable) repository refuses before anything is sent.
    #[test]
    fn a_repository_that_is_not_private_refuses_before_sending() {
        let parsed = parse(&args(&["--title", "t", "--failure", "f"]))
            .unwrap()
            .unwrap();
        for (visibility, expected) in [
            ("PUBLIC", GhError::PublicRepository),
            ("public", GhError::PublicRepository),
            ("INTERNAL", GhError::PublicRepository),
            ("", GhError::VisibilityUnknown),
            ("maybe", GhError::VisibilityUnknown),
        ] {
            let gh = FakeGh {
                visibility: Some(visibility),
                ..ok_gh()
            };
            assert_eq!(
                run(
                    &parsed,
                    String::new(),
                    &Redactions::default(),
                    &empty_policy(),
                    &gh
                ),
                Err(expected),
                "{visibility}"
            );
            let calls = gh.calls.lock().unwrap();
            assert_eq!(
                calls.len(),
                1,
                "{visibility}: only the visibility probe ran"
            );
            assert_eq!(calls[0].0[..2], ["repo".to_string(), "view".to_string()]);
        }
    }

    /// #6864 acceptance: a draft naming a registered project, an operator-local
    /// term or another project's Issue is refused before `gh` runs, dry run
    /// included. Synthetic names only.
    #[test]
    fn a_draft_naming_a_hub_project_or_operator_term_is_refused_before_gh_runs() {
        let mut policy = empty_policy();
        policy.add_project("zephyrquill", Some("/srv/fixtures/zephyrquill"), &[]);
        policy.add_terms(["Marrowfen".to_string()]);
        for (flags, evidence, field) in [
            (
                &["--title", "zephyrquill stalls", "--failure", "f"][..],
                "",
                "--title",
            ),
            (
                &["--title", "t", "--failure", "f"][..],
                "for marrowfen",
                "evidence",
            ),
            (
                &[
                    "--title",
                    "t",
                    "--failure",
                    "f",
                    "--steps",
                    "see Quillbase #12",
                ][..],
                "",
                "--steps",
            ),
        ] {
            for dry_run in [false, true] {
                let mut parsed = parse(&args(flags)).unwrap().unwrap();
                parsed.dry_run = dry_run;
                let gh = ok_gh();
                let error = run(
                    &parsed,
                    evidence.to_string(),
                    &Redactions::default(),
                    &policy,
                    &gh,
                )
                .unwrap_err();
                let GhError::OutboundRefused(refusal) = error else {
                    panic!("{flags:?}: expected an outbound refusal, got {error:?}");
                };
                assert_eq!(refusal.field, field, "{flags:?}");
                assert!(gh.calls.lock().unwrap().is_empty(), "{flags:?}: gh ran");
                assert!(error.to_string().starts_with("outbound_text_refused:"));
            }
        }
        // A clean draft still files.
        let parsed = parse(&args(&["--title", "queue stall", "--failure", "f"]))
            .unwrap()
            .unwrap();
        let gh = ok_gh();
        run(&parsed, String::new(), &Redactions::default(), &policy, &gh).unwrap();
        assert_eq!(gh.calls.lock().unwrap().len(), 2);
    }

    /// #6871 acceptance: with a project registered at the home directory and
    /// named like a home path segment (the hub's shape), a draft whose evidence
    /// carries home paths files, and the rendered `gh` write passes the same
    /// check `SystemGh` runs. A foreign project's name is still refused.
    #[test]
    fn a_draft_with_home_paths_files_when_a_project_is_named_like_a_home_segment() {
        let Some(home) = dirs::home_dir() else {
            return;
        };
        let home = home.to_string_lossy().into_owned();
        // The production path: the project at home adds no name term to the
        // policy or to the redactions (#6907).
        let no_remotes = |_: &Path| -> Result<Vec<String>, String> { Ok(Vec::new()) };
        let projects = vec![
            ("home".to_string(), Some(home.clone())),
            (
                "zephyrquill".to_string(),
                Some("/srv/fixtures/zephyrquill".to_string()),
            ),
        ];
        let (redactions, policy) = add_projects(
            Redactions::literals(vec![home.clone()]),
            empty_policy(),
            projects,
            None,
            &no_remotes,
        )
        .unwrap();
        let evidence = format!(
            "panicked at {home}/src/rsi/crates/x.rs:12\nlog /home/<user>/.rsi/logs/rsid.log\nHOME is $HOME in the home directory"
        );
        let parsed = parse(&args(&[
            "--title",
            "lander stalls under home",
            "--failure",
            "f",
        ]))
        .unwrap()
        .unwrap();
        let gh = ok_gh();
        let url = run(&parsed, evidence, &redactions, &policy, &gh).unwrap();
        assert_eq!(url, "https://github.com/o/r/issues/7");
        let calls = gh.calls.lock().unwrap();
        let (create, body) = calls.last().unwrap();
        assert_eq!(policy.check_gh(create, body.as_deref()), Ok(()));
        // The word `home` survives in the rendered body: it is not redacted.
        let body = body.as_deref().unwrap();
        assert!(body.contains("$HOME in the home directory"), "{body}");
        drop(calls);

        let parsed = parse(&args(&["--title", "zephyrquill stalls", "--failure", "f"]))
            .unwrap()
            .unwrap();
        assert!(matches!(
            run(&parsed, String::new(), &redactions, &policy, &ok_gh()),
            Err(GhError::OutboundRefused(_))
        ));
    }

    /// #6873: a git remote probe that errors refuses, for a registered project
    /// and for the current directory; it never leaves the remote parts out.
    #[test]
    fn a_remote_probe_error_refuses_instead_of_dropping_remotes() {
        let failing =
            |_: &Path| -> Result<Vec<String>, String> { Err("`git config` exited with 2".into()) };
        let project = vec![(
            "zephyrquill".to_string(),
            Some("/srv/fixtures/zephyrquill".to_string()),
        )];
        let error = add_projects(
            Redactions::default(),
            empty_policy(),
            project.clone(),
            None,
            &failing,
        )
        .unwrap_err();
        assert_eq!(error, remote_probe_refusal("`git config` exited with 2"));
        let error = add_projects(
            Redactions::default(),
            empty_policy(),
            Vec::new(),
            Some(Path::new("/srv/fixtures/cwd")),
            &failing,
        )
        .unwrap_err();
        assert!(error.contains("current directory"), "{error}");
        assert!(error.contains("nothing was sent"), "{error}");

        // A probe that works protects the remote parts in both.
        let remotes = |_: &Path| -> Result<Vec<String>, String> {
            Ok(vec![
                "git@github.com:quill-org/quillbase-core.git".to_string(),
            ])
        };
        let (redactions, policy) = add_projects(
            Redactions::default(),
            empty_policy(),
            project,
            None,
            &remotes,
        )
        .unwrap();
        assert!(redactions.identifiers.contains(&"quill-org".to_string()));
        assert_eq!(
            policy.check_text("pushed by quill-org"),
            Err(rsi_common::outbound_guard::OutboundFinding::ProtectedTerm)
        );
    }

    /// #6180 (d): a missing database refuses: the report would otherwise leave
    /// with no project redactions (a wrong data directory, a HOME override).
    #[test]
    fn a_missing_project_database_refuses_instead_of_scrubbing_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("rsi.db");
        let error = registered_projects(&db).unwrap_err();
        assert!(error.contains("nothing was sent"), "{error}");
        assert!(error.contains(&db.display().to_string()), "{error}");
        assert!(
            error.contains("Start seedd once on this install"),
            "{error}"
        );
        assert!(
            error.contains("run `seed report-issue` as the user"),
            "{error}"
        );
    }

    /// #6168: the registered projects are read from this install's database;
    /// an unreadable one refuses.
    #[test]
    fn registered_projects_come_from_the_local_database_and_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("rsi.db");
        let connection = rusqlite::Connection::open(&db).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE projects (id TEXT PRIMARY KEY, name TEXT NOT NULL, path TEXT);
                 INSERT INTO projects VALUES ('a', 'acme-ml', '/srv/work/acme-ml');
                 INSERT INTO projects VALUES ('b', 'billing-svc', NULL);",
            )
            .unwrap();
        drop(connection);
        let mut projects = registered_projects(&db).unwrap();
        projects.sort();
        assert_eq!(
            projects,
            vec![
                ("acme-ml".to_string(), Some("/srv/work/acme-ml".to_string())),
                ("billing-svc".to_string(), None),
            ]
        );
        let broken = dir.path().join("broken.db");
        std::fs::write(&broken, b"not a database at all, just text").unwrap();
        let error = registered_projects(&broken).unwrap_err();
        assert!(error.contains("nothing was sent"), "{error}");
    }

    #[test]
    fn a_report_started_inside_the_old_property_is_refused_with_one_line() {
        use rsi_common::identity::old_harness::Property;
        let property = Property::for_user_homes(&[PathBuf::from("/nonexistent-user-home/u")]);
        let inside = PathBuf::from("/nonexistent-user-home/u/.rsi/sandboxes/aaaa");
        let outside = PathBuf::from("/nonexistent-user-home/u/work/project");

        let refusal = refuse_started_in_old_property(Some(&inside), &property).unwrap_err();
        assert_eq!(refusal, OLD_PROPERTY_REFUSAL);
        assert!(!refusal.contains('\n'));
        assert_eq!(
            refuse_started_in_old_property(Some(&outside), &property),
            Ok(())
        );
        assert_eq!(refuse_started_in_old_property(None, &property), Ok(()));
    }

    #[test]
    fn a_checkout_of_the_seed_is_recognised_by_its_daemon_crate() {
        let seed = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(seed.path().join("crates/seedd")).unwrap();
        std::fs::write(seed.path().join("crates/seedd/Cargo.toml"), "").unwrap();
        let other = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(other.path().join("crates/rsid")).unwrap();
        std::fs::write(other.path().join("crates/rsid/Cargo.toml"), "").unwrap();

        assert!(is_harness_checkout(seed.path().to_str().unwrap()));
        assert!(!is_harness_checkout(other.path().to_str().unwrap()));
        assert!(!is_harness_checkout("/nonexistent-checkout"));
    }
}
