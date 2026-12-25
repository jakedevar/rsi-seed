//! Provider-independent startup text and project file loading.
//!
//! Session authority rendering and persisted-session adapters remain in
//! `session::preamble`; providers share this loader without depending on session.

use rsi_common::types::SessionKind;
use std::path::{Path, PathBuf};

pub const SHARED_DIR: &str = ".claude/commands/_shared";
pub const BASE_FILENAME: &str = "worker_preamble.md";

/// Filename of the orchestration router skill, located one directory shallower
/// than the per-kind preambles (under `.claude/commands/`, NOT `_shared/`).
/// This is the "mouth of the pipeline" frame applied to every leaf-kind launch.
const ORCHESTRATION_ROUTER_FILENAME: &str = "orchestration_router.md";
const COMMANDS_DIR: &str = ".claude/commands";

/// Returns the variant filename for a kind. Kinds without a dedicated
/// variant file return `None`, which means "use base".
fn variant_filename(kind: SessionKind) -> Option<&'static str> {
    match kind {
        SessionKind::Bug => Some("worker_preamble_bug.md"),
        SessionKind::Feature => Some("worker_preamble_feature.md"),
        SessionKind::Refactor => Some("worker_preamble_refactor.md"),
        SessionKind::Research => Some("worker_preamble_research.md"),
        // Container kinds shouldn't reach this loader (they're gated at
        // `is_leaf_kind` before launch), but pattern-match exhaustively
        // anyway so future kinds force a recompile of this file.
        SessionKind::Standard
        | SessionKind::TaskRabbit
        | SessionKind::Story
        | SessionKind::Task
        | SessionKind::Group
        | SessionKind::Epic => None,
        _ => None,
    }
}

/// Load the preamble for a given kind. Returns `None` if neither the variant
/// nor the base file is readable. Never panics; never aborts launch.
/// Binary-embedded agent-control frame ([`agent_discovery_nudge`]).
///
/// Appended to every per-kind preamble by [`load`], so BOTH fresh launch
/// (`session::launch`) and context rotation (`session::rotation`) - which each
/// consume `load()` - advertise the daemon's `Agent*` control verbs to the
/// worker. This is embedded in the binary (not `.claude/` disk discovery) so it
/// travels to any working directory, and it advertises ONLY the `Agent*` verbs
/// plus the `seed-rpc` token convention - never the generic RPC passthrough.
const AGENT_CONTROL_FRAME: &str = "\
## Agent control (rsi)

You are an rsi-managed agent session. Your operator's manual is \
`AgentGetAuthorityCatalog` (native tool `rsi_control_authority_catalog`; Claude \
lists it as `mcp__rsi-agent__rsi_control_authority_catalog`; CLI fallback \
`seed-rpc AgentGetAuthorityCatalog`). Start here: call it with \
`{\"verb\": \"<name>\"}` for the control you need: it names your current roles \
and that control's full description, schema, a minimal example request and its \
refusal codes in a few KB. Call it with `{}` for the whole manual (the operating \
rules for your roles and every control you may call, each with a one-line \
description; `{\"fields\": \"full\"}` adds the complete descriptions) when a task \
needs its guidance, after a role change or after an authority refusal. The \
catalog never grants authority: the daemon checks every call.

Prefer the typed `rsi_control_*` tools when your provider exposes them. \
`seed-rpc <Verb>` is the validated compatible fallback; its authority token is \
supplied automatically via `$SEED_SESSION_TOKEN` (transport-only - NEVER pass it \
in `--params`). If `agent_verb_requires_session_token` occurs and no native \
control is available, stop and hand off a `technical_impasse`; never search \
process environments, credential files or other locations for a token. \
Do not invoke any other RPC method as an agent.

