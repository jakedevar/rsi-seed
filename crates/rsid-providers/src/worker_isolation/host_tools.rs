// #7697: the enforce fence of the host-side tools of the in-process loops (Harness, its OpenRouter and Bedrock routes, Local).

use std::ffi::OsString;
use std::future::Future;
use std::path::Path;

use rsi_common::worker_fs_isolation::{
    ExtraPath, HostAnchors, REASON_UNSUPPORTED, SessionFsPolicy, WorkerFsIsolationMode,
};
use rsid_leaf::worker_fs_isolation::host_tool::{HostToolFence, ScopedChildren};
use rsid_leaf::worker_fs_isolation::{host, landlock, state};

use super::{
    FenceProvider, InProcessRoute, anchors, ensure_recent_probe, extra_paths, helper_program,
    private_cargo_target, probe_refusal, refresh_sandbox_rolling, refuse, sandbox_facts,
    schedule_probe,
};
use crate::claude::LaunchConfig;
use crate::error::Result;

pub(super) fn fence_for(
    mode: WorkerFsIsolationMode,
    route: InProcessRoute,
    config: &LaunchConfig,
) -> Result<Option<HostToolFence>> {
    if mode == WorkerFsIsolationMode::Off {
        return Ok(None);
    }
    state::set_mode(mode);
    if mode == WorkerFsIsolationMode::Probe {
        schedule_probe("launch");
        return Ok(None);
    }
    if route != InProcessRoute::Local && config.exec_target.container().is_some() {
        return Ok(None);
    }
    let provider = FenceProvider::InProcess(route);
    if !cfg!(target_os = "linux") {
        return Err(refuse(
            provider,
            REASON_UNSUPPORTED,
            format!(
                "no worker filesystem fence for the {} route's host tools on {} yet",
                route.label(),
                std::env::consts::OS
            ),
        ));
    }
    if landlock::kernel_abi().unwrap_or(0) < 3 {
        return Err(refuse(
            provider,
            REASON_UNSUPPORTED,
            "the kernel has no Landlock ABI 3 or newer".into(),
        ));
    }
    let Some(sandbox) = sandbox_facts(config) else {
        return Err(refuse(
            provider,
            REASON_UNSUPPORTED,
            format!(
                "the {} launch has no working directory to confine its host tools to",
                route.label()
            ),
        ));
    };
    let Some(anchors) = anchors() else {
        return Err(refuse(
            provider,
            REASON_UNSUPPORTED,
            "no home directory to anchor the never-grantable list".into(),
        ));
    };
    let probe = ensure_recent_probe();
    if !probe.ok {
        return Err(probe_refusal(provider, &probe));
    }
    refresh_sandbox_rolling(config);
    enforce_in_process(
        route,
        config.rsi_session_id,
        config.rsi_socket.as_deref(),
        &anchors,
        &sandbox,
        &extra_paths(),
        ScopedChildren::ExecHelper(helper_program()),
    )
    .map(Some)
}

pub(crate) fn in_process_policy(
    socket: Option<&Path>,
    anchors: &HostAnchors,
    sandbox: &host::SandboxFsFacts,
    extra: &[ExtraPath],
) -> SessionFsPolicy {
    let socket = socket.map(Path::to_path_buf);
    let env = move |name: &str| -> Option<OsString> {
        let names_socket = name == rsi_common::identity::ENV_SOCKET
            || name == rsi_common::identity::ENV_DAEMON_SOCKET_PATH;
        match &socket {
            Some(socket) if names_socket => Some(socket.clone().into_os_string()),
            _ => rsi_common::identity::env_var_os(name),
        }
    };
    let mut host = host::gather_host(anchors, &env, None);
    host.provider_config_dir = None;
    host.provider_config_dir_shared = false;
    let launch = host::launch_inputs(&host, sandbox, &env, extra);
    SessionFsPolicy::for_session_build(
        &launch,
        anchors,
        rsid_core::build_volume::root().as_deref(),
        sandbox.cargo_target_dir.as_deref(),
    )
}

pub(crate) fn enforce_in_process(
    route: InProcessRoute,
    session: Option<uuid::Uuid>,
    socket: Option<&Path>,
    anchors: &HostAnchors,
    sandbox: &host::SandboxFsFacts,
    extra: &[ExtraPath],
    scoped: ScopedChildren,
) -> Result<HostToolFence> {
    let provider = FenceProvider::InProcess(route);
    private_cargo_target(provider, sandbox)?;
    let mut policy = in_process_policy(socket, anchors, sandbox, extra);
    if route == InProcessRoute::Local {
        policy.unix_sockets.clear();
    }
    if let Some(refused) = policy.required_refusal() {
        return Err(refuse(
            provider,
            REASON_UNSUPPORTED,
            format!(
                "the {} grant {} was refused: {}",
                refused.source,
                refused.path.display(),
                refused.reason
            ),
        ));
    }
    let grants = policy.grants.len();
    let fence = HostToolFence::new(policy, scoped)
        .map_err(|error| refuse(provider, REASON_UNSUPPORTED, error.to_string()))?;
    tracing::info!(
        ?session,
        route = route.label(),
        grants,
        "worker_fs_isolation fenced an in-process loop's host tools"
    );
    Ok(fence)
}

