use super::{REASON_UNSUPPORTED, WorkerFsIsolationMode, anchors, mode, refuse_named};
use crate::claude::LaunchConfig;
use crate::error::Result;
use crate::store::Store;
use rsi_common::SessionStatus;
use rsid_core::store_lock::Mutex;
use rsid_store::sandbox::execution_scratch::SandboxExecutionScratch;
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// #9035: the isolation mode and sandbox base one launch prepares its manager scratch under, passed by the daemon rather than read from this process's environment.
#[derive(Clone, Debug)]
pub struct ScratchPlan {
    pub mode: WorkerFsIsolationMode,
    pub base: Option<PathBuf>,
}

impl ScratchPlan {
    #[must_use]
    pub fn for_this_host() -> Self {
        Self {
            mode: mode(),
            base: anchors().map(|host| host.sandbox_base),
        }
    }

    #[must_use]
    pub fn new(mode: WorkerFsIsolationMode, base: Option<PathBuf>) -> Self {
        Self { mode, base }
    }
}

pub async fn prepare_manager_scratch(
    store: &Mutex<Store>,
    config: &mut LaunchConfig,
    appointing: bool,
) -> Result<()> {
    prepare_manager_scratch_in(store, config, appointing, &ScratchPlan::for_this_host()).await
}

pub async fn prepare_manager_scratch_in(
    store: &Mutex<Store>,
    config: &mut LaunchConfig,
    appointing: bool,
    plan: &ScratchPlan,
) -> Result<()> {
    let base = plan.base.clone();
    prepare(store, config, appointing, plan.mode, move || base).await
}

async fn prepare(
    store: &Mutex<Store>,
    config: &mut LaunchConfig,
    appointing: bool,
    mode: WorkerFsIsolationMode,
    base: impl FnOnce() -> Option<PathBuf>,
) -> Result<()> {
    if mode != WorkerFsIsolationMode::Enforce || !cfg!(target_os = "linux") {
        return Ok(());
    }
    let (Some(id), Some(project)) = (config.rsi_session_id, config.working_dir.as_deref()) else {
        return Ok(());
    };
    if config.execution_scratch.is_some()
        || config.cargo_target_dir.is_some()
        || config.sandbox.is_some()
    {
        return Ok(());
    }
    let Some(seat) = seat_of(
        &*store.lock().await,
        id,
        config.continued_from,
        config.model_invocation_purpose,
        config.provider,
        appointing,
    )?
    else {
        return Ok(());
    };
    let Some(base) = base() else {
        return Ok(());
    };
    let scratch = SandboxExecutionScratch::for_manager_async(&base, id, project, &seat)
        .await
        .map_err(|error| {
            refuse_named(
                &format!("{:?}", config.provider.unwrap_or_default()),
                REASON_UNSUPPORTED,
                format!("session {id} seat {seat} could not prepare private scratch: {error}"),
            )
        })?;
    config.working_dir = Some(scratch.root().to_path_buf());
    config.execution_scratch = Some(scratch);
    Ok(())
}

/// #9035: the private root a manager seat launch of `id` runs in, uncreated, so a resume reads its Codex rollout scope from the root the launch will use.
pub async fn manager_seat_root(
    store: &Mutex<Store>,
    id: Uuid,
    continued_from: Option<Uuid>,
    purpose: rsi_common::model_control::ModelInvocationPurpose,
    provider: Option<rsi_common::types::SessionProvider>,
    appointing: bool,
    plan: &ScratchPlan,
) -> Result<Option<PathBuf>> {
    if plan.mode != WorkerFsIsolationMode::Enforce || !cfg!(target_os = "linux") {
        return Ok(None);
    }
    let Some(base) = plan.base.as_ref() else {
        return Ok(None);
    };
    let held = seat_of(
        &*store.lock().await,
        id,
        continued_from,
        purpose,
        provider,
        appointing,
    )?;
    Ok(held.map(|_| manager_scratch_root(base, id)))
}

/// #9035: the seat label a launch of `id` takes, if any, as an appointment or as a continuation of the seat's own thread.
fn seat_of(
    store: &Store,
    id: Uuid,
    continued_from: Option<Uuid>,
    purpose: rsi_common::model_control::ModelInvocationPurpose,
    provider: Option<rsi_common::types::SessionProvider>,
    appointing: bool,
) -> Result<Option<String>> {
    if appointing {
        return Ok(Some("manager appointment".to_owned()));
    }
    let mut node = store.tier_caller_node(id)?;
    if node.is_none()
        && let Some(previous) = continued_from
        && continues_seat_of(store, id, previous, purpose, provider)?
    {
        node = store.tier_caller_node(previous)?;
    }
    Ok(node.map(|node| node.as_ref_text()))
}