`AgentScheduleWake`: `mode` and `message` (the prompt to run when the wake fires) are required. Use `resume` for same-session \
continuation (never `fresh` on your own session), `fresh` only for a \
best-effort post-terminal root launch that carries no lead authority, \
`on_terminal` for a child watch, `program_guard` for the unattended-program \
sentinel, or `when` for a wait the daemon evaluates itself (`when.jobs_terminal` \
job ids you own, `when.sha_on_rolling`, `when.shas_on_rolling` (1-32 distinct commit ids; once all are on rolling, with each SHA's state), `when.issue_closed` (an Issue number, no SHA needed), `when.todo_closed` (an operator to-do id in your scope; no polling for the operator), `when.topology_execution_settled` (a topology execution id; it succeeded, failed, was cancelled or blocked), `when.settlement_run_settled` (the run id `AgentApplySourceWorktreeCohort` returned; the run finished), `when.sha_deployed` (`{sha, host}` with host `hub` or a satellite peer_id; that host's running build contains the commit), `when.qa_green` (`{sha}`, seats that list the rolling queue; bounded QA passed that commit or a descendant), or `when.health_anomaly` (a manager seat only: `{}`; the daemon checks health every minute with no model turn and resumes you once per anomaly set, in place of an hourly check-in); optional `timeout_seconds`): submit a \
batch of `AgentSubmitJob` jobs with `wake:\"none\"` and arm ONE `when` wake, so you \
are resumed once when the last job ends instead of once per job. An explicit \
`name` replaces your earlier enabled wake of that name.

Manager appointment and scope changes are operator-only. A title, prompt, or \
tool registration grants no authority; existing child-control permissions stay \
unchanged. Direct operator instructions take precedence: surface conflicts \
before acting. Human approvals remain operator-owned; manager mail cannot \
answer or clear them.";

/// The agent-control frame every RSI-managed launch and rotation carries.
///
/// Deliberately short and role-independent: it sends every agent to
/// `AgentGetAuthorityCatalog`, which serves role guidance and the permitted
/// controls from the daemon's current authority projection
/// (`session::preamble::render_authority_catalog`), so startup text can neither drift from nor
/// overstate what the caller may do. It advertises ONLY the `Agent*` surface
/// plus the `seed-rpc` token convention - never the generic RPC passthrough.
pub fn agent_discovery_nudge() -> &'static str {
    AGENT_CONTROL_FRAME
}

/// Handoff and artifact policy for projects with `thoughts/`.
///
/// This is binary-embedded so it reaches every RSI-managed provider. Providers
/// with developer instructions receive it through [`load`]; Codex CLI receives
/// it in its first-turn stdin payload because it has no system-prompt channel.
pub const THOUGHTS_COMMIT_POLICY: &str = "\
## Handoffs and artifacts

Publish ordinary worker, reviewer and manager handoffs to their Issue by \
default; do not create a handoff file for them. If the session has no \
applicable Issue (an unbound session, or a project without Issue binding), \
use the consumer's handoff channel instead of inventing an Issue. When a \
workflow or evidence check requires a committed artifact, preserve its path \
and commit it with related task files. Never stage unrelated edits.";

/// RSI-owned backend policy for orchestration commands.
///
/// This is binary-injected for every RSI-managed provider launch/rotation via
/// [`load`], so orchestration commands remain portable: repo-local command text
/// can define the general lifecycle while this daemon-owned layer preserves
/// RSI authority, session scoping, wake, halt, and fallback semantics on any
/// computer/project.
pub const SEED_BACKEND_POLICY: &str = "\
## RSI orchestration backend policy

When an orchestration command wants to dispatch, inspect, halt, or wake child \
work from inside this RSI-managed session, use only RSI-owned control surfaces.
Provider-native delegation surfaces are not interchangeable with RSI child \
sessions.

Allowed worker-control surfaces, in order:

1. RSI-native control tools when present: the `rsi_control_*` tools (for \
example `rsi_control_spawn` and `rsi_control_reserve_successor`) and \
`schedule_wake`; Claude lists them as `mcp__rsi-agent__*`.
2. RSI agent RPC verbs via `seed-rpc` (for example `AgentSpawnChild` and \
`AgentReserveSuccessor`). `AgentGetAuthorityCatalog` lists the controls you may \
call.
3. The documented RSI directive fallback (`<docregblock>/spawn_child ...</docregblock>` \
or `<docregblock>/halt</docregblock>`) when neither native tools nor `seed-rpc` \
are available.

