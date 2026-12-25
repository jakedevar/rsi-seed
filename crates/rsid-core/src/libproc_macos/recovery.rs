//! Read-only recovery admission on Darwin. Darwin has no pidfd signal
//! primitive: an owned survivor or a process linked to the cohort whose
//! environment cannot be read holds recovery. Nothing here signals a PID,
//! including one replaced during inspection.
//!
//! The decision (which process holds, which is unrelated, which is gone) and
//! its exclusion rule live in [`crate::cohort_recovery`], which every platform
//! tests; this module reads the process table through libproc for it.

use super::{
    credentials, executable, exited, list_pids, procargs_environment, process_arguments,
    process_snapshot, working_directory,
};
use crate::cohort_recovery::{
    CohortScope, Owner, ProcessIdentity, ProcessTable, Seen, held, prove_absent_in,
};
use crate::error::{DaemonError, Result};
use nix::libc;
use std::path::PathBuf;
use std::time::{Duration, Instant};

pub use crate::cohort_recovery::EnvironmentRead;

const ENVIRONMENT_READ_ATTEMPTS: usize = 4;
const ENVIRONMENT_READ_BACKOFF: Duration = Duration::from_millis(10);
const ENVIRONMENT_MAX_BYTES: usize = 2 * 1024 * 1024;

pub fn read_environment_classified(pid: libc::pid_t) -> Result<EnvironmentRead> {
    read_environment_with(
        pid,
        || process_arguments(pid, ENVIRONMENT_MAX_BYTES),
        || super::process_start(pid).map(|start| !start.zombie),
    )
}

fn read_environment_with(
    pid: libc::pid_t,
    mut read: impl FnMut() -> std::result::Result<Vec<u8>, i32>,
    mut live: impl FnMut() -> std::result::Result<bool, i32>,
) -> Result<EnvironmentRead> {
    let mut attempt = 1;
    loop {
        let code = match read() {
            Ok(record) => {
                return procargs_environment(&record)
                    .map(EnvironmentRead::Shown)
                    .ok_or_else(|| {
                        DaemonError::Process(format!(
                            "startup provider argument record is malformed for pid {pid}"
                        ))
                    });
            }
            Err(code) if exited(code) => return Ok(EnvironmentRead::Gone),
            Err(code) if code == libc::EPERM || code == libc::EINVAL => {
                return Ok(EnvironmentRead::Withheld);
            }
            Err(code) => code,
        };
        match live() {
            Ok(false) => return Ok(EnvironmentRead::Gone),
            Err(gone) if exited(gone) => return Ok(EnvironmentRead::Gone),
            Ok(true) | Err(_) => {}
        }
        if attempt >= ENVIRONMENT_READ_ATTEMPTS {
            return Err(DaemonError::Process(format!(
                "startup provider environment read failed for pid {pid}: errno {code}"
            )));
        }
        attempt += 1;
        std::thread::sleep(ENVIRONMENT_READ_BACKOFF);
    }
}

/// The libproc view of the process table.
struct Libproc;

impl ProcessTable for Libproc {
    fn inventory(&mut self) -> Result<Vec<i32>> {
        list_pids().ok_or_else(|| held("process inventory unavailable"))
    }

    fn owner(&mut self, pid: i32) -> Seen<Owner> {
        match credentials(pid) {
            Ok(owner) => Seen::Live(Owner {
                uid: owner.uid,
                zombie: owner.zombie,
            }),
            Err(code) if exited(code) => Seen::Gone,
            Err(code) => Seen::Failed(code),
        }
    }

    fn identity(&mut self, pid: i32) -> Seen<ProcessIdentity> {
        match process_snapshot(pid) {
            Ok(snapshot) => Seen::Live(ProcessIdentity {
                uid: snapshot.uid,
                started_micros: snapshot.started_micros,
                zombie: snapshot.zombie,
                ppid: snapshot.ppid,
                pgid: snapshot.pgid,
            }),
            Err(code) if exited(code) => Seen::Gone,
            Err(code) => Seen::Failed(code),
        }
    }

    fn environment(&mut self, pid: i32) -> Result<EnvironmentRead> {
        read_environment_classified(pid)
    }

    fn working_directory(&mut self, pid: i32) -> Option<PathBuf> {
        working_directory(pid).ok().map(|cwd| cwd.path)
    }

    /// An unreadable path is reported as such rather than guessed.
    fn executable(&mut self, pid: i32) -> String {
        match executable(pid) {
            Ok(Some(path)) => path.display().to_string(),
            Ok(None) | Err(_) => "executable unreadable".to_string(),
        }
    }
}