#[must_use]
pub fn unconfinable(error: impl std::fmt::Display) -> String {
    format!(
        "{REASON_UNSUPPORTED}: the worker filesystem fence could not confine this tool: {error}"
    )
}

/// # Errors
/// The confined thread or its runtime could not start; the tool did not run.
pub async fn run_confined_tool<F, Fut, T>(
    fence: &HostToolFence,
    make: F,
) -> std::result::Result<T, String>
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = T>,
    T: Send + 'static,
{
    fence
        .run_in_process(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|error| error.to_string())?;
            let value = runtime.block_on(make());
            runtime.shutdown_background();
            Ok::<T, String>(value)
        })
        .await
        .map_err(unconfinable)?
        .map_err(unconfinable)
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    pub(crate) struct FixtureHome {
        _dir: tempfile::TempDir,
        pub(crate) home: PathBuf,
        pub(crate) sandbox: PathBuf,
        pub(crate) anchors: HostAnchors,
    }

    pub(crate) fn fixture_home() -> FixtureHome {
        let dir = tempfile::Builder::new()
            .prefix("rsi-wfi-host-tools")
            .tempdir_in("/tmp")
            .or_else(|_| tempfile::tempdir())
            .unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let home = root.join("home");
        let sandbox = home.join(".rsi-seed/sandboxes/worker");
        std::fs::create_dir_all(home.join(".aws")).unwrap();
        std::fs::create_dir_all(sandbox.join(".rsi-tmp")).unwrap();
        std::fs::write(
            home.join(".npmrc"),
            "//registry.npmjs.org/:_authToken=npm-secret\n",
        )
        .unwrap();
        std::fs::write(
            home.join(".aws/credentials"),
            "aws_secret_access_key=aws-secret\n",
        )
        .unwrap();
        std::fs::write(sandbox.join("README.md"), "inside the sandbox\n").unwrap();
        let anchors = HostAnchors {
            home: home.clone(),
            data_dir: home.join(".rsi-seed"),
            sandbox_base: home.join(".rsi-seed/sandboxes"),
            xdg_runtime_dir: None,
            build_volume: None,
            target_pool_root: None,
            claude_config_dir: None,
            codex_home: None,
            daemon_state_dir: None,
        };
        FixtureHome {
            _dir: dir,
            home,
            sandbox,
            anchors,
        }
    }

    pub(crate) fn fixture_fence(fixture: &FixtureHome) -> HostToolFence {
        let sandbox = host::SandboxFsFacts {
            working_dir: fixture.sandbox.clone(),
            tmpdir: Some(fixture.sandbox.join(".rsi-tmp")),
            ..host::SandboxFsFacts::default()
        };
        let runner_dir =
            std::fs::canonicalize(rsi_common::manifest_dir!("/../rsid/tests/fixtures")).unwrap();
        enforce_in_process(
            InProcessRoute::Local,
            None,
            None,
            &fixture.anchors,
            &sandbox,
            &[ExtraPath {
                path: runner_dir.to_string_lossy().into_owned(),
                access: rsi_common::worker_fs_isolation::FsAccess::Ro,
            }],
            ScopedChildren::PreExec,
        )
        .unwrap()
    }

    fn landlock_ready() -> bool {
        landlock::kernel_abi().unwrap_or(0) >= 3
    }

    #[test]
    fn private_tmp_refuses_a_planted_mount_source() {
        if !landlock_ready() {
            return;
        }
        let fixture = fixture_home();
        let scratch = fixture.sandbox.join(".rsi-tmp");
        std::os::unix::fs::symlink(&fixture.home, scratch.join("tmp")).unwrap();
        let sandbox = host::SandboxFsFacts {
            working_dir: fixture.sandbox.clone(),
            tmpdir: Some(scratch),
            ..Default::default()
        };
        let error = enforce_in_process(
            InProcessRoute::Harness,
            Some(uuid::Uuid::new_v4()),
            None,
            &fixture.anchors,
            &sandbox,
            &[],
            ScopedChildren::PreExec,
        )
        .expect_err("the mount must never follow a session's link");
        assert!(error.to_string().contains(".rsi-tmp/tmp"), "{error}");
    }

    #[test]
    fn the_in_process_policy_grants_the_sandbox_and_never_the_credential_files() {
        let fixture = fixture_home();
        let policy = in_process_policy(
            None,
            &fixture.anchors,
            &host::SandboxFsFacts {
                working_dir: fixture.sandbox.clone(),
                ..host::SandboxFsFacts::default()
            },
            &[],
        );
        assert!(policy.allows(
            &fixture.sandbox.join("README.md"),
            rsi_common::worker_fs_isolation::FsAccess::Rw
        ));
        for secret in [".npmrc", ".aws/credentials"] {
            assert!(
                !policy.allows(
                    &fixture.home.join(secret),
                    rsi_common::worker_fs_isolation::FsAccess::Ro
                ),
                "{secret}"
            );
        }
        assert!(policy.required_refusal().is_none());
    }

    #[tokio::test]
    async fn a_confined_local_tool_reads_and_writes_the_sandbox_and_no_credential_file() {
        if !landlock_ready() {
            return;
        }
        let fixture = fixture_home();
        let fence = fixture_fence(&fixture);
        let (home, sandbox) = (fixture.home.clone(), fixture.sandbox.clone());
        let (npmrc, aws, inside, wrote) = run_confined_tool(&fence, move || async move {
            let npmrc = tokio::fs::read(home.join(".npmrc"))
                .await
                .map_err(|e| e.kind());
            let aws = tokio::fs::read(home.join(".aws/credentials"))
                .await
                .map_err(|e| e.kind());
            let inside = tokio::fs::read_to_string(sandbox.join("README.md"))
                .await
                .map_err(|e| e.kind());
            let wrote = tokio::fs::write(sandbox.join("made.txt"), "made\n")
                .await
                .map_err(|e| e.kind());
            (npmrc, aws, inside, wrote)
        })
        .await
        .unwrap();
        assert_eq!(npmrc, Err(std::io::ErrorKind::PermissionDenied));
        assert_eq!(aws, Err(std::io::ErrorKind::PermissionDenied));
        assert_eq!(inside.as_deref(), Ok("inside the sandbox\n"));
        assert_eq!(wrote, Ok(()));
        assert_eq!(
            std::fs::read_to_string(fixture.sandbox.join("made.txt")).unwrap(),
            "made\n"
        );
    }

    #[test]
    fn a_local_fence_grants_no_daemon_socket_and_a_harness_fence_keeps_it() {
        if !landlock_ready() {
            return;
        }
        let fixture = fixture_home();
        let socket = fixture.home.join(".rsi-seed/daemon.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let sandbox = host::SandboxFsFacts {
            working_dir: fixture.sandbox.clone(),
            ..host::SandboxFsFacts::default()
        };
        let fence = |route| {
            enforce_in_process(
                route,
                None,
                Some(&socket),
                &fixture.anchors,
                &sandbox,
                &[],
                ScopedChildren::PreExec,
            )
            .unwrap()
        };
        let local = fence(InProcessRoute::Local);
        assert_eq!(local.children_policy().unix_sockets, Vec::new());
        let harness = fence(InProcessRoute::Harness);
        assert!(
            harness
                .children_policy()
                .unix_sockets
                .iter()
                .any(|grant| grant.path == socket),
            "{:?}",
            harness.children_policy().unix_sockets
        );
    }

    #[test]
    fn an_enforced_launch_gives_an_already_seeded_target_private_copies_8898() {
        use std::os::unix::fs::MetadataExt;
        if !landlock_ready() {
            return;
        }
        let fixture = fixture_home();
        let target = fixture.sandbox.join("target");
        std::fs::create_dir_all(target.join("debug")).unwrap();
        let pool = fixture.home.join("pool.rlib");
        std::fs::write(&pool, "pool library").unwrap();
        let seeded = target.join("debug/libfoo.rlib");
        std::fs::hard_link(&pool, &seeded).unwrap();
        enforce_in_process(
            InProcessRoute::Harness,
            None,
            None,
            &fixture.anchors,
            &host::SandboxFsFacts {
                working_dir: fixture.sandbox.clone(),
                cargo_target_dir: Some(target),
                ..host::SandboxFsFacts::default()
            },
            &[],
            ScopedChildren::PreExec,
        )
        .unwrap();
        assert_ne!(
            std::fs::metadata(&seeded).unwrap().ino(),
            std::fs::metadata(&pool).unwrap().ino()
        );
        std::fs::write(&seeded, "rewritten by the worker").unwrap();
        assert_eq!(std::fs::read_to_string(&pool).unwrap(), "pool library");
    }

    #[tokio::test]
    async fn a_confined_tool_child_cannot_open_credential_files() {
        if !landlock_ready() {
            return;
        }
        let fixture = fixture_home();
        let fence = fixture_fence(&fixture);
        let mut command = tokio::process::Command::new("/bin/sh");
        fence.confine_unscoped(&mut command).unwrap();
        command
            .arg("-c")
            .arg(r#"! cat "$1/.npmrc" 2>/dev/null && ! cat "$1/.aws/credentials" 2>/dev/null && cat "$2/README.md" >/dev/null && echo child > "$2/child.txt""#)
            .arg("probe")
            .arg(&fixture.home)
            .arg(&fixture.sandbox);
        let status = command.status().await.unwrap();
        assert!(status.success(), "{status}");
        assert_eq!(
            std::fs::read_to_string(fixture.sandbox.join("child.txt")).unwrap(),
            "child\n"
        );
        assert!(Path::new(&fixture.home.join(".npmrc")).is_file());
    }
}
