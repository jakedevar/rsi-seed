// #7697: the fence of the host-side tools of an in-process loop (Harness, Local), built once per launch.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rsi_common::worker_fs_isolation::SessionFsPolicy;

use crate::landlock::{FenceError, HELPER_FLAG, HELPER_RULESET_FD, LandlockFence};

// #7697: a confined thread shares the daemon's memory, so its policy never reaches /proc/thread-self.
pub const IN_PROCESS_WITHHELD: [&str; 2] = ["/proc", "/sys"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopedChildren {
    ExecHelper(PathBuf),
    PreExec,
}

#[derive(Clone)]
pub struct HostToolFence(Arc<Inner>);

struct Inner {
    children: SessionFsPolicy,
    in_process: SessionFsPolicy,
    scoped: ScopedChildren,
    #[cfg(target_os = "linux")]
    tmp: Option<Arc<std::fs::File>>,
}

impl std::fmt::Debug for HostToolFence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostToolFence")
            .field("grants", &self.0.children.grants.len())
            .field("scoped", &self.0.scoped)
            .finish()
    }
}

impl HostToolFence {
    /// # Errors
    /// Either ruleset cannot be built on this host.
    pub fn new(children: SessionFsPolicy, scoped: ScopedChildren) -> Result<Self, FenceError> {
        let mut in_process = children.clone();
        in_process.grants.retain(|grant| {
            !IN_PROCESS_WITHHELD
                .iter()
                .any(|withheld| grant.path == Path::new(withheld))
        });
        in_process.unix_sockets.clear();
        let child =
            LandlockFence::for_session(&children, crate::landlock::SessionProcess::Provider)?;
        #[cfg(not(target_os = "linux"))]
        drop(child);
        LandlockFence::from_policy(&in_process)?;
        Ok(Self(Arc::new(Inner {
            #[cfg(target_os = "linux")]
            tmp: child.tmp(),
            children,
            in_process,
            scoped,
        })))
    }

    fn child_fence(&self) -> Result<LandlockFence, FenceError> {
        let fence = LandlockFence::from_policy(&self.0.children)?;
        #[cfg(target_os = "linux")]
        let fence = fence.with_tmp(self.0.tmp.clone())?;
        Ok(fence)
    }

    #[must_use]
    pub fn children_policy(&self) -> &SessionFsPolicy {
        &self.0.children
    }

    #[must_use]
    pub fn in_process_policy(&self) -> &SessionFsPolicy {
        &self.0.in_process
    }

    /// # Errors
    /// The ruleset cannot be built now (a grant was replaced by a symlink).
    pub fn scoped_program(&self, program: &OsStr) -> Result<ScopedProgram, FenceError> {
        Ok(ScopedProgram {
            fence: self.child_fence()?,
            program: program.to_owned(),
            helper: match &self.0.scoped {
                ScopedChildren::ExecHelper(helper) => Some(helper.clone()),
                ScopedChildren::PreExec => None,
            },
        })
    }

    /// # Errors
    /// The ruleset cannot be built now (a grant was replaced by a symlink).
    #[cfg(not(target_os = "macos"))]
    pub fn confine_unscoped(
        &self,
        command: &mut tokio::process::Command,
    ) -> Result<(), FenceError> {
        self.child_fence()?.confine_tokio(command);
        command.env_remove("SSH_AUTH_SOCK");
        Ok(())
    }

    /// # Errors
    /// The ruleset cannot be built or installed, or the thread ended without a result.
    pub async fn run_in_process<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, FenceError> {
        let fence = LandlockFence::from_policy(&self.0.in_process)?;
        let receiver = fence.run_on_confined_thread(work).map_err(|error| {
            FenceError::Construction(format!("cannot start a confined tool thread: {error}"))
        })?;
        match receiver.await {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(error)) => Err(FenceError::Construction(format!(
                "cannot confine the tool thread: {error}"
            ))),
            Err(_) => Err(FenceError::Construction(
                "the confined tool thread ended without a result".into(),
            )),
        }
    }
}

pub struct ScopedProgram {
    fence: LandlockFence,
    program: OsString,
    helper: Option<PathBuf>,
}

impl ScopedProgram {
    #[must_use]
    pub fn program(&self) -> &OsStr {
        self.helper
            .as_deref()
            .map_or(self.program.as_os_str(), Path::as_os_str)
    }

