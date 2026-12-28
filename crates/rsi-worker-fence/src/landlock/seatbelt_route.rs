use std::path::{Path, PathBuf};

use nix::libc;
use rsi_common::worker_fs_isolation::{
    FsAccess, FsGrant, NeverGrantRule, SessionFsPolicy, canonical_prefix,
};

use super::object_stores::{bound_object_store, reserved_object_stores};
use super::{FenceError, PathRule, WriteRights};
use crate::sbpl::Protected;
use crate::seatbelt::{SeatbeltFence, already_confined, validate_literal_read_dir};

unsafe extern "C" {
    fn sandbox_check(
        pid: libc::pid_t,
        operation: *const libc::c_char,
        filter_type: libc::c_int,
        ...
    ) -> libc::c_int;
}

// #1618: post-application check valid only inside a child already running under a fork-denying Seatbelt profile.
#[must_use]
pub(crate) fn forks_denied() -> bool {
    // SAFETY: a read-only query of this process's own sandbox state with a static, NUL-terminated operation name and no filter argument.
    already_confined() && unsafe { sandbox_check(libc::getpid(), c"process-fork".as_ptr(), 0) == 1 }
}

pub(super) fn from_policy(policy: &SessionFsPolicy) -> Result<SeatbeltFence, FenceError> {
    let mut policy = policy.clone();
    let mut protected = Protected::default();
    if let Some(base) = reserved_object_stores() {
        let objects = bound_object_store(&policy)?;
        store_rules(base, objects.as_deref(), &mut policy.grants, &mut protected)?;
    }
    SeatbeltFence::from_policy(&policy, &protected)
}

// #1613: Landlock's object_stores rules as profile inputs: no ordinary grant reaches the reserved stores, the bound store alone is read-only.
pub(super) fn store_rules(
    base: &Path,
    objects: Option<&Path>,
    grants: &mut Vec<FsGrant>,
    protected: &mut Protected,
) -> Result<(), FenceError> {
    let base = canonical_prefix(base);
    for grant in grants.iter() {
        // #1646: compare canonicalized prefixes so /var vs /private/var never mask a store overlap.
        let path = canonical_prefix(&grant.path);
        if path.starts_with(&base) || base.starts_with(&path) {
            return Err(FenceError::Construction(format!(
                "ordinary grant {} overlaps the reserved repository stores",
                grant.path.display()
            )));
        }
    }
    let mut except = Vec::new();
    if let Some(objects) = objects {
        let real = std::fs::canonicalize(objects).map_err(|error| {
            FenceError::Construction(format!("object store {}: {error}", objects.display()))
        })?;
        // #1646: fail closed if the canonicalized store lies outside or equals the reserved stores root.
        if !real.starts_with(&base) || real == base {
            return Err(FenceError::Construction(format!(
                "object store {} lies outside the reserved repository stores {}",
                real.display(),
                base.display()
            )));
        }
        grants.push(FsGrant {
            path: real.clone(),
            access: FsAccess::Ro,
            source: crate::sbpl::SOURCE_SEED_OBJECT_STORE.into(),
        });
        except.push(real);
    }
    protected
        .deny
        .push(NeverGrantRule::Subtree { path: base, except });
    Ok(())
}

pub(super) fn verify_hardened_git_profile(profile: &str) -> Result<(), FenceError> {
    // #1616: an explicit git domain must bind at least one executable.
    if !profile.contains("(allow process-exec* (") {
        return Err(FenceError::Construction(
            "no rule names an executable that exists".into(),
        ));
    }
    // #1618: hardened daemon git must deny fork and TCP/IP networking in the rendered profile.
    for required in [
        "(deny process-fork)\n",
        "(deny network-outbound (remote ip))\n",
        "(deny network-inbound (local ip))\n",
    ] {
        if !profile.contains(required) {
            return Err(FenceError::Construction(format!(
                "hardened git profile lacks {}",
                required.trim()
            )));
        }
    }
    Ok(())
}

// #1613: read and write map to the policy's two grants, execute to compose's exec allowlist; Seatbelt has no write right short of file-write*, so PlainFiles renders as every write.
pub(super) fn from_rules(rules: &[PathRule]) -> Result<SeatbeltFence, FenceError> {
    from_rules_with_cwd_literals(rules, &[])
}

// #9791: a goal check runs a script, so it must fork; daemon git keeps the deny.
pub(super) fn from_rules_forking(rules: &[PathRule]) -> Result<SeatbeltFence, FenceError> {
    from_rules(rules)?.allowing_fork()
}

// #1625: allow literal file-read-data on canonical working/holder directories so macOS getcwd(3) works in hardened daemon_git without exposing working-tree files.
pub(super) fn from_rules_with_cwd_literals(
    rules: &[PathRule],
    cwd_literals: &[PathBuf],
) -> Result<SeatbeltFence, FenceError> {
    let mut grants = Vec::new();
    let mut exec: Vec<PathBuf> = Vec::new();
    for rule in rules {
        if !rule.system
            && let Ok(real) = std::fs::canonicalize(&rule.path)
            && real != rule.path
        {
            return Err(FenceError::Construction(format!(
                "rule path {} resolves to {}; a rule must resolve to itself",
                rule.path.display(),
                real.display()
            )));
        }
        let access = match rule.write {
            WriteRights::None if rule.read => Some(FsAccess::Ro),
            WriteRights::None => None,
            WriteRights::PlainFiles | WriteRights::All => Some(FsAccess::Rw),
        };
        if let Some(access) = access {
            grants.push(FsGrant {
                path: rule.path.clone(),
                access,
                source: if rule.system { "system" } else { "rule" }.into(),
            });
        }
        if rule.execute {
            exec.push(rule.path.clone());
        }
    }
    for dir in cwd_literals {
        // #1629: fail closed on missing dirs, non-dirs, and any symlink including root-owned symlinks.
        validate_literal_read_dir(dir)?;
    }
    let policy = SessionFsPolicy {
        grants,
        ..SessionFsPolicy::default()
    };
    let fence = SeatbeltFence::compose_with_literal_read_dirs(
        &policy,
        &Protected::default(),
        Some(exec.as_slice()),
        true,
        cwd_literals,
    )?;
    verify_hardened_git_profile(&fence.profile().to_string_lossy())?;
    Ok(fence)
}

// #1616: the check runs after the nesting guard, before sandbox-exec applies the profile.
pub(super) fn command_then(
    fence: &SeatbeltFence,
    program: impl AsRef<std::ffi::OsStr>,
    check: impl FnMut() -> std::io::Result<()> + Send + Sync + 'static,
) -> std::process::Command {
    use std::os::unix::process::CommandExt;
    let mut command = fence.command(program);
    // SAFETY: the caller supplies an async-signal-safe check.
    unsafe {
        command.pre_exec(check);
    }
    command
}