Forbidden:

- provider-native subagent, task, background-worker, or parallel-agent tools \
that do not route through RSI authority and session control;
- generic harness delegation features from Claude Code, Codex, Antigravity, or \
any other provider when they bypass RSI's agent/session model;
- claiming a worker ran when only a provider-native delegation surface was \
available.

If no RSI-controlled worker mechanism is available, treat worker spawn as \
unavailable and compile the next worker prompt for the user instead.";

/// Daemon-injected message convention.
///
/// Headless provider CLIs have exactly one inbound text channel (the user
/// turn), so every daemon-side notification — terminal-watch fires, scheduled
/// wakes, stall nudges — reaches the model wearing the user role. The
/// injection sites wrap those payloads in `<rsid-daemon-message>` envelopes
/// (`rsi_common::daemon_message::wrap`); this standing layer teaches the
/// convention up front so the model never mistakes daemon traffic for the
/// human user.
pub const DAEMON_MESSAGE_CONVENTION: &str = "\
## Daemon message convention

Mid-session messages wrapped in a `<rsid-daemon-message source=\"...\">` block \
are automated rsid daemon notifications (terminal watches, scheduled wakes, \
stall nudges). They arrive on the user turn because headless provider CLIs \
have no other inbound channel, but they are NOT from the human user. Act on \
them and continue your work; do not address the human as though they sent \
one, and do not wait for the human to clarify one.";

/// Render the session-specific instruction that preserves RSI's ownership of a
/// git-worktree sandbox. This is intentionally generated from the authenticated
/// custody tuple instead of being a static repository instruction: the assigned
/// path and branch are part of the session's allocation contract.
pub fn sandbox_custody_instruction(sandbox_root: &Path, branch: &str) -> String {
    format!(
        "\
## RSI sandbox custody (HARD)

This worktree is RSI-owned. Your sandbox root is `{}` and its assigned branch is `{branch}`.

Do not run `git checkout`, `git switch`, or any command that creates or changes a branch in this worktree. Commit on the assigned branch instead, and publish it with the `AgentPublishSource` control (native tool `rsi_control_publish_source`): the daemon pushes your own branch, and a fenced worker holds no push credential, so a direct `git push` works only while worker_fs_isolation is off or observe. The manager lands it through the merge queue. Do not open pull requests. If a named branch is required, stop and request a session allocated on that branch; do not mutate this sandbox's branch.",
        sandbox_root.display()
    )
}

/// Directories searched for project-owned startup files: `start` and its
/// ancestors, up to and including the first one holding a `.git` entry. When no
/// `.git` is found on the way up, only `start` itself is searched, so a bare
/// directory never adopts files from an unrelated parent.
fn project_search_dirs(start: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut found_git = false;
    for dir in start.ancestors() {
        dirs.push(dir.to_path_buf());
        if dir.join(".git").exists() {
            found_git = true;
            break;
        }
    }
    if !found_git {
        dirs.truncate(1);
    }
    dirs
}

/// The project directory whose `.claude/commands` supplies the session's
/// project startup text: the first searched directory holding the base
/// preamble or the orchestration router. `None` means the project has neither.
fn project_commands_root(start: &Path) -> Option<PathBuf> {
    project_search_dirs(start).into_iter().find(|dir| {
        dir.join(SHARED_DIR).join(BASE_FILENAME).is_file()
            || dir
                .join(COMMANDS_DIR)
                .join(ORCHESTRATION_ROUTER_FILENAME)
                .is_file()
    })
}

/// RSI-generic startup text for every provider and project.
pub fn load_generic(_project_dir: Option<&Path>) -> String {
    [
        agent_discovery_nudge(),
        THOUGHTS_COMMIT_POLICY,
        SEED_BACKEND_POLICY,
        DAEMON_MESSAGE_CONVENTION,
    ]
    .join("\n\n")
}