    // #7697: call it right after the scope's `--` and the program, before the program's own arguments.
    pub fn finish(&self, command: &mut tokio::process::Command) {
        if self.helper.is_some() {
            command.arg(HELPER_FLAG).arg(HELPER_RULESET_FD.to_string());
            self.fence.hand_to_exec_helper(command);
            command.arg("--").arg(&self.program);
        } else {
            #[cfg(not(target_os = "macos"))]
            self.fence.confine_tokio(command);
            #[cfg(target_os = "macos")]
            {
                // #1616: the fresh macOS scope has only a process group, before arguments, environment and I/O.
                *command = self.fence.tokio_command(&self.program);
                command.process_group(0);
            }
        }
        command.env_remove("SSH_AUTH_SOCK");
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use rsi_common::worker_fs_isolation::{FsAccess, FsGrant};

    fn grant(path: &Path, access: FsAccess, source: &str) -> FsGrant {
        FsGrant {
            path: path.to_path_buf(),
            access,
            source: source.into(),
        }
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        home: PathBuf,
        sandbox: PathBuf,
        policy: SessionFsPolicy,
    }

    fn fixture() -> Fixture {
        fixture_at(tempfile::tempdir().unwrap())
    }

    fn fixture_at(dir: tempfile::TempDir) -> Fixture {
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let (home, sandbox) = (
            root.join("home"),
            root.join("home/.rsi/sandboxes")
                .join(uuid::Uuid::new_v4().to_string()),
        );
        std::fs::create_dir_all(home.join(".aws")).unwrap();
        std::fs::create_dir_all(&sandbox).unwrap();
        std::fs::write(home.join(".npmrc"), "//registry/:_authToken=npm-secret\n").unwrap();
        std::fs::write(home.join(".aws/credentials"), "aws_secret_access_key=x\n").unwrap();
        std::fs::write(sandbox.join("README"), "inside\n").unwrap();
        let mut grants: Vec<FsGrant> = ["/usr", "/bin", "/lib", "/lib64", "/etc", "/proc"]
            .iter()
            .map(|path| grant(Path::new(path), FsAccess::Ro, "system"))
            .collect();
        grants.push(grant(Path::new("/dev/null"), FsAccess::Rw, "system"));
        grants.push(grant(&sandbox, FsAccess::Rw, "sandbox"));
        Fixture {
            _dir: dir,
            home,
            sandbox,
            policy: SessionFsPolicy {
                grants,
                ..SessionFsPolicy::default()
            },
        }
    }

    fn landlock_ready() -> bool {
        crate::landlock::kernel_abi().unwrap_or(0) >= 3
    }

    #[test]
    fn a_session_refuses_a_redirected_tmp_before_starting_any_child() {
        if !landlock_ready() {
            return;
        }
        let fixture = fixture_at(
            tempfile::tempdir_in(if std::env::temp_dir().starts_with("/tmp") {
                "/var/tmp".into()
            } else {
                std::env::temp_dir()
            })
            .unwrap(),
        );
        crate::landlock::install_session_tmp(fixture.sandbox.parent().unwrap(), &fixture.home)
            .unwrap();
        let scratch = fixture.sandbox.join(".rsi-tmp");
        std::fs::create_dir(&scratch).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&scratch, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::os::unix::fs::symlink(&fixture.home, scratch.join("tmp")).unwrap();
        let mut policy = fixture.policy;
        let result = HostToolFence::new(policy.clone(), ScopedChildren::PreExec);
        assert!(
            matches!(result, Err(FenceError::Construction(ref message)) if message.contains("tmp")),
            "{result:?}"
        );

        // Even when another required grant fails closed, record the conflict
        // before opening any of those paths to build the ruleset.
        policy
            .grants
            .push(grant(&scratch.join("tmp"), FsAccess::Ro, "extra"));
        policy
            .grants
            .push(grant(Path::new("/tmp/tool"), FsAccess::Ro, "tool"));
        assert!(HostToolFence::new(policy, ScopedChildren::PreExec).is_err());
        assert_eq!(
            crate::landlock::skipped_tmp(&fixture.sandbox).as_deref(),
            Some("tool needs /tmp/tool")
        );
    }

    #[tokio::test]
    async fn a_confined_thread_reads_and_writes_its_sandbox_and_no_credential_file() {
        if !landlock_ready() {
            return;
        }
        let fixture = fixture();
        let fence = HostToolFence::new(fixture.policy.clone(), ScopedChildren::PreExec).unwrap();
        assert!(
            fence
                .in_process_policy()
                .grants
                .iter()
                .all(|grant| grant.path != Path::new("/proc"))
        );
        let (home, sandbox) = (fixture.home.clone(), fixture.sandbox.clone());
        let outcome = fence
            .run_in_process(move || {
                let npmrc = std::fs::read(home.join(".npmrc")).map_err(|error| error.kind());
                let aws =
                    std::fs::read(home.join(".aws/credentials")).map_err(|error| error.kind());
                let environ =
                    std::fs::read("/proc/thread-self/environ").map_err(|error| error.kind());
                let inside = std::fs::read_to_string(sandbox.join("README")).unwrap();
                std::fs::write(sandbox.join("made"), "made\n").unwrap();
                (npmrc, aws, environ, inside)
            })
            .await
            .unwrap();
        assert_eq!(outcome.0, Err(std::io::ErrorKind::PermissionDenied));
        assert_eq!(outcome.1, Err(std::io::ErrorKind::PermissionDenied));
        assert_eq!(outcome.2, Err(std::io::ErrorKind::PermissionDenied));
        assert_eq!(outcome.3, "inside\n");
        assert_eq!(
            std::fs::read_to_string(fixture.sandbox.join("made")).unwrap(),
            "made\n"
        );
        assert_eq!(
            std::fs::read_to_string(fixture.home.join(".npmrc")).unwrap(),
            "//registry/:_authToken=npm-secret\n"
        );
    }

    #[tokio::test]
    async fn fenced_shell_drops_the_agent_and_keeps_git_ssh_settings() {
        if !landlock_ready() {
            return;
        }
        let fixture = fixture();
        let fence = HostToolFence::new(fixture.policy.clone(), ScopedChildren::PreExec).unwrap();
        let mut command = tokio::process::Command::new("/bin/sh");
        command
            .env("SSH_AUTH_SOCK", "/tmp/agent")
            .env("GIT_SSH_COMMAND", "custom ssh");
        fence.confine_unscoped(&mut command).unwrap();
        let status = command
            .args([
                "-c",
                r#"test -z "${SSH_AUTH_SOCK+x}" && test "$GIT_SSH_COMMAND" = "custom ssh""#,
            ])
            .status()
            .await
            .unwrap();
        assert!(status.success(), "{status}");
    }

    #[tokio::test]
    async fn a_confined_child_cannot_open_credential_files_and_keeps_its_sandbox() {
        if !landlock_ready() {
            return;
        }
        let fixture = fixture();
        let fence = HostToolFence::new(fixture.policy.clone(), ScopedChildren::PreExec).unwrap();
        let mut command = tokio::process::Command::new("/bin/sh");
        fence.confine_unscoped(&mut command).unwrap();
        command
            .arg("-c")
            .arg(r#"! cat "$1/.npmrc" 2>/dev/null && ! cat "$1/.aws/credentials" 2>/dev/null && cat "$2/README" >/dev/null && echo child > "$2/child""#)
            .arg("probe")
            .arg(&fixture.home)
            .arg(&fixture.sandbox);
        let status = command.status().await.unwrap();
        assert!(status.success(), "{status}");
        assert_eq!(
            std::fs::read_to_string(fixture.sandbox.join("child")).unwrap(),
            "child\n"
        );
    }

    #[test]
    fn a_scoped_program_runs_behind_the_exec_helper() {
        if !landlock_ready() {
            return;
        }
        let fixture = fixture();
        let helper = PathBuf::from("/proc/1/exe");
        let fence =
            HostToolFence::new(fixture.policy, ScopedChildren::ExecHelper(helper.clone())).unwrap();
        let program = fence.scoped_program(OsStr::new("bash")).unwrap();
        assert_eq!(program.program(), helper.as_os_str());
        let mut command = tokio::process::Command::new("/usr/bin/systemd-run");
        command
            .args(["--user", "--scope", "--"])
            .arg(program.program());
        program.finish(&mut command);
        command.args(["-c", "true"]);
        let args: Vec<_> = command.as_std().get_args().collect();
        assert_eq!(
            args,
            [
                "--user",
                "--scope",
                "--",
                "/proc/1/exe",
                HELPER_FLAG,
                "200",
                "--",
                "bash",
                "-c",
                "true"
            ]
            .map(OsStr::new)
        );
    }
}