/// #9035: true when `id` is a continuation that still holds `previous`'s seat grant (rotation, continue, or provider replacement).
fn continues_seat_of(
    store: &Store,
    id: Uuid,
    previous: Uuid,
    purpose: rsi_common::model_control::ModelInvocationPurpose,
    provider: Option<rsi_common::types::SessionProvider>,
) -> Result<bool> {
    use rsi_common::types::SessionProvider;
    if purpose == rsi_common::model_control::ModelInvocationPurpose::SessionRotateChild {
        return Ok(true);
    }
    if provider == Some(SessionProvider::Codex)
        && store
            .get_session(previous)?
            .is_some_and(|source| source.provider == SessionProvider::CodexAppServer)
    {
        return Ok(true);
    }
    let of_previous = |rotation: Option<rsid_store::store::BlockedRotation>| {
        rotation.is_some_and(|rotation| rotation.predecessor == previous)
    };
    Ok(of_previous(store.blocked_rotation_of_successor(id)?)
        || of_previous(store.published_blocked_rotation_of_successor(id)?))
}

/// #9035: the private root a manager seat of `id` runs in.
#[must_use]
pub fn manager_scratch_root(base: &Path, id: Uuid) -> PathBuf {
    SandboxExecutionScratch::manager_root(base, id)
}

pub(crate) fn recorded_manager_root(id: Uuid, home: &Path) -> Option<PathBuf> {
    checked_manager_root(&anchors()?.sandbox_base, id, home)
}

fn checked_manager_root(base: &Path, id: Uuid, home: &Path) -> Option<PathBuf> {
    let root = base
        .join(SandboxExecutionScratch::MANAGER_DIR)
        .join(id.to_string());
    (home == super::fenced_codex_home(&root) && std::fs::canonicalize(home).ok()?.as_path() == home)
        .then_some(root)
}

pub(super) fn append_owners(
    base: &Path,
    active: Vec<Uuid>,
    owners: &mut Vec<(Uuid, SessionStatus, PathBuf)>,
) -> Result<()> {
    let dir = base.join(SandboxExecutionScratch::MANAGER_DIR);
    match dir.symlink_metadata() {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Err(std::io::Error::other("invalid manager scratch directory").into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    }
    let active: std::collections::HashSet<_> = active.into_iter().collect();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if let Some(name) = entry.file_name().to_str()
            && let Ok(id) = Uuid::parse_str(name)
            && id.to_string() == name
            && entry.file_type()?.is_dir()
        {
            let status = if active.contains(&id) {
                SessionStatus::Running
            } else {
                SessionStatus::Completed
            };
            owners.push((id, status, entry.path()));
        }
    }
    Ok(())
}

/// #9035: the most manager roots one reclaim pass examines, so a full scratch base never stalls the daemon's loop.
pub const MANAGER_SCRATCH_SCAN_PER_PASS: usize = 256;

/// #9035: the most retired manager roots one reclaim pass removes, so a seam full of old roots never stalls the daemon's loop.
pub const MANAGER_SCRATCH_RECLAIM_PER_PASS: usize = 4;

/// #9035: what one bounded reclaim pass did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ManagerScratchReclaim {
    pub removed: u64,
    pub kept: u64,
    pub errors: u64,
}

/// #9042: the UUID-named manager roots under `base`, at most `limit` starting after `after` and wrapping around, from the filesystem only so a caller reads them before it takes the store lock.
pub fn manager_roots(base: &Path, after: Option<Uuid>, limit: usize) -> Result<Vec<Uuid>> {
    let dir = base.join(SandboxExecutionScratch::MANAGER_DIR);
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut roots = Vec::new();
    for entry in entries {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Ok(id) = Uuid::parse_str(&name) else {
            continue;
        };
        if id.to_string() == name && entry.file_type()?.is_dir() {
            roots.push(id);
        }
    }
    roots.sort();
    if let Some(after) = after {
        let start = roots.partition_point(|id| *id <= after);
        if start < roots.len() {
            roots.rotate_left(start);
        }
    }
    roots.truncate(limit);
    Ok(roots)
}

/// #9042: the roots among `candidates` that belong to a retired seat, advancing `cursor` past each examined entry so the next pass resumes without starving later roots.
pub fn retired_roots(
    store: &Store,
    candidates: &[Uuid],
    active: &std::collections::HashSet<Uuid>,
    limit: usize,
    cursor: &mut Option<Uuid>,
) -> Result<Vec<Uuid>> {
    let mut retired = Vec::new();
    for id in candidates {
        if retired.len() >= limit {
            break;
        }
        *cursor = Some(*id);
        if active.contains(id) {
            continue;
        }
        match reclaimable(store, *id) {
            Ok(true) => retired.push(*id),
            Ok(false) => {}
            Err(error) => tracing::warn!(%id, %error, "cannot read a manager scratch owner"),
        }
    }
    Ok(retired)
}

/// #9035: remove `roots`, with no store lock held here so a recursive removal never blocks the daemon's other readers.
pub fn reclaim_roots(base: &Path, roots: &[Uuid]) -> ManagerScratchReclaim {
    let mut report = ManagerScratchReclaim::default();
    for id in roots {
        match SandboxExecutionScratch::reclaim_manager(base, *id) {
            Ok(true) => report.removed += 1,
            Ok(false) => report.kept += 1,
            Err(error) => {
                report.errors += 1;
                tracing::warn!(%id, %error, "cannot reclaim a retired manager scratch root");
            }
        }
    }
    report
}