/// Two complete empty inventories, within ten seconds, under the exclusion
/// rule of [`crate::cohort_recovery`]: a process of another user, a zombie, a
/// process that predates `scope`, and an unreadable process linked to nothing
/// of `scope` are not this cohort's and never hold. `owned` authenticates each
/// readable environment against the caller's exact daemon/session scope; an
/// owned process holds whatever its lineage. Identity changes and permission
/// failures hold rather than skip a PID.
pub fn prove_absent(
    scope: &CohortScope,
    owned: impl FnMut(i32, &[u8], Instant) -> Result<bool>,
) -> Result<usize> {
    let deadline = Instant::now() + Duration::from_secs(10);
    prove_absent_in(
        &mut Libproc,
        nix::unistd::geteuid().as_raw(),
        std::process::id() as i32,
        deadline,
        scope,
        owned,
    )
    .map_err(held)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cohort_recovery::{Inspection, inspect_process};

    #[test]
    fn an_unexplained_environment_failure_is_retried_then_fails_closed() {
        let mut record = 1i32.to_ne_bytes().to_vec();
        record.extend_from_slice(b"/opt/tool\0\0tool\0A=b\0\0");
        // Recovers after transient EIO.
        let mut failures = 2;
        let read = || {
            if failures > 0 {
                failures -= 1;
                Err(libc::EIO)
            } else {
                Ok(record.clone())
            }
        };
        assert_eq!(
            read_environment_with(7, read, || Ok(true)).expect("recovered"),
            EnvironmentRead::Shown(b"A=b\0".to_vec())
        );
        // A process that exits or turns zombie meanwhile holds nothing.
        assert_eq!(
            read_environment_with(7, || Err(libc::EIO), || Ok(false)).expect("zombie"),
            EnvironmentRead::Gone
        );
        assert_eq!(
            read_environment_with(7, || Err(libc::EIO), || Err(libc::ESRCH)).expect("gone"),
            EnvironmentRead::Gone
        );
        // Withheld or exited: unproven, no retry. Only a withheld one is
        // reported as an unproven survivor (#149).
        for (code, expected) in [
            (libc::EPERM, EnvironmentRead::Withheld),
            (libc::EINVAL, EnvironmentRead::Withheld),
            (libc::ESRCH, EnvironmentRead::Gone),
        ] {
            let mut reads = 0;
            let result = read_environment_with(
                7,
                || {
                    reads += 1;
                    Err(code)
                },
                || Ok(true),
            );
            assert_eq!(result.expect("unproven"), expected);
            assert_eq!(reads, 1);
        }
        // A live process that stays unreadable fails closed after the bound.
        let mut reads = 0;
        let error = read_environment_with(
            7,
            || {
                reads += 1;
                Err(libc::EIO)
            },
            || Ok(true),
        )
        .expect_err("fails closed");
        assert_eq!(reads, ENVIRONMENT_READ_ATTEMPTS);
        assert!(error.to_string().contains("errno 5"), "{error}");
        // A malformed record is never skipped.
        assert!(read_environment_with(7, || Ok(vec![1]), || Ok(true)).is_err());
    }

    #[test]
    fn recovery_survivor_fixture() {
        if rsi_common::identity::env_var_os("SEED_TEST_RECOVERY_FIXTURE").is_some() {
            std::thread::sleep(Duration::from_secs(120));
        }
    }

    #[test]
    fn controlled_native_inventory_identifies_the_survivor_amid_unrelated_unreadable_processes() {
        struct Owned(Option<std::process::Child>);
        impl Drop for Owned {
            fn drop(&mut self) {
                if let Some(mut child) = self.0.take() {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
        }
        let marker = uuid::Uuid::new_v4().to_string();
        let mut owned = Owned(Some(
            std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "libproc_macos::recovery::tests::recovery_survivor_fixture",
                ])
                .env("SEED_TEST_RECOVERY_FIXTURE", &marker)
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap(),
        ));
        // A platform binary: the kernel withholds its environment.
        let unrelated = Owned(Some(
            std::process::Command::new("/bin/sleep")
                .arg("120")
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap(),
        ));
        let owned_pid = owned.0.as_ref().unwrap().id() as i32;
        let unrelated_pid = unrelated.0.as_ref().unwrap().id() as i32;
        let stamp = format!("SEED_TEST_RECOVERY_FIXTURE={marker}");
        let authenticate = |_: i32, environment: &[u8], _: Instant| {
            Ok(environment
                .split(|byte| *byte == 0)
                .any(|part| part == stamp.as_bytes()))
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        let me = nix::unistd::geteuid().as_raw();
        let scope = CohortScope::default();
        let admit = |pids: Vec<i32>| {
            struct Listed(Vec<i32>);
            impl ProcessTable for Listed {
                fn inventory(&mut self) -> Result<Vec<i32>> {
                    Ok(self.0.clone())
                }
                fn owner(&mut self, pid: i32) -> Seen<Owner> {
                    Libproc.owner(pid)
                }
                fn identity(&mut self, pid: i32) -> Seen<ProcessIdentity> {
                    Libproc.identity(pid)
                }
                fn environment(&mut self, pid: i32) -> Result<EnvironmentRead> {
                    Libproc.environment(pid)
                }
                fn working_directory(&mut self, pid: i32) -> Option<PathBuf> {
                    Libproc.working_directory(pid)
                }
                fn executable(&mut self, pid: i32) -> String {
                    Libproc.executable(pid)
                }
            }
            prove_absent_in(&mut Listed(pids), me, 0, deadline, &scope, authenticate)
        };
        let error = admit(vec![unrelated_pid, owned_pid]).unwrap_err();
        assert!(
            error
                .to_string()
                .contains(&format!("owned process {owned_pid} is still live")),
            "{error}"
        );
        assert!(owned.0.as_mut().unwrap().try_wait().unwrap().is_none());
        let mut child = owned.0.take().unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        // The unrelated unreadable process is linked to no cohort, so it no
        // longer holds once the selected provider is gone.
        assert_eq!(admit(vec![unrelated_pid, owned_pid]).unwrap(), 0);
        assert!(matches!(
            inspect_process(&mut Libproc, owned_pid, deadline, &scope),
            Ok(Inspection::Absent)
        ));
        // An unreadable process linked to the cohort by its own launch record
        // holds, and the refusal names its executable.
        let linked = CohortScope {
            anchors: vec![crate::cohort_recovery::Anchor::unbound(unrelated_pid)],
            ..CohortScope::default()
        };
        let error = inspect_process(&mut Libproc, unrelated_pid, deadline, &linked).unwrap_err();
        assert!(error.to_string().contains("sleep"), "{error}");
    }
}
