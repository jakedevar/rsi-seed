use std::fs;
use std::io::{self, BufRead, BufReader, Read, Seek};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tokio::process::Command;
use uuid::Uuid;

use super::{CODEX_ROLLOUT_MAX_BYTES, CodexRolloutScope, codex_home_dir};
use crate::error::{DaemonError, Result};
use crate::worker_isolation::{self, FencePlan, claude_config};
use rsid_ops::launch_config::LaunchConfig;

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Home {
    Shared(PathBuf),
    Private,
}

struct SessionHome {
    state: PathBuf,
    id: Uuid,
}

impl SessionHome {
    fn at(state: &Path, id: Uuid) -> io::Result<Self> {
        Ok(Self {
            state: state.canonicalize()?,
            id,
        })
    }

    fn turns(&self) -> PathBuf {
        self.state.join("turns")
    }

    fn home(&self) -> PathBuf {
        self.turns().join(format!("codex-{}", self.id))
    }

    fn record(&self) -> PathBuf {
        self.turns().join(format!("codex-{}.json", self.id))
    }

    fn read(&self) -> Result<Option<Home>> {
        let dir = match self.turns().symlink_metadata() {
            Ok(dir) => dir,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(history_io(error)),
        };
        if !dir.is_dir() {
            return Err(history_error("invalid launch record directory"));
        }
        let record = self.record();
        match record.symlink_metadata() {
            Ok(meta) if meta.is_file() => {}
            Ok(_) => return Err(history_error("invalid Codex launch record")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(history_io(error)),
        }
        match fs::File::open(record) {
            Ok(file) => {
                let home = serde_json::from_reader(file.take(65536)).map_err(|error| {
                    if error.is_io() {
                        history_io(error)
                    } else {
                        history_error(error)
                    }
                })?;
                if matches!(&home, Home::Shared(path) if !path.is_absolute()) {
                    return Err(history_error("invalid recorded Codex home"));
                }
                Ok(Some(home))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(history_io(error)),
        }
    }

    fn scope(&self, home: &Home) -> CodexRolloutScope {
        match home {
            Home::Private => CodexRolloutScope::retained(self.home()),
            Home::Shared(path) => CodexRolloutScope::shared(path.clone()),
        }
    }

    fn create_store(&self) -> Result<()> {
        rsid_core::private_state::create_private_dir_all(&self.turns()).map_err(history_io)?;
        claude_config::fs::open_chain(
            &self.state,
            &["turns"],
            self.home().file_name().and_then(|name| name.to_str()),
        )
        .and_then(|dir| dir.ensure_dir("sessions"))
        .map(drop)
        .map_err(history_io)
    }
}

impl SessionHome {
    fn persist(&self, home: &Home) -> Result<()> {
        let turns = self.turns();
        rsid_core::private_state::create_private_dir_all(&turns)?;
        if !turns.symlink_metadata()?.is_dir() {
            return Err(history_error("invalid launch record directory"));
        }
        let mut pending = tempfile::NamedTempFile::new_in(&turns)?;
        serde_json::to_writer(&mut pending, home)?;
        pending.as_file().sync_all()?;
        pending
            .persist(self.record())
            .map_err(|error| error.error)?;
        Ok(())
    }
}

fn history_error(error: impl std::fmt::Display) -> DaemonError {
    DaemonError::CodexResumeToolHistory(error.to_string())
}

fn history_io(error: impl std::fmt::Display) -> DaemonError {
    DaemonError::CodexResumeHistoryIo(error.to_string())
}

// #9030: the recorded home wins while it holds the thread; else this session's other homes are searched.
fn holding_scope(
    recorded: Option<CodexRolloutScope>,
    root: Option<&Path>,
    thread: &str,
    current: CodexRolloutScope,
    shared: Option<PathBuf>,
    private: Option<CodexRolloutScope>,
) -> Result<CodexRolloutScope> {
    let scratch =
        root.map(|root| CodexRolloutScope::fenced(worker_isolation::fenced_codex_home(root)));
    // #9030: a session last launched on its private store never reads a host home again.
    let sealed = recorded.is_some() && recorded == private;
    for scope in [
        recorded.clone(),
        scratch,
        Some(current.clone()).filter(|scope| !sealed || scope.fenced_home().is_some()),
        shared.filter(|_| !sealed).map(CodexRolloutScope::shared),
        private,
    ]
    .into_iter()
    .flatten()
    {
        if scope.find_checked(thread).map_err(history_io)?.is_some() {
            return Ok(scope);
        }
    }
    Ok(recorded.unwrap_or(current))
}

// #9030: a host home holds every session's threads, so a fenced session takes only a rollout naming its own sandbox.
fn prove_ownership(source: &CodexRolloutScope, thread: &str, sandbox: &Path) -> Result<()> {
    let path = source
        .find_checked(thread)
        .map_err(history_io)?
        .ok_or_else(|| history_error("persisted transcript unavailable"))?;
    let input = source.open(&path).map_err(history_io)?;
    let mut first = String::new();
    BufReader::new(input.take(CODEX_ROLLOUT_MAX_BYTES))
        .read_line(&mut first)
        .map_err(history_io)?;
    let meta: serde_json::Value = serde_json::from_str(&first).unwrap_or_default();
    let canonical = sandbox.canonicalize().map_err(history_io)?;
    let inside = meta["payload"]["cwd"]
        .as_str()
        .map(Path::new)
        .is_some_and(|cwd| {
            !cwd.components()
                .any(|part| part == std::path::Component::ParentDir)
                && (cwd.starts_with(sandbox) || cwd.starts_with(&canonical))
        });
    if meta["type"] == "session_meta" && meta["payload"]["id"] == thread && inside {
        return Ok(());
    }
    Err(history_error(
        "shared Codex rollout is not proven to belong to this session",
    ))
}

// #9030: the sandbox sessions directory is about to be linked away, so its rollouts move into the durable store first.
fn retain_sandbox_rollouts(root: &Path, session: &SessionHome) -> Result<()> {
    let sandbox = CodexRolloutScope::fenced(worker_isolation::fenced_codex_home(root));
    let rollouts = sandbox.rollout_files().map_err(history_io)?;
    if rollouts.is_empty() {
        return Ok(());
    }
    session.create_store()?;
    let store = session.scope(&Home::Private);
    for path in rollouts {
        match import_rollout(&sandbox, &path, &store, None) {
            Ok(()) | Err(DaemonError::CodexResumeToolHistory(_)) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

// #9053: seal Private once a fresh fenced launch establishes its thread so holding_scope stops probing host ~/.codex.
pub fn seal_private_home(state: &Path, id: Uuid) -> Result<()> {
    let session = SessionHome::at(state, id).map_err(history_io)?;
    if session.read()? == Some(Home::Private) {
        return Ok(());
    }
    session.create_store()?;
    session.persist(&Home::Private).map_err(history_io)
}

// #9053: remove the private Codex rollout store and its launch record when a session is permanently purged.
pub fn purge_session_home(state: &Path, id: Uuid) -> io::Result<()> {
    let session = match SessionHome::at(state, id) {
        Ok(session) => session,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    match session.turns().symlink_metadata() {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    }
    let record = session.record();
    match record.symlink_metadata() {
        Ok(meta) if !meta.is_dir() => match fs::remove_file(&record) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        },
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let home = session.home();
    match home.symlink_metadata() {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => match fs::remove_file(&home)
        {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        },
        Ok(_) => match fs::remove_dir_all(&home) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    Ok(())
}

// #9030: records where a thread lives before a fresh thread supersedes it, so a failed launch can find it again.
pub fn retain_resume_home(
    state: &Path,
    id: Uuid,
    scope: &CodexRolloutScope,
    thread: &str,
) -> Result<()> {
    let session = SessionHome::at(state, id).map_err(history_io)?;
    if session.read()?.is_some()
        || scope.fenced_home().is_some()
        || scope.find_checked(thread).map_err(history_io)?.is_none()
    {
        return Ok(());
    }
    let home = scope
        .shared_home
        .clone()
        .or_else(codex_home_dir)
        .ok_or_else(|| history_error("Codex home is unresolved"))?;
    session.persist(&Home::Shared(home))
}

pub fn resume_scope(
    state: &Path,
    id: Uuid,
    root: Option<&Path>,
    thread: &str,
    current: CodexRolloutScope,
) -> Result<CodexRolloutScope> {
    let (recorded, private) = match SessionHome::at(state, id) {
        Ok(session) => (
            session.read()?.map(|home| session.scope(&home)),
            Some(session.scope(&Home::Private)),
        ),
        Err(error) if error.kind() == io::ErrorKind::NotFound => (None, None),
        Err(error) => return Err(history_io(error)),
    };
    holding_scope(recorded, root, thread, current, codex_home_dir(), private)
}

pub(super) fn command_home(cmd: &Command) -> Result<PathBuf> {
    let declared = cmd
        .as_std()
        .get_envs()
        .find(|(key, _)| *key == "CODEX_HOME");
    let home = match declared {
        Some((_, value)) => {
            rsid_ops::codex_home::codex_home_dir_with_env(value.map(ToOwned::to_owned))
        }
        None => codex_home_dir(),
    }
    .ok_or_else(|| history_error("Codex home is unresolved"))?;
    if home.is_absolute() {
        return Ok(home);
    }
    let cwd = cmd
        .as_std()
        .get_current_dir()
        .map(Path::to_path_buf)
        .map_or_else(std::env::current_dir, Ok)?;
    Ok(std::path::absolute(cwd.join(home))?)
}

fn import_thread(source: &CodexRolloutScope, dest: &CodexRolloutScope, thread: &str) -> Result<()> {
    let path = source
        .find_checked(thread)
        .map_err(history_io)?
        .ok_or_else(|| history_error("persisted transcript unavailable"))?;
    // #9053: search destination sessions/ so a worker-chosen relative path cannot bypass divergence checks or duplicate a thread.
    let existing = dest.find_checked(thread).map_err(history_io)?;
    import_rollout(source, &path, dest, existing.as_deref())
}

fn validate_normal_relative(relative: &Path) -> Result<()> {
    if relative.as_os_str().is_empty()
        || relative
            .components()
            .any(|part| !matches!(part, std::path::Component::Normal(_)))
    {
        return Err(history_error("invalid rollout path"));
    }
    Ok(())
}

fn import_rollout(
    source: &CodexRolloutScope,
    path: &Path,
    dest: &CodexRolloutScope,
    existing: Option<&Path>,
) -> Result<()> {
    let source_sessions = source
        .sessions_dir()
        .ok_or_else(|| history_error("Codex sessions directory unresolved"))?;
    let relative = path.strip_prefix(&source_sessions).map_err(history_error)?;
    validate_normal_relative(relative)?;
    let dest_sessions = dest
        .sessions_dir()
        .ok_or_else(|| history_error("destination Codex sessions directory unresolved"))?;
    let target_relative = match existing {
        Some(held) => {
            let held_rel = held.strip_prefix(&dest_sessions).map_err(history_error)?;
            validate_normal_relative(held_rel)?;
            held_rel.to_path_buf()
        }
        None => relative.to_path_buf(),
    };
    let rel_parent = target_relative.parent().unwrap_or_else(|| Path::new(""));
    let file_name = target_relative
        .file_name()
        .ok_or_else(|| history_error("invalid rollout path"))?;
    let (parent, output) = if let Some(home) = dest.fenced_home() {
        let output = dest_sessions.join(&target_relative);
        let parent = output
            .parent()
            .ok_or_else(|| history_error("persisted transcript has no parent"))?
            .to_path_buf();
        let mut dir =
            claude_config::fs::open_chain(home, &["sessions"], None).map_err(history_io)?;
        for part in rel_parent.components() {
            let std::path::Component::Normal(part) = part else {
                return Err(history_error("invalid rollout path"));
            };
            let name = part
                .to_str()
                .ok_or_else(|| history_error("non-UTF-8 rollout path"))?;
            dir = dir.ensure_dir(name).map_err(history_io)?;
        }
        if parent.canonicalize().map_err(history_io)? != parent {
            return Err(history_error("invalid private rollout directory"));
        }
        (parent, output)
    } else {
        // #9053: Home::Shared may sit under a symlinked HOME or ~/.codex while subdirs below sessions/ must stay plain directories.
        rsid_core::private_state::create_private_dir_all(&dest_sessions).map_err(history_io)?;
        let canonical_sessions = dest_sessions.canonicalize().map_err(history_io)?;
        let mut cursor = canonical_sessions.clone();
        for part in rel_parent.components() {
            let std::path::Component::Normal(part) = part else {
                return Err(history_error("invalid rollout path"));
            };
            cursor.push(part);
            match cursor.symlink_metadata() {
                Ok(meta) if meta.is_dir() => {}
                Ok(_) => return Err(history_error("invalid shared rollout directory")),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    rsid_core::private_state::create_private_dir_all(&cursor)
                        .map_err(history_io)?;
                }
                Err(error) => return Err(history_io(error)),
            }
        }
        let expected_parent = canonical_sessions.join(rel_parent);
        if cursor.canonicalize().map_err(history_io)? != expected_parent {
            return Err(history_error("invalid shared rollout directory"));
        }
        let output = cursor.join(file_name);
        (cursor, output)
    };
    let input = source.open(path).map_err(history_io)?;
    let meta = input.metadata().map_err(history_io)?;
    if !meta.is_file() || meta.len() > CODEX_ROLLOUT_MAX_BYTES {
        return Err(history_error("persisted transcript is not a bounded file"));
    }
    let mut pending = tempfile::NamedTempFile::new_in(&parent).map_err(history_io)?;
    let size =
        io::copy(&mut input.take(CODEX_ROLLOUT_MAX_BYTES + 1), &mut pending).map_err(history_io)?;
    if size > CODEX_ROLLOUT_MAX_BYTES {
        return Err(history_error("persisted transcript is over its size bound"));
    }
    pending.as_file().sync_all().map_err(history_io)?;
    match output.symlink_metadata() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            pending
                .persist_noclobber(output)
                .map_err(|error| history_io(error.error))?;
        }
        Ok(meta) if meta.is_file() && meta.len() <= size => {
            let held = dest.open(&output).map_err(history_io)?;
            pending.as_file_mut().rewind().map_err(history_io)?;
            if !is_prefix(held, pending.as_file_mut()).map_err(history_io)? {
                return Err(history_error("Codex rollout copies have diverged"));
            }
            if meta.len() < size {
                pending
                    .persist(output)
                    .map_err(|error| history_io(error.error))?;
            }
        }
        Err(error) => return Err(history_io(error)),
        _ => {
            return Err(history_error(
                "destination Codex rollout is not a prefix of the source",
            ));
        }
    }
    Ok(())
}

fn is_prefix(held: fs::File, incoming: &mut fs::File) -> io::Result<bool> {
    let mut held = BufReader::new(held);
    let mut compare = [0; 8192];
    loop {
        let bytes = held.fill_buf()?;
        let len = bytes.len().min(compare.len());
        if len == 0 {
            return Ok(true);
        }
        match incoming.read_exact(&mut compare[..len]) {
            Ok(()) if bytes[..len] == compare[..len] => held.consume(len),
            Ok(()) => return Ok(false),
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(false),
            Err(error) => return Err(error),
        }
    }
}

pub(crate) fn prepare_rollout_home(
    config: &LaunchConfig,
    state: Option<&Path>,
    unfenced_home: Result<PathBuf>,
    cmd: &mut Command,
    fence: &mut FencePlan,
    validate: impl Fn(&CodexRolloutScope, &str) -> Result<()>,
) -> Result<CodexRolloutScope> {
    let launch_scope = fence.codex_rollout_scope();
    let state = state.or_else(|| config.rsi_socket.as_deref().and_then(Path::parent));
    let scratch = config.execution_scratch.as_ref();
    let thread = config.resume_session_id.as_deref();
    let (Some(state), Some(id), false) = (
        state,
        config.rsi_session_id,
        scratch.is_some_and(|scratch| scratch.manager_project_dir().is_some()),
    ) else {
        if let Some(thread) = thread {
            validate(&launch_scope, thread)?;
        }
        return Ok(launch_scope);
    };
    let session = SessionHome::at(state, id).map_err(history_io)?;
    let previous = session.read()?;
    if let Some(scratch) = scratch {
        retain_sandbox_rollouts(scratch.root(), &session)?;
    }
    let source = if let Some(thread) = thread {
        let current = if launch_scope.fenced_home().is_some() {
            launch_scope.clone()
        } else {
            CodexRolloutScope::shared(unfenced_home.as_ref().map_err(history_io)?.clone())
        };
        Some(holding_scope(
            previous.as_ref().map(|home| session.scope(home)),
            scratch.map(|scratch| scratch.root()),
            thread,
            current,
            unfenced_home.as_ref().ok().cloned(),
            Some(session.scope(&Home::Private)),
        )?)
    } else {
        None
    };
    let home = if launch_scope.fenced_home().is_some() {
        // #9030: only rollouts live outside scratch; the existing login and config seeding stay in the sandbox.
        session.create_store()?;
        Home::Private
    } else {
        let path = source
            .as_ref()
            .and_then(|scope| scope.shared_home.clone())
            .map_or(unfenced_home, Ok)?;
        Home::Shared(path)
    };
    let scope = session.scope(&home);
    if let (Some(source), Some(thread)) = (source, thread) {
        if source != scope {
            if home == Home::Private && source.fenced_home().is_none() {
                let root = scratch
                    .map(|scratch| scratch.root())
                    .ok_or_else(|| history_error("no sandbox to prove transcript ownership"))?;
                prove_ownership(&source, thread, root)?;
            }
            validate(&source, thread)?;
            import_thread(&source, &scope, thread)?;
        }
        validate(&scope, thread)?;
    }
    // #9030: a fresh thread has nothing to import, so a shared record stays until a resume has moved the old one.
    let keeps_shared_record =
        thread.is_none() && home == Home::Private && matches!(previous, Some(Home::Shared(_)));
    // #9030: published before the original sessions directory moves, so an interrupted launch still finds its copy.
    if previous.as_ref() != Some(&home) && !keeps_shared_record {
        session.persist(&home).map_err(history_io)?;
    }
    match &home {
        Home::Shared(path) => {
            cmd.env("CODEX_HOME", path);
        }
        Home::Private => {
            let work_home = launch_scope
                .fenced_home()
                .ok_or_else(|| history_error("no scratch Codex home"))?;
            let temp = work_home
                .parent()
                .ok_or_else(|| history_error("no execution scratch"))?;
            claude_config::fs::open_chain(temp, &[worker_isolation::codex_home::DIR_NAME], None)
                .and_then(|dir| dir.link_codex_sessions(&session.home().join("sessions")))
                .map_err(history_io)?;
            fence.grant_codex_history(session.home());
        }
    }
    Ok(scope)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_uses_the_recorded_home_even_when_scratch_has_the_thread() {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path().canonicalize().unwrap();
        let id = Uuid::new_v4();
        let home = state.join("launch-home");
        let sandbox = state.join("sandbox");
        let name = "rollout-thread.jsonl";
        let recorded = home.join("sessions").join(name);
        let scratch = worker_isolation::fenced_codex_home(&sandbox)
            .join("sessions")
            .join(name);
        for path in [&recorded, &scratch] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, b"{}\n").unwrap();
        }
        SessionHome::at(&state, id)
            .unwrap()
            .persist(&Home::Shared(home))
            .unwrap();

        let current = CodexRolloutScope::for_enforced_root(&sandbox, true);
        let scope = resume_scope(&state, id, Some(&sandbox), "thread", current).unwrap();
        assert_eq!(scope.find("thread"), Some(recorded));
    }

    #[test]
    fn an_unrecorded_thread_is_read_from_the_home_that_holds_it() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let sandbox = root.join("sandbox");
        let shared = root.join("launch-home");
        let rollout = shared.join("sessions").join("rollout-thread.jsonl");
        fs::create_dir_all(rollout.parent().unwrap()).unwrap();
        fs::write(&rollout, b"{}\n").unwrap();
        let current = CodexRolloutScope::for_enforced_root(&sandbox, true);
        let pick = |thread| {
            holding_scope(
                None,
                Some(&sandbox),
                thread,
                current.clone(),
                Some(shared.clone()),
                None,
            )
            .unwrap()
        };

        assert_eq!(pick("thread").find("thread"), Some(rollout));
        assert_eq!(pick("absent"), current);
    }

    #[cfg(unix)]
    #[test]
    fn an_unreadable_rollout_is_retryable_and_a_malformed_one_is_not() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let scope = CodexRolloutScope::shared(temp.path().canonicalize().unwrap());
        let sessions = scope.sessions_dir().unwrap();
        fs::create_dir_all(&sessions).unwrap();
        let path = sessions.join("rollout-thread.jsonl");
        fs::write(&path, b"{}\n").unwrap();
        let check = || super::super::validate_codex_resume_tool_history_in(&scope, "thread");
        let mode = |target: &Path, bits| {
            fs::set_permissions(target, fs::Permissions::from_mode(bits)).unwrap()
        };

        mode(&path, 0o000);
        assert!(matches!(
            check().unwrap_err(),
            DaemonError::CodexResumeToolHistory(_)
        ));
        mode(&path, 0o600);
        check().unwrap();
        mode(&sessions, 0o000);
        assert!(matches!(
            check().unwrap_err(),
            DaemonError::CodexResumeHistoryIo(_)
        ));
        mode(&sessions, 0o700);
        fs::write(&path, b"not json\n").unwrap();
        assert!(matches!(
            check().unwrap_err(),
            DaemonError::CodexResumeToolHistory(_)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn seal_private_home_stops_probing_shared_after_fresh_fenced_launch() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let state = root.join("state");
        let sandbox = root.join("sandbox");
        let shared = root.join("shared");
        for path in [&state, &sandbox, &shared] {
            fs::create_dir_all(path).unwrap();
        }
        let id = Uuid::new_v4();
        let session = SessionHome::at(&state, id).unwrap();
        session.persist(&Home::Shared(shared.clone())).unwrap();
        session.create_store().unwrap();

        let fresh = "fresh-private-thread";
        let shared_rollout = shared
            .join("sessions")
            .join(format!("rollout-{fresh}.jsonl"));
        fs::create_dir_all(shared_rollout.parent().unwrap()).unwrap();
        fs::write(&shared_rollout, b"{\"from\":\"shared\"}\n").unwrap();
        let private_rollout = session
            .home()
            .join("sessions")
            .join(format!("rollout-{fresh}.jsonl"));
        fs::write(&private_rollout, b"{\"from\":\"private\"}\n").unwrap();

        seal_private_home(&state, id).unwrap();
        assert_eq!(session.read().unwrap(), Some(Home::Private));

        let current = CodexRolloutScope::for_enforced_root(&sandbox, true);
        let picked = resume_scope(&state, id, Some(&sandbox), fresh, current.clone()).unwrap();
        assert_eq!(picked.find(fresh), Some(private_rollout));

        let foreign = "foreign-shared-only";
        fs::write(
            shared
                .join("sessions")
                .join(format!("rollout-{foreign}.jsonl")),
            b"{}\n",
        )
        .unwrap();
        let sealed = resume_scope(&state, id, Some(&sandbox), foreign, current).unwrap();
        assert_eq!(sealed.find(foreign), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn export_to_symlinked_shared_home_succeeds_and_rejects_nested_symlinks() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let real_home = root.join("real-home");
        let real_codex = real_home.join(".codex");
        let link_home = root.join("link-home");
        let link_codex = root.join("link-codex");
        let source_home = root.join("state/turns/codex-source");
        fs::create_dir_all(&real_codex).unwrap();
        fs::create_dir_all(source_home.join("sessions/2026/12/13")).unwrap();
        symlink(&real_home, &link_home).unwrap();
        symlink(&real_codex, &link_codex).unwrap();

        let source = CodexRolloutScope::retained(source_home.clone());
        let rollout = source_home.join("sessions/2026/12/13/rollout-symlinked.jsonl");
        fs::write(&rollout, b"{\"type\":\"session_meta\"}\n").unwrap();

        let dest_via_home = CodexRolloutScope::shared(link_home.join(".codex"));
        import_thread(&source, &dest_via_home, "symlinked").unwrap();
        assert_eq!(
            fs::read(real_codex.join("sessions/2026/12/13/rollout-symlinked.jsonl")).unwrap(),
            b"{\"type\":\"session_meta\"}\n"
        );

        fs::write(&rollout, b"{\"type\":\"session_meta\"}\n{}\n").unwrap();
        let dest_via_codex = CodexRolloutScope::shared(link_codex);
        import_thread(&source, &dest_via_codex, "symlinked").unwrap();
        assert_eq!(
            fs::read(real_codex.join("sessions/2026/12/13/rollout-symlinked.jsonl")).unwrap(),
            b"{\"type\":\"session_meta\"}\n{}\n"
        );

        let outside = root.join("outside");
        fs::create_dir_all(&outside).unwrap();
        symlink(&outside, real_codex.join("sessions/2027")).unwrap();
        fs::create_dir_all(source_home.join("sessions/2027")).unwrap();
        fs::write(
            source_home.join("sessions/2027/rollout-escaped.jsonl"),
            b"{}\n",
        )
        .unwrap();
        let error = import_thread(&source, &dest_via_home, "escaped").unwrap_err();
        assert!(matches!(error, DaemonError::CodexResumeToolHistory(_)));
        assert!(!outside.join("rollout-escaped.jsonl").exists());
    }

    #[cfg(unix)]
    #[test]
    fn import_to_symlinked_shared_home_allows_symlinked_root_and_rejects_nested_symlinks() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let real_home = root.join("real-home");
        let real_codex = real_home.join(".codex");
        let link_home = root.join("link-home");
        let source_home = root.join("source-shared");
        fs::create_dir_all(&real_codex).unwrap();
        fs::create_dir_all(source_home.join("sessions/2026/12/13")).unwrap();
        symlink(&real_home, &link_home).unwrap();

        let source = CodexRolloutScope::shared(source_home.clone());
        fs::write(
            source_home.join("sessions/2026/12/13/rollout-shared-link.jsonl"),
            b"{\"type\":\"session_meta\"}\n",
        )
        .unwrap();
        let dest_via_home = CodexRolloutScope::shared(link_home.join(".codex"));
        import_thread(&source, &dest_via_home, "shared-link").unwrap();
        assert_eq!(
            fs::read(real_codex.join("sessions/2026/12/13/rollout-shared-link.jsonl")).unwrap(),
            b"{\"type\":\"session_meta\"}\n"
        );

        let outside = root.join("outside");
        fs::create_dir_all(&outside).unwrap();
        symlink(&outside, real_codex.join("sessions/2027")).unwrap();
        fs::create_dir_all(source_home.join("sessions/2027")).unwrap();
        fs::write(
            source_home.join("sessions/2027/rollout-escaped.jsonl"),
            b"{}\n",
        )
        .unwrap();
        let error = import_thread(&source, &dest_via_home, "escaped").unwrap_err();
        assert!(matches!(error, DaemonError::CodexResumeToolHistory(_)));
        assert!(!outside.join("rollout-escaped.jsonl").exists());
    }

    #[test]
    fn import_checks_existing_thread_across_destination_sessions() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let source = CodexRolloutScope::shared(root.join("source"));
        let dest = CodexRolloutScope::shared(root.join("dest"));
        let write = |scope: &CodexRolloutScope, rel: &str, bytes: &[u8]| {
            let path = scope.sessions_dir().unwrap().join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, bytes).unwrap();
            path
        };

        let existing = write(&dest, "2026/12/13/rollout-thread.jsonl", b"{\"a\":1}\n");
        let worker_path = write(
            &source,
            "worker-chosen/rollout-thread.jsonl",
            b"{\"b\":2}\n",
        );
        let duplicate = dest
            .sessions_dir()
            .unwrap()
            .join("worker-chosen/rollout-thread.jsonl");

        let error = import_thread(&source, &dest, "thread").unwrap_err();
        assert!(matches!(
            error,
            DaemonError::CodexResumeToolHistory(reason)
                if reason == "Codex rollout copies have diverged"
        ));
        assert!(!duplicate.exists());
        assert_eq!(fs::read(&existing).unwrap(), b"{\"a\":1}\n");

        fs::write(&worker_path, b"{\"a\":1}\n{\"b\":2}\n").unwrap();
        import_thread(&source, &dest, "thread").unwrap();
        assert_eq!(fs::read(&existing).unwrap(), b"{\"a\":1}\n{\"b\":2}\n");
        assert!(!duplicate.exists());
    }

