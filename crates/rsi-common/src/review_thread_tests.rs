use super::*;
use crate::external_report::{GhOutput, code_repo, default_repo};
use std::sync::Mutex;

struct ScriptedGh {
    replies: Mutex<Vec<Result<String, GhError>>>,
    calls: Mutex<Vec<Vec<String>>>,
}

impl ScriptedGh {
    fn new(replies: Vec<Result<String, GhError>>) -> Self {
        Self {
            replies: Mutex::new(replies),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<Vec<String>> {
        self.calls.lock().unwrap().clone()
    }
}

impl GhRunner for ScriptedGh {
    fn run(&self, args: &[String], _stdin: Option<&str>) -> Result<GhOutput, GhError> {
        self.calls.lock().unwrap().push(args.to_vec());
        let reply = self.replies.lock().unwrap().remove(0)?;
        Ok(GhOutput {
            success: true,
            stdout: reply,
            stderr: String::new(),
        })
    }
}

fn request(repo: &str) -> ResolveRequest {
    ResolveRequest {
        repo: repo.to_owned(),
        pull_request: 12,
        thread_id: "PRRT_kwDOabc123".to_owned(),
    }
}

fn threads_page(nodes: &str, next: Option<&str>) -> Result<String, GhError> {
    let page = match next {
        Some(cursor) => format!("{{\"hasNextPage\":true,\"endCursor\":\"{cursor}\"}}"),
        None => "{\"hasNextPage\":false,\"endCursor\":null}".to_owned(),
    };
    Ok(format!(
        "{{\"data\":{{\"repository\":{{\"nameWithOwner\":\"acme/widgets\",\"pullRequest\":{{\"reviewThreads\":{{\"pageInfo\":{page},\"nodes\":[{nodes}]}}}}}}}}}}"
    ))
}

fn thread(id: &str, resolved: bool, can_resolve: bool) -> String {
    format!("{{\"id\":\"{id}\",\"isResolved\":{resolved},\"viewerCanResolve\":{can_resolve}}}")
}

fn resolved_reply(id: &str) -> Result<String, GhError> {
    Ok(format!(
        "{{\"data\":{{\"resolveReviewThread\":{{\"thread\":{{\"id\":\"{id}\",\"isResolved\":true}}}}}}}}"
    ))
}

#[test]
fn a_protected_repository_is_refused_before_gh_runs() {
    for repo in [default_repo(), code_repo()] {
        for text in [repo.to_owned(), repo.to_ascii_uppercase()] {
            let gh = ScriptedGh::new(Vec::new());
            let result = resolve_review_thread(&gh, &request(&text));
            assert_eq!(result, Err(ResolveError::ProtectedRepository), "{text}");
            assert!(gh.calls().is_empty(), "{text}");
        }
    }
}

#[test]
fn malformed_input_is_refused_before_gh_runs() {
    let gh = ScriptedGh::new(Vec::new());
    assert!(matches!(
        resolve_review_thread(&gh, &request("not-a-slug")),
        Err(ResolveError::InvalidRepo(_))
    ));
    let mut bad_thread = request("acme/widgets");
    bad_thread.thread_id = "PRRT_x\"}) { evil".to_owned();
    assert_eq!(
        resolve_review_thread(&gh, &bad_thread),
        Err(ResolveError::InvalidThread)
    );
    bad_thread.thread_id = "I_kwDOabc".to_owned();
    assert_eq!(
        resolve_review_thread(&gh, &bad_thread),
        Err(ResolveError::InvalidThread)
    );
    let mut zero = request("acme/widgets");
    zero.pull_request = 0;
    assert_eq!(
        resolve_review_thread(&gh, &zero),
        Err(ResolveError::InvalidPullRequest)
    );
    assert!(gh.calls().is_empty());
}

#[test]
fn an_in_scope_thread_is_looked_up_in_the_named_pull_request_then_resolved() {
    let gh = ScriptedGh::new(vec![
        threads_page(&thread("PRRT_kwDOabc123", false, true), None),
        resolved_reply("PRRT_kwDOabc123"),
    ]);
    assert_eq!(
        resolve_review_thread(&gh, &request("acme/widgets")),
        Ok(Resolution::Resolved)
    );
    let calls = gh.calls();
    assert_eq!(calls.len(), 2);
    for expected in ["owner=acme", "name=widgets", "number=12"] {
        assert!(calls[0].contains(&expected.to_owned()), "{expected}");
    }
    assert!(calls[1].contains(&"id=PRRT_kwDOabc123".to_owned()));
    assert!(
        calls[1]
            .iter()
            .any(|arg| arg.contains("resolveReviewThread"))
    );
}

#[test]
fn a_thread_on_a_later_page_is_found() {
    let gh = ScriptedGh::new(vec![
        threads_page(&thread("PRRT_other", false, true), Some("CURSOR1")),
        threads_page(&thread("PRRT_kwDOabc123", false, true), None),
        resolved_reply("PRRT_kwDOabc123"),
    ]);
    assert_eq!(
        resolve_review_thread(&gh, &request("acme/widgets")),
        Ok(Resolution::Resolved)
    );
    assert!(gh.calls()[1].contains(&"after=CURSOR1".to_owned()));
}

#[test]
fn a_thread_outside_the_pull_request_is_never_mutated() {
    let gh = ScriptedGh::new(vec![threads_page(&thread("PRRT_other", false, true), None)]);
    assert_eq!(
        resolve_review_thread(&gh, &request("acme/widgets")),
        Err(ResolveError::ThreadNotFound)
    );
    assert_eq!(gh.calls().len(), 1);

    let missing_pr = ScriptedGh::new(vec![Ok(
        "{\"data\":{\"repository\":{\"nameWithOwner\":\"acme/widgets\",\"pullRequest\":null}}}"
            .to_owned(),
    )]);
    assert_eq!(
        resolve_review_thread(&missing_pr, &request("acme/widgets")),
        Err(ResolveError::ThreadNotFound)
    );
}

#[test]
fn a_thread_the_account_cannot_resolve_is_never_mutated() {
    let gh = ScriptedGh::new(vec![threads_page(
        &thread("PRRT_kwDOabc123", false, false),
        None,
    )]);
    assert_eq!(
        resolve_review_thread(&gh, &request("acme/widgets")),
        Err(ResolveError::NotAuthorized)
    );
    assert_eq!(gh.calls().len(), 1);
}

#[test]
fn an_already_resolved_thread_is_a_no_op() {
    let gh = ScriptedGh::new(vec![threads_page(
        &thread("PRRT_kwDOabc123", true, false),
        None,
    )]);
    assert_eq!(
        resolve_review_thread(&gh, &request("acme/widgets")),
        Ok(Resolution::AlreadyResolved)
    );
    assert_eq!(gh.calls().len(), 1);
}

#[test]
fn a_mutation_reply_that_does_not_confirm_resolution_is_an_error() {
    let gh = ScriptedGh::new(vec![
        threads_page(&thread("PRRT_kwDOabc123", false, true), None),
        Ok("{\"data\":{\"resolveReviewThread\":{\"thread\":{\"id\":\"PRRT_kwDOabc123\",\"isResolved\":false}}}}".to_owned()),
    ]);
    assert_eq!(
        resolve_review_thread(&gh, &request("acme/widgets")),
        Err(ResolveError::Malformed)
    );
}

#[test]
fn gh_failures_surface_typed() {
    let gh = ScriptedGh::new(vec![Err(GhError::Unauthenticated)]);
    assert_eq!(
        resolve_review_thread(&gh, &request("acme/widgets")),
        Err(ResolveError::Gh(GhError::Unauthenticated))
    );
}

fn page_of(canonical: &str, nodes: &str) -> Result<String, GhError> {
    Ok(format!(
        "{{\"data\":{{\"repository\":{{\"nameWithOwner\":\"{canonical}\",\"pullRequest\":{{\"reviewThreads\":{{\"pageInfo\":{{\"hasNextPage\":false,\"endCursor\":null}},\"nodes\":[{nodes}]}}}}}}}}}}"
    ))
}

#[test]
fn a_redirected_name_that_resolves_to_a_protected_repository_is_never_mutated() {
    for protected in [default_repo(), code_repo()] {
        let gh = ScriptedGh::new(vec![
            page_of(protected, &thread("PRRT_kwDOabc123", false, true)),
            resolved_reply("PRRT_kwDOabc123"),
        ]);
        assert_eq!(
            resolve_review_thread(&gh, &request("acme/old-name")),
            Err(ResolveError::ProtectedRepository),
            "{protected}"
        );
        assert_eq!(gh.calls().len(), 1, "{protected}");
    }
}

#[test]
fn a_redirected_name_that_resolves_to_an_unprotected_repository_is_resolved() {
    let gh = ScriptedGh::new(vec![
        page_of("acme/renamed", &thread("PRRT_kwDOabc123", false, true)),
        resolved_reply("PRRT_kwDOabc123"),
    ]);
    assert_eq!(
        resolve_review_thread(&gh, &request("acme/widgets")),
        Ok(Resolution::Resolved)
    );
}

#[test]
fn a_reply_without_the_canonical_name_is_malformed() {
    let gh = ScriptedGh::new(vec![Ok(
        "{\"data\":{\"repository\":{\"pullRequest\":{\"reviewThreads\":{\"pageInfo\":{\"hasNextPage\":false,\"endCursor\":null},\"nodes\":[]}}}}}".to_owned(),
    )]);
    assert_eq!(
        resolve_review_thread(&gh, &request("acme/widgets")),
        Err(ResolveError::Malformed)
    );
    assert_eq!(gh.calls().len(), 1);
}

#[test]
fn url_and_git_suffix_forms_of_protected_repositories_are_refused() {
    for repo in [default_repo(), code_repo()] {
        for text in [
            format!("{repo}.git"),
            format!("https://github.com/{repo}"),
            format!("{}.GIT", repo.to_ascii_uppercase()),
        ] {
            let gh = ScriptedGh::new(Vec::new());
            let result = resolve_review_thread(&gh, &request(&text));
            assert!(
                matches!(
                    result,
                    Err(ResolveError::ProtectedRepository | ResolveError::InvalidRepo(_))
                ),
                "{text}: {result:?}"
            );
            assert!(gh.calls().is_empty(), "{text}");
        }
    }
}

#[test]
fn pagination_that_cannot_continue_or_never_ends_fails_closed() {
    let no_cursor = ScriptedGh::new(vec![Ok(
        "{\"data\":{\"repository\":{\"nameWithOwner\":\"acme/widgets\",\"pullRequest\":{\"reviewThreads\":{\"pageInfo\":{\"hasNextPage\":true,\"endCursor\":null},\"nodes\":[]}}}}}".to_owned(),
    )]);
    assert_eq!(
        resolve_review_thread(&no_cursor, &request("acme/widgets")),
        Err(ResolveError::Malformed)
    );

    let endless = ScriptedGh::new(
        (0..MAX_PAGES)
            .map(|_| threads_page(&thread("PRRT_other", false, true), Some("C")))
            .collect(),
    );
    assert_eq!(
        resolve_review_thread(&endless, &request("acme/widgets")),
        Err(ResolveError::ThreadNotFound)
    );
    assert_eq!(endless.calls().len(), MAX_PAGES);
}

#[test]
fn an_unsuccessful_gh_output_is_a_typed_error_not_parsed() {
    struct Failing;
    impl GhRunner for Failing {
        fn run(&self, _args: &[String], _stdin: Option<&str>) -> Result<GhOutput, GhError> {
            Ok(GhOutput {
                success: false,
                stdout: "{\"data\":{}}".to_owned(),
                stderr: String::new(),
            })
        }
    }
    assert!(matches!(
        resolve_review_thread(&Failing, &request("acme/widgets")),
        Err(ResolveError::Gh(_))
    ));
}

#[test]
fn the_system_gh_entry_refuses_a_protected_repository_before_any_gh_call() {
    assert_eq!(
        resolve_review_thread_with_system_gh(&request(default_repo())),
        Err(ResolveError::ProtectedRepository)
    );
}