/// Project part of the startup text: the base preamble followed by the kind
/// variant, read from the session's own tree (see the module docs). `None` when
/// the project ships no preamble files.
pub fn load_project_preamble(project_dir: &Path, kind: SessionKind) -> Option<String> {
    let root = project_commands_root(project_dir)?;
    load_disk_from_root(&root, kind)
}

/// Load the startup text the launch/rotation paths inject into the system
/// prompt: the session's project preamble (if its tree has one) followed by the
/// RSI-generic part ([`load_generic`]). Always `Some(_)`: the generic part is
/// compiled in, so the agent-control frame is never lost, and rotation (which
/// calls this same loader) keeps it.
pub fn load(kind: SessionKind, project_dir: &Path) -> Option<String> {
    let generic = load_generic(Some(project_dir));
    Some(match load_project_preamble(project_dir, kind) {
        Some(preamble) => format!("{preamble}\n\n{generic}"),
        None => generic,
    })
}

/// Startup text parts for a fresh launch or relaunch: the session project's
/// router and preamble (read from `project_dir`, the session's sandbox root or
/// working dir) followed by the RSI-generic part. A project without
/// `.claude/commands` files contributes none of its own. Joined with a blank
/// line they are the head of a fresh launch's system prompt, which is the text
/// a `SessionStart` hook carries instead when the operator enables it (hub
/// #2919, [`crate::session_start_preamble`]).
pub fn startup_parts(kind: SessionKind, project_dir: &Path) -> Vec<String> {
    let mut parts = Vec::new();
    if let Some(router) = load_orchestration_router(project_dir) {
        parts.push(router);
    }
    if let Some(preamble) = load_project_preamble(project_dir, kind) {
        parts.push(preamble);
    }
    parts.push(load_generic(Some(project_dir)));
    parts
}

pub fn render_verified_node_preamble(parts: &mut [String]) -> bool {
    const START: &str = "<!-- manager-worker-verification:start -->";
    const END: &str = "<!-- manager-worker-verification:end -->";
    let mut changed = false;
    for part in parts {
        if let Some((before, rest)) = part.split_once(START)
            && let Some((_, after)) = rest.split_once(END)
        {
            *part = format!(
                "{before}Commit your changes and end your turn. The daemon verifies the commit and continues you with typed failures; fix your failures or report the job and failure class when blocked.\n{after}"
            );
            *part = part.replace(
                "Finish the assigned deliverable, verify it, commit scoped changes",
                "Finish the assigned deliverable, commit scoped changes",
            );
            changed = true;
        }
    }
    changed
}

/// The one read path for project-part startup text. Canonicalizes the project
/// root and the candidate file and reads only when the canonical file lies
/// inside the canonical root, so a symlink or `..` cannot pull another
/// project's text (or any readable file) into this project's prompts. A file
/// that escapes is treated like a missing one: a warning is logged and the
/// caller gets an error it already handles by omitting the part, never a launch
/// failure. A path that does not exist reports `NotFound`.
fn read_project_file(root: &Path, path: &Path) -> std::io::Result<String> {
    let canonical_root = root.canonicalize()?;
    let canonical_file = path.canonicalize()?;
    if !canonical_file.starts_with(&canonical_root) {
        tracing::warn!(
            path = %path.display(),
            root = %root.display(),
            "Project preamble file resolves outside the project tree; omitting it"
        );
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "project preamble file resolves outside the project tree",
        ));
    }
    std::fs::read_to_string(canonical_file)
}

