//! The same inspection runs for baseline identities, additions and changes.
use super::{Withheld, refused};
use rsid_core::error::Result;
use rsid_core::libproc_macos::recovery::EnvironmentRead;
use rsid_core::libproc_macos::{Credentials, ProcessStart, exited};
use std::path::PathBuf;

pub(super) fn observe(
    pid: i32,
    mut owner: impl FnMut() -> std::result::Result<Credentials, i32>,
    mut identity: impl FnMut() -> std::result::Result<ProcessStart, i32>,
    environment: impl FnOnce() -> Result<EnvironmentRead>,
    paths: impl FnOnce() -> (Option<PathBuf>, Option<PathBuf>),
    mut authenticate: impl FnMut(&[u8]) -> Result<()>,
) -> Result<Option<Withheld>> {
    let credentials = match owner() {
        Ok(owner) if owner.zombie || owner.uid != nix::unistd::geteuid().as_raw() => {
            return Ok(None);
        }
        Ok(owner) => owner,
        Err(code) if exited(code) => return Ok(None),
        Err(code) => {
            return Err(refused(format!(
                "unknown credentials pid {pid}: errno {code}"
            )));
        }
    };
    let before = match identity() {
        Ok(start) if start.zombie => return Ok(None),
        Ok(start) => start,
        Err(code) if exited(code) => return Ok(None),
        Err(code) => return Err(refused(format!("unknown identity pid {pid}: errno {code}"))),
    };
    let environment = environment();
    let (cwd, executable) = paths();
    match identity() {
        Err(code) if exited(code) => return Ok(None),
        Ok(after) if after.zombie => return Ok(None),
        Ok(after) if before == after && before.uid == credentials.uid => {}
        _ => return Err(refused(format!("identity changed or unproven pid {pid}"))),
    }
    match owner() {
        Err(code) if exited(code) => return Ok(None),
        Ok(owner) if owner.zombie => return Ok(None),
        Ok(owner) if owner == credentials => {}
        _ => {
            return Err(refused(format!(
                "credentials changed or unproven pid {pid}"
            )));
        }
    }
    if let EnvironmentRead::Shown(environment) = environment? {
        if !environment.is_empty() {
            authenticate(&environment)?;
        }
    }
    Ok(Some(Withheld {
        pid,
        start_time_micros: before.started_micros,
        executable,
        cwd: cwd.ok_or_else(|| refused(format!("unknown cwd pid {pid}")))?,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owner() -> std::result::Result<Credentials, i32> {
        Ok(Credentials {
            uid: nix::unistd::geteuid().as_raw(),
            ruid: nix::unistd::geteuid().as_raw(),
            zombie: false,
        })
    }
    fn identity() -> std::result::Result<ProcessStart, i32> {
        Ok(ProcessStart {
            uid: nix::unistd::geteuid().as_raw(),
            started_micros: 100,
            zombie: false,
        })
    }

    #[test]
    fn persistent_unknown_credentials_and_identity_refuse_without_false_exit() {
        for code in [nix::libc::EPERM, nix::libc::EACCES, nix::libc::EIO] {
            let error = observe(
                7,
                || Err(code),
                identity,
                || Ok(EnvironmentRead::Withheld),
                || (None, None),
                |_| Ok(()),
            )
            .unwrap_err();
            assert!(error.to_string().contains("unknown credentials"));
            let error = observe(
                7,
                owner,
                || Err(code),
                || Ok(EnvironmentRead::Withheld),
                || (None, None),
                |_| Ok(()),
            )
            .unwrap_err();
            assert!(error.to_string().contains("unknown identity"));
        }
    }

    #[test]
    fn read_failures_require_positive_exit_evidence_and_pid_reuse_refuses_within_scan() {
        for after in [
            Err(nix::libc::ESRCH),
            Ok(ProcessStart {
                zombie: true,
                ..identity().unwrap()
            }),
        ] {
            let mut calls = 0;
            assert_eq!(
                observe(
                    7,
                    owner,
                    || {
                        calls += 1;
                        if calls == 1 { identity() } else { after }
                    },
                    || Err(refused("read error")),
                    || (None, None),
                    |_| Ok(())
                )
                .unwrap(),
                None
            );
        }
        for after in [
            Err(nix::libc::EPERM),
            Ok(ProcessStart {
                started_micros: 101,
                ..identity().unwrap()
            }),
        ] {
            let mut calls = 0;
            let error = observe(
                7,
                owner,
                || {
                    calls += 1;
                    if calls == 1 { identity() } else { after }
                },
                || Ok(EnvironmentRead::Gone),
                || (None, None),
                |_| Ok(()),
            )
            .unwrap_err();
            assert!(error.to_string().contains("identity changed or unproven"));
        }
        // An environment 'Gone' with a live identity is an attested unknown,
        // never a claimed exit; unreadable cwd still refuses.
        let error = observe(
            7,
            owner,
            identity,
            || Ok(EnvironmentRead::Gone),
            || (None, None),
            |_| Ok(()),
        )
        .unwrap_err();
        assert!(error.to_string().contains("unknown cwd"));
        let observed = observe(
            7,
            owner,
            identity,
            || Ok(EnvironmentRead::Gone),
            || (Some("/".into()), None),
            |_| Ok(()),
        )
        .unwrap()
        .unwrap();
        assert_eq!(observed.start_time_micros, 100);
    }
}
