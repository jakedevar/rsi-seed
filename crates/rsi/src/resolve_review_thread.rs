//! #7297: `seed resolve-review-thread`; the logic is `rsi_common::review_thread`.

use rsi_common::review_thread::{
    Resolution, ResolveRequest, check_request, resolve_review_thread_with_system_gh,
};

pub const USAGE: &str = "\
  seed resolve-review-thread --repo OWNER/REPO --pr NUMBER --thread PRRT_ID
      Resolve one review thread of pull request NUMBER with this machine's own
      `gh` login. The thread must belong to that pull request in that
      repository and GitHub must report that the account may resolve it;
      anything else changes nothing. Threads of the external report repository
      and the public code export are refused. Find thread ids with
      `gh api graphql` queries (reads are not guarded).";

#[must_use]
pub fn parse(args: &[String]) -> Option<Result<ResolveRequest, String>> {
    let (command, rest) = args.split_first()?;
    (command == "resolve-review-thread").then(|| parse_flags(rest))
}

fn parse_flags(args: &[String]) -> Result<ResolveRequest, String> {
    let mut repo = None;
    let mut pull_request = None;
    let mut thread_id = None;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => (flag, Some(value.to_owned())),
            _ => (arg.as_str(), None),
        };
        if !matches!(flag, "--repo" | "--pr" | "--thread") {
            return Err(format!("unknown argument `{arg}`"));
        }
        let value = inline
            .or_else(|| args.next().cloned())
            .ok_or_else(|| format!("{flag} needs a value"))?;
        match flag {
            "--repo" => repo = Some(value),
            "--pr" => {
                pull_request = Some(
                    value
                        .parse::<u64>()
                        .map_err(|_| "--pr needs a pull request number".to_owned())?,
                );
            }
            _ => thread_id = Some(value),
        }
    }
    Ok(ResolveRequest {
        repo: repo.ok_or("`seed resolve-review-thread` needs --repo")?,
        pull_request: pull_request.ok_or("`seed resolve-review-thread` needs --pr")?,
        thread_id: thread_id.ok_or("`seed resolve-review-thread` needs --thread")?,
    })
}

pub fn run_cli(request: &ResolveRequest) -> Result<String, String> {
    check_request(request).map_err(|error| error.to_string())?;
    resolve_review_thread_with_system_gh(request)
        .map(|resolution| render(request, resolution))
        .map_err(|error| error.to_string())
}

fn render(request: &ResolveRequest, resolution: Resolution) -> String {
    match resolution {
        Resolution::Resolved => format!(
            "resolved review thread {} of {}#{}",
            request.thread_id, request.repo, request.pull_request
        ),
        Resolution::AlreadyResolved => format!(
            "review thread {} of {}#{} was already resolved",
            request.thread_id, request.repo, request.pull_request
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(flags: &[&str]) -> Vec<String> {
        std::iter::once("resolve-review-thread")
            .chain(flags.iter().copied())
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn flags_parse_into_a_request() {
        let parsed = parse(&words(&[
            "--repo",
            "acme/widgets",
            "--pr=12",
            "--thread",
            "PRRT_abc",
        ]))
        .expect("command")
        .expect("flags");
        assert_eq!(
            parsed,
            ResolveRequest {
                repo: "acme/widgets".to_owned(),
                pull_request: 12,
                thread_id: "PRRT_abc".to_owned(),
            }
        );
    }

    #[test]
    fn other_commands_and_incomplete_flags_are_not_accepted() {
        assert!(parse(&["report-issue".to_owned()]).is_none());
        for flags in [
            vec!["--repo", "acme/widgets", "--pr", "1"],
            vec!["--repo", "acme/widgets", "--pr", "x", "--thread", "PRRT_a"],
            vec!["--bogus", "1"],
        ] {
            let result = parse(&words(&flags)).expect("command");
            assert!(result.is_err(), "{flags:?}");
        }
    }

    #[test]
    fn a_protected_repository_is_refused_without_running_gh() {
        let request = ResolveRequest {
            repo: rsi_common::external_report::default_repo().to_owned(),
            pull_request: 1,
            thread_id: "PRRT_abc".to_owned(),
        };
        let error = run_cli(&request).expect_err("refused");
        assert!(error.contains("#7297"), "{error}");
    }
}