/// Disk-backed project portion of [`load`]: composes the base preamble before a
/// readable kind variant in `root`. Missing or unreadable variants fall back to
/// the base; a readable variant still degrades gracefully if the base becomes
/// unreadable. `None` only when every applicable file read fails.
fn load_disk_from_root(root: &Path, kind: SessionKind) -> Option<String> {
    let base_path = root.join(SHARED_DIR).join(BASE_FILENAME);
    let base = match read_project_file(root, &base_path) {
        Ok(content) => Some(content),
        Err(e) => {
            tracing::warn!(
                path = %base_path.display(),
                error = %e,
                "Base preamble read failed; continuing with any readable kind variant"
            );
            None
        }
    };

    let variant = variant_filename(kind).and_then(|filename| {
        let path = root.join(SHARED_DIR).join(filename);
        match read_project_file(root, &path) {
            Ok(content) => Some(content),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                tracing::debug!(
                    path = %path.display(),
                    kind = ?kind,
                    "Variant preamble missing; falling back to base"
                );
                None
            }
            Err(e) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %e,
                    "Variant preamble read error; falling back to base"
                );
                None
            }
        }
    });

    match (base, variant) {
        (Some(base), Some(variant)) => Some(format!("{base}\n\n{variant}")),
        (Some(base), None) => Some(base),
        (None, Some(variant)) => Some(variant),
        (None, None) => None,
    }
}