/// #9035: whether the seat of `id` is retired for good; only a published rotation transfer retires a seat, so a restorable or merely finished manager keeps the transcript its next wake resumes.
fn reclaimable(store: &Store, id: Uuid) -> Result<bool> {
    let armed = store
        .list_owned_scheduled_jobs(id, false, 1)?
        .iter()
        .any(|(job, _)| job.enabled);
    if armed {
        return Ok(false);
    }
    let Some(session) = store.get_session(id)? else {
        return Ok(true);
    };
    if matches!(
        session.status,
        SessionStatus::Starting | SessionStatus::Running | SessionStatus::WaitingApproval
    ) {
        return Ok(false);
    }
    let Some(successor) = store.find_witnessed_rotation_successor(id)? else {
        return Ok(false);
    };
    // #9035: a successor that has not settled may still read the retired root, and both roots stay in use until it does.
    Ok(store.get_session(successor)?.is_none_or(|row| {
        matches!(
            row.status,
            SessionStatus::Completed
                | SessionStatus::Failed
                | SessionStatus::Interrupted
                | SessionStatus::Archived
                | SessionStatus::Deleted
        )
    }))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::super::{
        FenceProvider, Plan, claude_config, enforce_command, launch_policy, sandbox_facts,
    };
    use super::*;
    use rsi_common::global_manager::ConfigureGlobalManagerRequestV1;
    use rsi_common::harness_manager_v2::ManagerLaunchChoiceV2;
    use rsi_common::types::{Project, SessionProvider};
    use rsi_common::worker_fs_isolation::{FsAccess, HostAnchors};
    use std::{fs, sync::Arc};
    use tokio::process::Command;

    fn global_manager(home: &Path) -> (Mutex<Store>, LaunchConfig) {
        let store = Store::open_in_memory().unwrap();
        let project = Project {
            id: Uuid::new_v4(),
            name: "Managed project".into(),
            path: None,
            description: None,
            color: Project::DEFAULT_COLOR.into(),
            context_files: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };
        store.insert_project(&project).unwrap();
        let id = Uuid::new_v4();
        let mut session = rsid_store::test_support::test_session(id, home.to_owned());
        session.provider = SessionProvider::Claude;
        session.project_id = None;
        store.insert_session(&session).unwrap();
        store
            .configure_global_manager(
                &ConfigureGlobalManagerRequestV1 {
                    session_id: id,
                    project_ids: vec![project.id],
                    allowed_launches: vec![ManagerLaunchChoiceV2 {
                        provider: SessionProvider::Claude,
                        model: "claude-opus-5-5".into(),
                        effort: Some("high".into()),
                    }],
                    project_policy: Default::default(),
                    expected_grant_version: 0,
                    idempotency_key: "manager-scratch-9023".into(),
                },
                "operator:test",
            )
            .unwrap();
        let mut config = crate::launch_config_fixture::launch_config_for_provider_test("resume");
        config.working_dir = Some(home.to_owned());
        config.rsi_session_id = Some(id);
        config.provider = Some(session.provider);
        config.resume_session_id = session.claude_session_id;
        config.model_invocation_purpose =
            rsi_common::model_control::ModelInvocationPurpose::SessionContinueResume;
        (Mutex::new(store), config)
    }

    #[tokio::test]
    async fn global_manager_resume_uses_private_config_and_denies_foreign_reads_9023() {
        let dir = rsid_store::test_support::disk_backed_tempdir("gm-9023");
        let home = dir.path().join("home");
        let base = home.join(".rsi-seed/sandboxes");
        let anchors = HostAnchors {
            home: home.clone(),
            data_dir: home.join(".rsi-seed"),
            sandbox_base: base.clone(),
            xdg_runtime_dir: None,
            build_volume: None,
            target_pool_root: None,
            claude_config_dir: None,
            codex_home: None,
            daemon_state_dir: None,
        };
        let source = home
            .join(".claude/projects")
            .join(claude_config::project_key(&home));
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("provider-session.jsonl"), "earlier turn").unwrap();
        fs::write(home.join(".claude/.credentials.json"), r#"{"claudeAiOauth":{"accessToken":"t","refreshToken":"synthetic-r","expiresAt":32503680000000}}"#).unwrap();
        fs::create_dir_all(home.join(".aws")).unwrap();
        fs::write(home.join(".aws/credentials"), "private").unwrap();
        fs::create_dir_all(base.join("other")).unwrap();
        fs::write(base.join("other/secret"), "other").unwrap();
        let (store, mut config) = global_manager(&home);
        let id = config.rsi_session_id.unwrap();
        let mut next = config.clone();
        prepare(
            &store,
            &mut config,
            false,
            WorkerFsIsolationMode::Enforce,
            || Some(base.clone()),
        )
        .await
        .unwrap();
        let root = base
            .join(SandboxExecutionScratch::MANAGER_DIR)
            .join(id.to_string());
        assert_eq!(config.working_dir.as_ref(), Some(&root));
        let mut owners = Vec::new();
        append_owners(&base, vec![id], &mut owners).unwrap();
        assert_eq!(owners, vec![(id, SessionStatus::Running, root.clone())]);
        let codex = super::super::fenced_codex_home(&root);
        fs::create_dir(&codex).unwrap();
        assert_eq!(checked_manager_root(&base, id, &codex), Some(root.clone()));
        assert_eq!(checked_manager_root(&base, Uuid::new_v4(), &codex), None);
        let private = root.join(".rsi-tmp/claude-config");
        let transcript = private
            .join("projects")
            .join(claude_config::project_key(&root))
            .join("provider-session.jsonl");
        let mut cmd = Command::new("/bin/sh");
        cmd.current_dir(&root).env("HOME", &home).env_remove("CLAUDE_CONFIG_DIR")
            .env("PATH", "/bin:/usr/bin").env("TRANSCRIPT", &transcript)
            .arg("-c").arg(r#"
test "$CLAUDE_CONFIG_DIR" = "$TMPDIR/claude-config" || exit 1
cat "$TRANSCRIPT" || exit 2
cat "$CLAUDE_CONFIG_DIR/.credentials.json" >/dev/null || exit 3
echo resumed > "$TMPDIR/turn" || exit 4
for f in "$HOME/.aws/credentials" "$HOME/.rsi-seed/sandboxes/other/secret" "$HOME/.claude/.credentials.json"; do
    if cat "$f" >/dev/null 2>&1; then exit 5; fi
done
"#);
        crate::claude::stamp_execution_environment(&mut cmd, &config, Uuid::new_v4()).unwrap();
        let plan = enforce_command(
            FenceProvider::ClaudeCli,
            &config,
            Path::new("/bin/sh"),
            &mut cmd,
            anchors,
            sandbox_facts(&config).unwrap(),
            Arc::default(),
        )
        .unwrap();
        let Plan::Enforce(inputs) = &plan.0 else {
            panic!("expected an enforced manager launch")
        };
        let policy = launch_policy(inputs, None);
        assert!(policy.required_refusal().is_none());
        assert!(policy.allows(&private, FsAccess::Rw));
        for path in [
            ".aws/credentials",
            ".claude/.credentials.json",
            ".codex",
            ".gemini",
            ".rsi-seed/sandboxes/other/secret",
        ] {
            assert!(!policy.allows(&home.join(path), FsAccess::Ro), "{path}");
        }
        assert_eq!(fs::read_to_string(&transcript).unwrap(), "earlier turn");
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(
                &fs::read(private.join(".credentials.json")).unwrap()
            )
            .unwrap(),
            serde_json::json!({"claudeAiOauth":{"accessToken":"t","expiresAt":32_503_680_000_000_i64}})
        );
        prepare(
            &store,
            &mut next,
            false,
            WorkerFsIsolationMode::Enforce,
            || Some(base.clone()),
        )
        .await
        .unwrap();
        assert_eq!(next.working_dir, Some(root));
        if rsid_leaf::worker_fs_isolation::landlock::kernel_abi().unwrap_or(0) >= 3 {
            plan.apply(&mut cmd, None).unwrap();
            let output = cmd.output().await.unwrap();
            assert!(output.status.success(), "{output:?}");
            assert_eq!(output.stdout, b"earlier turn");
        }
        owners.clear();
        append_owners(&base, vec![], &mut owners).unwrap();
        let sweep =
            super::super::login_copy::sweep_with(WorkerFsIsolationMode::Off, &owners, None, 0, 0);
        assert_eq!(sweep.removed, 1);
    }

    #[tokio::test]
    async fn only_enforced_seats_get_scratch_and_a_planted_root_is_refused_9023() {
        let dir = rsid_store::test_support::disk_backed_tempdir("gm-9023");
        let base = dir.path();
        let (store, mut config) = global_manager(base);
        for mode in [WorkerFsIsolationMode::Off, WorkerFsIsolationMode::Probe] {
            prepare(&store, &mut config, false, mode, || Some(base.to_owned()))
                .await
                .unwrap();
            assert!(config.execution_scratch.is_none());
        }
        let mut unknown = config.clone();
        unknown.rsi_session_id = Some(Uuid::new_v4());
        unknown.continued_from = config.rsi_session_id;
        prepare(
            &store,
            &mut unknown,
            false,
            WorkerFsIsolationMode::Enforce,
            || Some(base.to_owned()),
        )
        .await
        .unwrap();
        let fixture = super::super::host_tools::tests::fixture_home();
        let Err(crate::error::DaemonError::StructuredRpc { message, .. }) = enforce_command(
            FenceProvider::ClaudeCli,
            &unknown,
            Path::new("/bin/sh"),
            &mut Command::new("/bin/sh"),
            fixture.anchors,
            sandbox_facts(&unknown).unwrap(),
            Arc::default(),
        ) else {
            panic!("an unappointed resume must be refused")
        };
        assert!(message.contains("seat unknown"));
        let id = config.rsi_session_id.unwrap();
        let managers = base.join(SandboxExecutionScratch::MANAGER_DIR);
        let mut rotation = unknown;
        rotation.model_invocation_purpose =
            rsi_common::model_control::ModelInvocationPurpose::SessionRotateChild;
        prepare(
            &store,
            &mut rotation,
            false,
            WorkerFsIsolationMode::Enforce,
            || Some(base.to_owned()),
        )
        .await
        .unwrap();
        assert_eq!(
            rotation.working_dir,
            Some(managers.join(rotation.rsi_session_id.unwrap().to_string()))
        );
        std::os::unix::fs::symlink(base, managers.join(id.to_string())).unwrap();
        let error = prepare(
            &store,
            &mut config,
            false,
            WorkerFsIsolationMode::Enforce,
            || Some(base.to_owned()),
        )
        .await
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains(&format!("session {id} seat portfolio:")),
            "{error}"
        );
    }

    fn owner_with_status(store: &Store, status: SessionStatus) -> Uuid {
        let id = Uuid::new_v4();
        let mut row = rsid_store::test_support::test_session(id, PathBuf::from("/managed"));
        row.status = status;
        store.insert_session(&row).unwrap();
        id
    }

    fn manager_root_with_transcript(base: &Path, id: Uuid) -> PathBuf {
        let scratch = SandboxExecutionScratch::for_manager(base, id, base, "project").unwrap();
        let root = scratch.root().to_path_buf();
        fs::write(scratch.temp().join("transcript"), format!("turn {id}")).unwrap();
        fs::write(scratch.target().join("artifact"), "artifact").unwrap();
        settle_manager_root(&root);
        root
    }

    fn settle_manager_root(root: &Path) {
        let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(946_684_800);
        for path in [
            root.to_path_buf(),
            root.join(SandboxExecutionScratch::MANAGER_OWNER),
        ] {
            fs::File::open(path)
                .unwrap()
                .set_times(fs::FileTimes::new().set_modified(old))
                .unwrap();
        }
    }

    fn reclaim_pass(
        store: &Store,
        base: &Path,
        active: &std::collections::HashSet<Uuid>,
        limit: usize,
    ) -> ManagerScratchReclaim {
        let mut cursor = None;
        reclaim_pass_with_cursor(store, base, active, limit, &mut cursor)
    }

    fn reclaim_pass_with_cursor(
        store: &Store,
        base: &Path,
        active: &std::collections::HashSet<Uuid>,
        limit: usize,
        cursor: &mut Option<Uuid>,
    ) -> ManagerScratchReclaim {
        let roots = manager_roots(base, *cursor, MANAGER_SCRATCH_SCAN_PER_PASS).unwrap();
        let retired = if roots.is_empty() {
            *cursor = None;
            Vec::new()
        } else {
            retired_roots(store, &roots, active, limit, cursor).unwrap()
        };
        reclaim_roots(base, &retired)
    }

    fn wake_to(store: &Store, owner: Uuid, enabled: bool) {
        let now = chrono::Utc::now();
        store
            .insert_scheduled_job(&rsi_common::types::ScheduledJob {
                id: Uuid::new_v4(),
                name: format!("wake-{owner}"),
                message: "wake".into(),
                schedule: rsi_common::types::ScheduleSpec {
                    recurrence: rsi_common::types::Recurrence::EverySeconds(60),
                    anchor: now,
                },
                last_fired_at: None,
                next_fire_at: now,
                enabled,
                working_dir: None,
                provider: None,
                model: None,
                project_id: None,
                created_at: now,
                updated_at: now,
                wake_mode: rsi_common::types::WakeMode::Resume,
                wake_session_id: Some(owner),
            })
            .unwrap();
    }

    fn publish_rotation(store: &Store, predecessor: Uuid) -> Uuid {
        publish_rotation_with(store, predecessor, SessionStatus::Completed)
    }

    fn publish_rotation_with(store: &Store, predecessor: Uuid, status: SessionStatus) -> Uuid {
        let mut successor =
            rsid_store::test_support::test_session(Uuid::new_v4(), PathBuf::from("/managed"));
        successor.status = status;
        successor.continued_from = Some(predecessor);
        store.insert_session(&successor).unwrap();
        store
            .insert_rotation_event(
                predecessor,
                "rot-9035",
                "completed",
                "completed",
                Some(&serde_json::json!({ "successor_id": successor.id }).to_string()),
            )
            .unwrap();
        successor.id
    }

    #[tokio::test]
    async fn a_bounded_pass_reclaims_published_rotations_only_9035() {
        let dir = rsid_store::test_support::disk_backed_tempdir("reclaim-9035");
        let base = dir.path();
        let store = Store::open_in_memory().unwrap();
        let live = owner_with_status(&store, SessionStatus::Running);
        let idle = owner_with_status(&store, SessionStatus::Completed);
        wake_to(&store, idle, true);
        let finished = owner_with_status(&store, SessionStatus::Completed);
        let failed = owner_with_status(&store, SessionStatus::Failed);
        let archived = owner_with_status(&store, SessionStatus::Archived);
        let deleted = owner_with_status(&store, SessionStatus::Deleted);
        let rotated = owner_with_status(&store, SessionStatus::Completed);
        publish_rotation(&store, rotated);
        // #9035: a successor that has not finished may still read the retired root.
        let rotating = owner_with_status(&store, SessionStatus::Completed);
        publish_rotation_with(&store, rotating, SessionStatus::Running);
        let gone = Uuid::new_v4();
        let roots: Vec<(Uuid, PathBuf)> = [
            live, idle, finished, failed, archived, deleted, rotated, rotating, gone,
        ]
        .into_iter()
        .map(|id| (id, manager_root_with_transcript(base, id)))
        .collect();
        let active = std::collections::HashSet::from([live]);
        // #9035: the pass is bounded to one removal at a time here, so both retired roots take two passes.
        let first = reclaim_pass(&store, base, &active, 1);
        assert_eq!((first.removed, first.kept, first.errors), (1, 0, 0));
        let second = reclaim_pass(&store, base, &active, 1);
        assert_eq!((second.removed, second.kept, second.errors), (1, 0, 0));
        for (id, root) in &roots {
            let kept = [live, idle, rotating, finished, failed, archived, deleted].contains(id);
            assert_eq!(root.exists(), kept, "root {id}");
            if kept {
                assert_eq!(
                    fs::read_to_string(root.join(".rsi-tmp/transcript")).unwrap(),
                    format!("turn {id}"),
                    "a kept seat keeps the transcript its wake resumes"
                );
            }
        }
        // #9035: a quiet pass removes nothing.
        assert_eq!(
            reclaim_pass(&store, base, &active, 100),
            ManagerScratchReclaim::default()
        );
    }

    #[tokio::test]
    async fn an_ordinary_completed_child_does_not_retire_its_seat_9035() {
        let dir = rsid_store::test_support::disk_backed_tempdir("reclaim-9035");
        let base = dir.path();
        let store = Store::open_in_memory().unwrap();
        let seat = Uuid::new_v4();
        let mut seat_row = rsid_store::test_support::test_session(seat, PathBuf::from("/managed"));
        seat_row.status = SessionStatus::Completed;
        seat_row.provider = SessionProvider::CodexAppServer;
        store.insert_session(&seat_row).unwrap();
        let mut child =
            rsid_store::test_support::test_session(Uuid::new_v4(), PathBuf::from("/managed"));
        child.continued_from = Some(seat);
        child.provider = SessionProvider::Codex;
        child.status = SessionStatus::Completed;
        store.insert_session(&child).unwrap();
        let root = manager_root_with_transcript(base, seat);
        let report = reclaim_pass(&store, base, &std::collections::HashSet::new(), 100);
        assert_eq!((report.removed, report.kept, report.errors), (0, 0, 0));
        assert_eq!(
            fs::read_to_string(root.join(".rsi-tmp/transcript")).unwrap(),
            format!("turn {seat}"),
            "an ordinary continuation of the seat is not a published transfer, so the seat keeps its transcript"
        );
    }

    #[tokio::test]
    async fn a_restorable_archived_or_deleted_seat_keeps_its_transcript_9035() {
        let dir = rsid_store::test_support::disk_backed_tempdir("reclaim-9035");
        let base = dir.path();
        let store = Store::open_in_memory().unwrap();
        let archived = owner_with_status(&store, SessionStatus::Archived);
        let deleted = owner_with_status(&store, SessionStatus::Deleted);
        let roots = [
            (archived, manager_root_with_transcript(base, archived)),
            (deleted, manager_root_with_transcript(base, deleted)),
        ];
        let report = reclaim_pass(&store, base, &std::collections::HashSet::new(), 100);
        assert_eq!((report.removed, report.kept, report.errors), (0, 0, 0));
        store.unarchive_session(archived).unwrap().unwrap();
        store.undelete_session(deleted).unwrap().unwrap();
        for (id, root) in &roots {
            assert_eq!(
                fs::read_to_string(root.join(".rsi-tmp/transcript")).unwrap(),
                format!("turn {id}"),
                "a restorable seat keeps the transcript its Continue resumes"
            );
        }
        let report = reclaim_pass(&store, base, &std::collections::HashSet::new(), 100);
        assert_eq!((report.removed, report.kept, report.errors), (0, 0, 0));
    }

    #[tokio::test]
    async fn an_enabled_wake_keeps_its_rotated_seat_root_until_it_is_withdrawn_9035() {
        let dir = rsid_store::test_support::disk_backed_tempdir("reclaim-9035");
        let base = dir.path();
        let store = Store::open_in_memory().unwrap();
        let armed = owner_with_status(&store, SessionStatus::Completed);
        publish_rotation(&store, armed);
        let withdrawn = owner_with_status(&store, SessionStatus::Completed);
        publish_rotation(&store, withdrawn);
        wake_to(&store, armed, true);
        wake_to(&store, withdrawn, false);
        let kept = manager_root_with_transcript(base, armed);
        let retired = manager_root_with_transcript(base, withdrawn);
        let report = reclaim_pass(&store, base, &std::collections::HashSet::new(), 100);
        assert_eq!((report.removed, report.kept, report.errors), (1, 0, 0));
        assert!(!retired.exists(), "a withdrawn wake reclaims");
        assert!(
            kept.join(".rsi-tmp/transcript").exists(),
            "the armed wake keeps its transcript"
        );
    }

    #[tokio::test]
    async fn a_seat_continuation_is_recognized_for_rotations_and_codex_replacements_9035() {
        let store = Store::open_in_memory().unwrap();
        let project = Project {
            id: Uuid::new_v4(),
            name: "Managed project".into(),
            path: None,
            description: None,
            color: Project::DEFAULT_COLOR.into(),
            context_files: None,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        };
        store.insert_project(&project).unwrap();
        let seat = Uuid::new_v4();
        let mut seat_row = rsid_store::test_support::test_session(seat, PathBuf::from("/managed"));
        seat_row.provider = SessionProvider::Claude;
        seat_row.project_id = Some(project.id);
        store.insert_session(&seat_row).unwrap();
        let mut app_server =
            rsid_store::test_support::test_session(Uuid::new_v4(), PathBuf::from("/managed"));
        app_server.provider = SessionProvider::CodexAppServer;
        store.insert_session(&app_server).unwrap();
        store
            .configure_global_manager(
                &ConfigureGlobalManagerRequestV1 {
                    session_id: seat,
                    project_ids: vec![project.id],
                    allowed_launches: vec![ManagerLaunchChoiceV2 {
                        provider: SessionProvider::Claude,
                        model: "claude-opus-5-5".into(),
                        effort: Some("high".into()),
                    }],
                    project_policy: Default::default(),
                    expected_grant_version: 0,
                    idempotency_key: "continues-seat-9035".into(),
                },
                "operator:test",
            )
            .unwrap();
        let child = Uuid::new_v4();
        let mut child_row =
            rsid_store::test_support::test_session(child, PathBuf::from("/managed"));
        child_row.continued_from = Some(seat);
        store.insert_session(&child_row).unwrap();
        assert!(store.tier_caller_node(seat).unwrap().is_some());
        assert!(store.tier_caller_node(child).unwrap().is_none());
        let purpose = rsi_common::model_control::ModelInvocationPurpose::SessionContinueResume;
        assert!(
            continues_seat_of(
                &store,
                child,
                seat,
                rsi_common::model_control::ModelInvocationPurpose::SessionRotateChild,
                Some(SessionProvider::Claude),
            )
            .unwrap(),
            "a rotation child continues the seat"
        );
        assert!(
            !continues_seat_of(&store, child, seat, purpose, Some(SessionProvider::Claude))
                .unwrap(),
            "an ordinary continuation of a completed turn takes no seat"
        );
        assert!(
            continues_seat_of(
                &store,
                child,
                app_server.id,
                purpose,
                Some(SessionProvider::Codex),
            )
            .unwrap(),
            "a Codex replacement of a Codex app-server seat continues it"
        );
        assert!(
            !continues_seat_of(
                &store,
                child,
                app_server.id,
                purpose,
                Some(SessionProvider::Claude),
            )
            .unwrap()
        );
    }

    #[tokio::test]
    async fn a_scan_window_past_256_kept_roots_still_reclaims_retired_roots_9042() {
        let dir = rsid_store::test_support::disk_backed_tempdir("reclaim-9042");
        let base = dir.path();
        let store = Store::open_in_memory().unwrap();
        let managers = base.join(SandboxExecutionScratch::MANAGER_DIR);
        fs::create_dir_all(&managers).unwrap();

        let kept_count = MANAGER_SCRATCH_SCAN_PER_PASS + 14;
        let mut kept_ids = Vec::with_capacity(kept_count);
        for index in 1..=(kept_count as u128) {
            let id = Uuid::from_u128(index);
            let mut row = rsid_store::test_support::test_session(id, PathBuf::from("/managed"));
            row.status = match index % 3 {
                0 => SessionStatus::Archived,
                1 => SessionStatus::Deleted,
                _ => SessionStatus::Completed,
            };
            store.insert_session(&row).unwrap();
            if index == 1 {
                manager_root_with_transcript(base, id);
            } else {
                fs::create_dir(managers.join(id.to_string())).unwrap();
            }
            kept_ids.push(id);
        }

        let retired_a_id = Uuid::from_u128(1000);
        let retired_b_id = Uuid::from_u128(1001);
        for id in [retired_a_id, retired_b_id] {
            let mut row = rsid_store::test_support::test_session(id, PathBuf::from("/managed"));
            row.status = SessionStatus::Completed;
            store.insert_session(&row).unwrap();
            publish_rotation(&store, id);
        }
        let retired_a = manager_root_with_transcript(base, retired_a_id);
        let retired_b = manager_root_with_transcript(base, retired_b_id);

        let active = std::collections::HashSet::new();
        let mut cursor = None;
        let first = reclaim_pass_with_cursor(&store, base, &active, 1, &mut cursor);
        assert_eq!((first.removed, first.kept, first.errors), (0, 0, 0));
        assert_eq!(
            cursor,
            Some(Uuid::from_u128(MANAGER_SCRATCH_SCAN_PER_PASS as u128))
        );
        assert!(retired_a.exists() && retired_b.exists());

        let second = reclaim_pass_with_cursor(&store, base, &active, 1, &mut cursor);
        assert_eq!((second.removed, second.kept, second.errors), (1, 0, 0));
        assert_eq!(cursor, Some(retired_a_id));
        assert!(!retired_a.exists());
        assert!(retired_b.exists());

        let third = reclaim_pass_with_cursor(&store, base, &active, 1, &mut cursor);
        assert_eq!((third.removed, third.kept, third.errors), (1, 0, 0));
        assert_eq!(cursor, Some(retired_b_id));
        assert!(!retired_b.exists());

        assert_eq!(
            fs::read_to_string(
                managers
                    .join(kept_ids[0].to_string())
                    .join(".rsi-tmp/transcript")
            )
            .unwrap(),
            format!("turn {}", kept_ids[0])
        );
        for id in kept_ids {
            assert!(managers.join(id.to_string()).is_dir(), "kept root {id}");
        }
    }

    #[test]
    fn prepare_never_blocks_current_thread_runtime_while_root_is_claimed_9042() {
        struct SignalOnDrop(Option<std::sync::mpsc::Sender<()>>);
        impl Drop for SignalOnDrop {
            fn drop(&mut self) {
                if let Some(tx) = self.0.take() {
                    let _ = tx.send(());
                }
            }
        }

        let dir = rsid_store::test_support::disk_backed_tempdir("prepare-9042");
        let real_parent = dir.path().join("real");
        let real_base = real_parent.join("base");
        fs::create_dir_all(&real_base).unwrap();
        let alias_parent = dir.path().join("alias");
        std::os::unix::fs::symlink(&real_parent, &alias_parent).unwrap();
        let alias_base = alias_parent.join("base");

        let (store, mut config) = global_manager(&real_base);
        let id = config.rsi_session_id.unwrap();
        let (held, waiter) =
            SandboxExecutionScratch::claim_manager_root_for_test(&real_base, id).unwrap();
        let held = Arc::new(std::sync::Mutex::new(Some(held)));
        let held_for_worker = Arc::clone(&held);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        // #9047: run the single-threaded Tokio runtime on a child thread so the test thread acts as an external watchdog if prepare ever blocks on the claim.
        let worker = std::thread::spawn(move || {
            let _done = SignalOnDrop(Some(done_tx));
            let _dir = dir;
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async move {
                let store = Arc::new(store);
                let store_for_task = Arc::clone(&store);
                let alias_for_task = alias_base.clone();
                let task = tokio::spawn(async move {
                    prepare(
                        &store_for_task,
                        &mut config,
                        false,
                        WorkerFsIsolationMode::Enforce,
                        || Some(alias_for_task),
                    )
                    .await
                    .map(|()| config)
                });

                tokio::time::timeout(std::time::Duration::from_secs(5), waiter.wait_for_waiter())
                    .await
                    .expect("prepare must reach the contended canonical root fence before release");

                let (tx, rx) = tokio::sync::oneshot::channel();
                tokio::spawn(async move {
                    let _ = tx.send(());
                });
                tokio::time::timeout(std::time::Duration::from_secs(5), rx)
                    .await
                    .expect(
                        "the single-threaded runtime must stay responsive while prepare awaits the fence",
                    )
                    .unwrap();
                tokio::task::yield_now().await;
                assert!(
                    !task.is_finished(),
                    "prepare on a non-canonical base must wait for the canonical root claim"
                );

                held_for_worker
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
                let prepared = tokio::time::timeout(std::time::Duration::from_secs(5), task)
                    .await
                    .expect("prepare completes once the claim releases")
                    .unwrap()
                    .unwrap();
                assert_eq!(
                    prepared.working_dir,
                    Some(SandboxExecutionScratch::manager_root(&alias_base, id))
                );
            });
        });

        let timeout = std::time::Duration::from_secs(10);
        match done_rx.recv_timeout(timeout) {
            Ok(()) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                if let Err(payload) = worker.join() {
                    std::panic::resume_unwind(payload);
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                held.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
                let _ = done_rx.recv_timeout(std::time::Duration::from_secs(1));
                panic!(
                    "current_thread runtime stalled for {timeout:?} while manager root claim was held; prepare likely blocked the Tokio worker thread"
                );
            }
        }
    }
}