    #[test]
    fn purge_session_home_removes_only_the_target_store_and_record() {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path().canonicalize().unwrap();
        let target = Uuid::new_v4();
        let sibling = Uuid::new_v4();
        let target_home = SessionHome::at(&state, target).unwrap();
        let sibling_home = SessionHome::at(&state, sibling).unwrap();
        fs::create_dir_all(target_home.home().join("sessions")).unwrap();
        target_home.persist(&Home::Private).unwrap();
        fs::write(target_home.home().join("sessions/rollout-a.jsonl"), b"{}\n").unwrap();
        fs::create_dir_all(sibling_home.home().join("sessions")).unwrap();
        sibling_home.persist(&Home::Private).unwrap();

        purge_session_home(&state, target).unwrap();
        assert!(!target_home.home().exists());
        assert!(!target_home.record().exists());
        assert!(sibling_home.home().is_dir());
        assert!(sibling_home.record().is_file());
        purge_session_home(&state, target).unwrap();
    }

    #[test]
    fn transfer_refuses_to_overwrite_divergent_rollouts() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let source = CodexRolloutScope::shared(root.join("source"));
        let dest = CodexRolloutScope::shared(root.join("dest"));
        let rollout = |scope: &CodexRolloutScope, contents: &[u8]| {
            let sessions = scope.sessions_dir().unwrap();
            fs::create_dir_all(&sessions).unwrap();
            let path = sessions.join("rollout-thread.jsonl");
            fs::write(&path, contents).unwrap();
            path
        };
        let source_path = rollout(&source, b"{}\n{}\n");
        let dest_path = rollout(&dest, b"[]\n");

        let error = import_thread(&source, &dest, "thread").unwrap_err();
        assert!(matches!(error, DaemonError::CodexResumeToolHistory(reason)
            if reason == "Codex rollout copies have diverged"));
        assert_eq!(fs::read(&dest_path).unwrap(), b"[]\n");
        assert_eq!(fs::read(source_path).unwrap(), b"{}\n{}\n");
    }
}
