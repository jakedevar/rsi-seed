//! #7297: typed, repository-bound review-thread resolution (the guard refuses every `gh api graphql` mutation).
use crate::external_report::{GhError, GhRunner, SystemGh, validate_repo};
use crate::outbound_guard::OutboundPolicy;
use crate::report_repo_guard::names_report_repo;
use serde_json::Value;

const THREADS_QUERY: &str = "query($owner:String!,$name:String!,$number:Int!,$after:String){repository(owner:$owner,name:$name){nameWithOwner pullRequest(number:$number){reviewThreads(first:100,after:$after){pageInfo{hasNextPage endCursor} nodes{id isResolved viewerCanResolve}}}}}";
const RESOLVE_MUTATION: &str =
    "mutation($id:ID!){resolveReviewThread(input:{threadId:$id}){thread{id isResolved}}}";
const MAX_PAGES: usize = 50;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolveRequest {
    pub repo: String,
    pub pull_request: u64,
    pub thread_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resolution {
    Resolved,
    AlreadyResolved,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolveError {
    InvalidRepo(String),
    InvalidThread,
    InvalidPullRequest,
    ProtectedRepository,
    ThreadNotFound,
    NotAuthorized,
    Malformed,
    Gh(GhError),
}

impl std::fmt::Display for ResolveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidRepo(reason) => f.write_str(reason),
            Self::InvalidThread => f.write_str("the thread id must be a GitHub review thread node id (PRRT_...)"),
            Self::InvalidPullRequest => f.write_str("the pull request number must be a positive integer"),
            Self::ProtectedRepository => f.write_str(
                "rsi refused (#7297): review threads of the external report repository and the public code export are never resolved from an agent shell; nothing was changed",
            ),
            Self::ThreadNotFound => f.write_str(
                "the thread is not a review thread of that pull request in that repository; nothing was changed",
            ),
            Self::NotAuthorized => f.write_str(
                "GitHub reports this account cannot resolve that thread; nothing was changed",
            ),
            Self::Malformed => f.write_str("GitHub returned an unexpected response; nothing was changed"),
            Self::Gh(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for ResolveError {}

impl From<GhError> for ResolveError {
    fn from(error: GhError) -> Self {
        Self::Gh(error)
    }
}

fn valid_thread_id(id: &str) -> bool {
    id.strip_prefix("PRRT_").is_some_and(|rest| {
        !rest.is_empty()
            && rest.len() <= 128
            && rest
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    })
}

pub fn check_request(request: &ResolveRequest) -> Result<(), ResolveError> {
    validate_repo(&request.repo).map_err(ResolveError::InvalidRepo)?;
    if names_report_repo(&request.repo) {
        return Err(ResolveError::ProtectedRepository);
    }
    if request.pull_request == 0 || request.pull_request > i32::MAX as u64 {
        return Err(ResolveError::InvalidPullRequest);
    }
    if !valid_thread_id(&request.thread_id) {
        return Err(ResolveError::InvalidThread);
    }
    Ok(())
}

fn threads_args(owner: &str, name: &str, number: u64, after: Option<&str>) -> Vec<String> {
    let mut args: Vec<String> = [
        "api".to_owned(),
        "graphql".to_owned(),
        "-f".to_owned(),
        format!("query={THREADS_QUERY}"),
        "-f".to_owned(),
        format!("owner={owner}"),
        "-f".to_owned(),
        format!("name={name}"),
        "-F".to_owned(),
        format!("number={number}"),
    ]
    .into();
    if let Some(cursor) = after {
        args.extend(["-f".to_owned(), format!("after={cursor}")]);
    }
    args
}

fn resolve_args(thread_id: &str) -> Vec<String> {
    vec![
        "api".to_owned(),
        "graphql".to_owned(),
        "-f".to_owned(),
        format!("query={RESOLVE_MUTATION}"),
        "-f".to_owned(),
        format!("id={thread_id}"),
    ]
}

struct ThreadState {
    resolved: bool,
    can_resolve: bool,
}

fn find_thread(
    gh: &dyn GhRunner,
    owner: &str,
    name: &str,
    request: &ResolveRequest,
) -> Result<ThreadState, ResolveError> {
    let mut after: Option<String> = None;
    for _ in 0..MAX_PAGES {
        let output = gh
            .run(
                &threads_args(owner, name, request.pull_request, after.as_deref()),
                None,
            )?
            .checked()?;
        let body: Value =
            serde_json::from_str(&output.stdout).map_err(|_| ResolveError::Malformed)?;
        if body["data"]["repository"].is_null() && body["data"].is_object() {
            return Err(ResolveError::ThreadNotFound);
        }
        let canonical = body["data"]["repository"]["nameWithOwner"]
            .as_str()
            .ok_or(ResolveError::Malformed)?;
        if names_report_repo(canonical) {
            return Err(ResolveError::ProtectedRepository);
        }
        let threads = &body["data"]["repository"]["pullRequest"]["reviewThreads"];
        let Some(nodes) = threads["nodes"].as_array() else {
            return if body["data"]["repository"]["pullRequest"].is_null()
                && body["data"].is_object()
            {
                Err(ResolveError::ThreadNotFound)
            } else {
                Err(ResolveError::Malformed)
            };
        };
        if let Some(node) = nodes
            .iter()
            .find(|node| node["id"].as_str() == Some(request.thread_id.as_str()))
        {
            return Ok(ThreadState {
                resolved: node["isResolved"]
                    .as_bool()
                    .ok_or(ResolveError::Malformed)?,
                can_resolve: node["viewerCanResolve"].as_bool().unwrap_or(false),
            });
        }
        let page = &threads["pageInfo"];
        if page["hasNextPage"].as_bool() != Some(true) {
            return Err(ResolveError::ThreadNotFound);
        }
        match page["endCursor"].as_str() {
            Some(cursor) => after = Some(cursor.to_owned()),
            None => return Err(ResolveError::Malformed),
        }
    }
    Err(ResolveError::ThreadNotFound)
}

pub fn resolve_review_thread_with_system_gh(
    request: &ResolveRequest,
) -> Result<Resolution, ResolveError> {
    resolve_review_thread(&SystemGh::new(OutboundPolicy::empty()), request)
}

pub fn resolve_review_thread(
    gh: &dyn GhRunner,
    request: &ResolveRequest,
) -> Result<Resolution, ResolveError> {
    check_request(request)?;
    let (owner, name) = request
        .repo
        .split_once('/')
        .ok_or_else(|| ResolveError::InvalidRepo("not an OWNER/REPO name".to_owned()))?;
    let state = find_thread(gh, owner, name, request)?;
    if state.resolved {
        return Ok(Resolution::AlreadyResolved);
    }
    if !state.can_resolve {
        return Err(ResolveError::NotAuthorized);
    }
    let output = gh.run(&resolve_args(&request.thread_id), None)?.checked()?;
    let body: Value = serde_json::from_str(&output.stdout).map_err(|_| ResolveError::Malformed)?;
    let thread = &body["data"]["resolveReviewThread"]["thread"];
    if thread["id"].as_str() == Some(request.thread_id.as_str())
        && thread["isResolved"].as_bool() == Some(true)
    {
        Ok(Resolution::Resolved)
    } else {
        Err(ResolveError::Malformed)
    }
}

#[cfg(test)]
#[path = "review_thread_tests.rs"]
mod tests;