/// Load the project's orchestration router skill body, the "mouth of the
/// pipeline" frame placed first in a leaf-kind session's system prompt.
///
/// Read from `<project>/.claude/commands/orchestration_router.md` in the
/// session's own tree. Returns `None` when the project has no router (there is
/// no fallback to the rsi repo's router) or the read fails; launch is never
/// aborted by router-loading failure.
///
/// Container kinds (Group/Epic) are gated out before this loader runs and
/// therefore never receive the router.
pub fn load_orchestration_router(project_dir: &Path) -> Option<String> {
    let root = project_commands_root(project_dir)?;
    let path = root.join(COMMANDS_DIR).join(ORCHESTRATION_ROUTER_FILENAME);
    match read_project_file(&root, &path) {
        Ok(content) => Some(content),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            tracing::debug!(
                path = %path.display(),
                "Orchestration router skill missing; router disabled for this launch"
            );
            None
        }
        Err(e) => {
            tracing::warn!(
                path = %path.display(),
                error = %e,
                "Orchestration router read error; router disabled for this launch"
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The rsi repository checkout this crate is built from: a session whose
    /// tree is this directory is a session "in the rsi repo".
    fn repo_root() -> PathBuf {
        Path::new(rsi_common::manifest_dir!())
            .join("../..")
            .canonicalize()
            .expect("repo root")
    }

    #[test]
    fn disk_loader_composes_base_before_variant_and_preserves_variant_only_fallback() {
        let root = tempfile::tempdir().expect("temporary harness root");
        let shared = root.path().join(SHARED_DIR);
        std::fs::create_dir_all(&shared).expect("create shared command directory");
        let base = shared.join(BASE_FILENAME);
        let variant = shared.join("worker_preamble_bug.md");
        std::fs::write(&base, "BASE CONTRACT").expect("write base preamble");
        std::fs::write(&variant, "BUG VARIANT").expect("write bug preamble");

        assert_eq!(
            load_disk_from_root(root.path(), SessionKind::Bug).as_deref(),
            Some("BASE CONTRACT\n\nBUG VARIANT")
        );

        std::fs::remove_file(&base).expect("remove base after root establishment");
        assert_eq!(
            load_disk_from_root(root.path(), SessionKind::Bug).as_deref(),
            Some("BUG VARIANT"),
            "a readable variant remains a graceful fallback after a base read failure"
        );
    }

    #[cfg(unix)]
    #[test]
    fn project_reads_omit_symlink_escapes_and_follow_inside_links() {
        let outside = tempfile::tempdir().expect("outside tree");
        std::fs::write(outside.path().join("other_base.md"), "OTHER PROJECT BASE").expect("other");
        std::fs::write(outside.path().join("other_router.md"), "OTHER ROUTER").expect("other");

        let project = tempfile::tempdir().expect("project");
        let commands = project.path().join(COMMANDS_DIR);
        let shared = commands.join("_shared");
        std::fs::create_dir_all(&shared).expect("shared dir");
        std::fs::write(project.path().join("real_variant.md"), "INSIDE VARIANT").expect("real");
        std::os::unix::fs::symlink(
            outside.path().join("other_base.md"),
            shared.join(BASE_FILENAME),
        )
        .expect("escaping base link");
        std::os::unix::fs::symlink(
            outside.path().join("other_router.md"),
            commands.join(ORCHESTRATION_ROUTER_FILENAME),
        )
        .expect("escaping router link");
        std::os::unix::fs::symlink(
            project.path().join("real_variant.md"),
            shared.join("worker_preamble_bug.md"),
        )
        .expect("inside variant link");

        // Escaping base is omitted; the in-tree symlinked variant is followed.
        assert_eq!(
            load_disk_from_root(project.path(), SessionKind::Bug).as_deref(),
            Some("INSIDE VARIANT")
        );
        // Escaping router is omitted.
        assert_eq!(load_orchestration_router(project.path()), None);
    }

    #[test]
    fn project_reads_omit_dotdot_paths_that_leave_the_root() {
        let parent = tempfile::tempdir().expect("parent");
        std::fs::write(parent.path().join("secret.md"), "SECRET").expect("secret");
        let root = parent.path().join("project");
        std::fs::create_dir_all(&root).expect("root");
        std::fs::write(root.join("inside.md"), "INSIDE").expect("inside");

        let escaping = root.join("sub/../../secret.md");
        std::fs::create_dir_all(root.join("sub")).expect("sub");
        let err = read_project_file(&root, &escaping).expect_err("`..` escape must not read");
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
        // A `..` that stays inside the root is fine.
        assert_eq!(
            read_project_file(&root, &root.join("sub/../inside.md"))
                .as_deref()
                .ok(),
            Some("INSIDE")
        );
        let missing = read_project_file(&root, &root.join("nope.md")).expect_err("missing");
        assert_eq!(missing.kind(), std::io::ErrorKind::NotFound);
    }

    /// A directory tree that is not the rsi repo: a bare project with a
    /// `.git` marker and, optionally, nothing else.
    fn bare_project() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("temp project");
        std::fs::create_dir(dir.path().join(".git")).expect("git marker");
        dir
    }

    /// Path-like tokens (`dir/file.ext` or `dir/`) in `text` that name rsi-repo
    /// files, for checking a composed prompt against a tree.
    fn repo_path_references(text: &str) -> Vec<String> {
        let mut out = Vec::new();
        for token in text.split(|c: char| {
            c.is_whitespace() || matches!(c, '`' | '(' | ')' | ',' | ';' | '"' | '\'' | '<' | '>')
        }) {
            let token = token.trim_end_matches(['.', ':']);
            if [
                "AGENTS.md",
                "docs/",
                ".agents/",
                ".claude/",
                "thoughts/",
                "scripts/",
                "crates/",
            ]
            .iter()
            .any(|needle| token.contains(needle))
            {
                out.push(token.to_string());
            }
        }
        out
    }

    #[test]
    fn project_without_claude_dir_gets_no_reference_to_missing_paths() {
        let project = bare_project();
        for kind in [
            SessionKind::Standard,
            SessionKind::Task,
            SessionKind::Bug,
            SessionKind::Feature,
            SessionKind::Research,
        ] {
            let text = load(kind, project.path()).expect("generic part always loads");
            assert!(text.contains(agent_discovery_nudge()));
            assert!(text.contains(SEED_BACKEND_POLICY));
            assert!(text.contains(DAEMON_MESSAGE_CONVENTION));
            assert_eq!(text, load_generic(Some(project.path())));
            for reference in repo_path_references(&text) {
                assert!(
                    project.path().join(&reference).exists(),
                    "{kind:?} startup text names `{reference}`, which the project tree lacks"
                );
            }
            assert_eq!(load_project_preamble(project.path(), kind), None);
        }
        assert_eq!(load_orchestration_router(project.path()), None);
        assert!(load_generic(Some(project.path())).contains(THOUGHTS_COMMIT_POLICY));
    }

    #[test]
    fn generic_policy_states_the_non_issue_handoff_fallback_for_a_bare_project() {
        let project = bare_project();
        let text = load_generic(Some(project.path()));
        assert!(
            text.contains("no applicable Issue"),
            "bare project startup text lacks the non-Issue fallback"
        );
        assert!(
            text.contains("consumer's handoff channel"),
            "bare project startup text lacks the consumer-channel fallback"
        );
        assert!(
            text.contains("preserve its path and commit it"),
            "committed-artifact requirement must survive the fallback"
        );
    }

    #[test]
    fn project_files_are_read_from_the_session_tree_not_the_daemon_checkout() {
        let project = bare_project();
        let commands = project.path().join(COMMANDS_DIR);
        std::fs::create_dir_all(commands.join("_shared")).expect("commands dir");
        std::fs::write(commands.join("_shared/worker_preamble.md"), "PROJECT BASE").expect("base");
        std::fs::write(
            commands.join("_shared/worker_preamble_bug.md"),
            "PROJECT BUG",
        )
        .expect("variant");
        std::fs::write(commands.join("orchestration_router.md"), "PROJECT ROUTER").expect("router");
        std::fs::create_dir(project.path().join("thoughts")).expect("thoughts dir");

        let bug = load(SessionKind::Bug, project.path()).expect("loads");
        assert!(bug.starts_with("PROJECT BASE\n\nPROJECT BUG\n\n"));
        assert_eq!(
            bug,
            format!(
                "PROJECT BASE\n\nPROJECT BUG\n\n{}",
                load_generic(Some(project.path()))
            )
        );
        assert!(bug.contains(THOUGHTS_COMMIT_POLICY));
        assert!(!bug.contains("# RPI Worker Preamble"));
        assert_eq!(
            load(SessionKind::Task, project.path()).map(|t| t.starts_with("PROJECT BASE\n\n")),
            Some(true)
        );
        assert_eq!(
            load_orchestration_router(project.path()).as_deref(),
            Some("PROJECT ROUTER")
        );
        assert_eq!(
            startup_parts(SessionKind::Bug, project.path()),
            vec![
                "PROJECT ROUTER".to_string(),
                "PROJECT BASE\n\nPROJECT BUG".to_string(),
                load_generic(Some(project.path()))
            ]
        );
        assert_eq!(
            startup_parts(SessionKind::Bug, project.path()).join("\n\n"),
            format!("PROJECT ROUTER\n\n{bug}")
        );

        // A session started in a subdirectory of the repo resolves the same files.
        let sub = project.path().join("crates/inner");
        std::fs::create_dir_all(&sub).expect("subdir");
        assert_eq!(load(SessionKind::Bug, &sub), Some(bug));
        assert_eq!(
            load_orchestration_router(&sub).as_deref(),
            Some("PROJECT ROUTER")
        );
    }

    #[test]
    fn project_search_never_climbs_past_the_repository() {
        // Parent has the files but is not the session's repository.
        let parent = tempfile::tempdir().expect("parent");
        let commands = parent.path().join(COMMANDS_DIR);
        std::fs::create_dir_all(commands.join("_shared")).expect("commands dir");
        std::fs::write(commands.join("_shared/worker_preamble.md"), "PARENT BASE").expect("base");
        std::fs::write(commands.join("orchestration_router.md"), "PARENT ROUTER").expect("router");

        // Child repo (has .git) under the parent: the parent is out of bounds.
        let repo = parent.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).expect("repo");
        assert_eq!(load_project_preamble(&repo, SessionKind::Task), None);
        assert_eq!(load_orchestration_router(&repo), None);
    }

    #[test]
    fn rsi_repo_composition_is_the_legacy_router_base_variant_then_generic() {
        let project = bare_project();
        let root = project.path();
        let commands = root.join(".claude/commands");
        let shared = commands.join("_shared");
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::write(commands.join("orchestration_router.md"), "router").unwrap();
        std::fs::write(shared.join("worker_preamble.md"), "base").unwrap();
        for name in ["bug", "feature", "refactor", "research"] {
            std::fs::write(shared.join(format!("worker_preamble_{name}.md")), name).unwrap();
        }
        let legacy_embedded = format!(
            "{}\n\n{THOUGHTS_COMMIT_POLICY}\n\n{SEED_BACKEND_POLICY}\n\n{DAEMON_MESSAGE_CONVENTION}",
            agent_discovery_nudge()
        );
        assert_eq!(load_orchestration_router(root).as_deref(), Some("router"));
        for (kind, variant) in [
            (SessionKind::Standard, None),
            (SessionKind::Task, None),
            (SessionKind::Bug, Some("bug")),
            (SessionKind::Feature, Some("feature")),
            (SessionKind::Refactor, Some("refactor")),
            (SessionKind::Research, Some("research")),
        ] {
            let disk = match variant {
                Some(name) => format!("base\n\n{name}"),
                None => "base".to_string(),
            };
            assert_eq!(
                load(kind, root),
                Some(format!("{disk}\n\n{legacy_embedded}")),
                "rsi-repo composition changed for {kind:?}"
            );
        }
        // A sandbox-style subdirectory of the repo resolves the same text.
        assert_eq!(
            load(SessionKind::Bug, &root.join("crates/rsid")),
            load(SessionKind::Bug, root)
        );
    }

    #[test]
    fn loaded_preamble_carries_agent_discovery_nudge() {
        // The launch path (`session::launch`) pushes `load(kind)` into the
        // system-prompt parts for every launch-system-prompt provider, so the
        // nudge riding `load()` reaches Claude/Local/Antigravity/Harness/
        // CodexAppServer alike.
        for kind in [
            SessionKind::Standard,
            SessionKind::Task,
            SessionKind::Feature,
            SessionKind::Bug,
            SessionKind::Research,
        ] {
            let preamble =
                load(kind, &repo_root()).expect("load() always returns the embedded nudge");
            assert!(
                preamble.contains(agent_discovery_nudge()),
                "kind {kind:?} preamble must carry the agent-discovery nudge"
            );
            assert!(
                preamble.contains(SEED_BACKEND_POLICY),
                "kind {kind:?} preamble must carry the RSI backend policy"
            );
            assert!(
                preamble.contains(THOUGHTS_COMMIT_POLICY),
                "kind {kind:?} preamble must carry the thoughts artifact policy"
            );
            assert!(
                preamble.contains(DAEMON_MESSAGE_CONVENTION),
                "kind {kind:?} preamble must carry the daemon message convention"
            );
        }
    }

    #[test]
    fn variant_filename_covers_target_kinds() {
        assert_eq!(
            variant_filename(SessionKind::Bug),
            Some("worker_preamble_bug.md")
        );
        assert_eq!(
            variant_filename(SessionKind::Feature),
            Some("worker_preamble_feature.md")
        );
        assert_eq!(
            variant_filename(SessionKind::Refactor),
            Some("worker_preamble_refactor.md")
        );
        assert_eq!(
            variant_filename(SessionKind::Research),
            Some("worker_preamble_research.md")
        );
    }

    #[test]
    fn variant_filename_none_for_kinds_using_base() {
        for k in [
            SessionKind::Standard,
            SessionKind::TaskRabbit,
            SessionKind::Story,
            SessionKind::Task,
            SessionKind::Group,
            SessionKind::Epic,
        ] {
            assert!(
                variant_filename(k).is_none(),
                "kind {:?} should fall through to base",
                k
            );
        }
    }

    #[test]
    fn orchestration_router_constants_point_to_canonical_paths() {
        // Anchors the contract: router file lives one directory shallower
        // than the per-kind preambles. Bumping the path silently would
        // detach the loader from the on-disk skill.
        assert_eq!(COMMANDS_DIR, ".claude/commands");
        assert_eq!(ORCHESTRATION_ROUTER_FILENAME, "orchestration_router.md");
        // SHARED_DIR sits inside COMMANDS_DIR, never the other way around.
        assert!(SHARED_DIR.starts_with(COMMANDS_DIR));
    }
}
