//! #9512, #9516, #9521: the private namespace a test starts the daemon in.
//!
//! It used to be two flags of the daemon binary (`--isolate`,
//! `--stub-systemd-run`). The review of #9520 found that a production binary
//! must not carry them: with the stand-in `systemd-run` a launched provider
//! stays in the daemon's own cgroup, so the socket takes it for the operator,
//! and the scratch root was written before the home was checked. They are
//! gone from the binary. The same namespace is now made here, by the test
//! harness, around an unchanged production binary: between `fork` and `exec`
//! the child gets a private user and mount namespace in which
//!
//! - the old harness home of this user is an empty tmpfs,
//! - `systemd-run` and `systemctl` are stand-ins (a test run must not touch
//!   the operator's systemd user manager), and
//! - the seed's worker slice is a directory of plain files, bound over this
//!   user's systemd manager cgroup directory.
//!
//! What a daemon started this way does NOT prove: the stand-in `systemd-run`
//! execs the provider in the daemon's own cgroup, so the worker slice, the
//! peer screen of the socket and the scope read at start-up are not the real
//! ones. The proof run of each step covers those with the real units.
//!
//! The file depends only on `std`, `nix`, `rsi-common` and `rsid-ops`, so
//! another crate's end-to-end harness can include it by `#[path]`.

#[cfg(target_os = "linux")]
use std::ffi::CString;
#[cfg(target_os = "linux")]
use std::fs;
use std::io;
#[cfg(target_os = "linux")]
use std::os::unix::ffi::OsStrExt;
#[cfg(target_os = "linux")]
use std::os::unix::fs::PermissionsExt;
#[cfg(target_os = "linux")]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

#[cfg(target_os = "linux")]
use nix::mount::{MsFlags, mount};
#[cfg(target_os = "linux")]
use nix::sched::{CloneFlags, unshare};
#[cfg(target_os = "linux")]
use nix::unistd::{User, getgid, getuid};

#[cfg(target_os = "linux")]
const SYSTEMD_RUN: &str = "/usr/bin/systemd-run";
#[cfg(target_os = "linux")]
const SYSTEMCTL: &str = "/usr/bin/systemctl";
#[cfg(target_os = "linux")]
const SYSTEMCTL_STUB: &str = "#!/bin/sh\nexit 0\n";
// #9512: ported from crates/rsid/tests/fixtures/process_scope_direct_runner.sh.
#[cfg(target_os = "linux")]
const SYSTEMD_RUN_STUB: &str = "#!/bin/sh\n[ \"${1:-}\" != --version ] || { echo \"systemd 257 (seedd test stub)\"; exit 0; }\nwhile [ \"$1\" != -- ]; do shift; done\nshift\nexec \"$@\"\n";

#[cfg(target_os = "linux")]
fn refused(what: &str, error: impl std::fmt::Display) -> io::Error {
    io::Error::other(format!("isolation refused: {what}: {error}"))
}

#[cfg(target_os = "linux")]
fn c_path(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes()).map_err(|error| refused("path", error))
}

/// The limits the daemon gives its worker slice (`daemon::worker_limits`,
/// which a test cannot call: the daemon is a binary). If the two drift the
/// daemon refuses every launch with `worker_slice_unavailable`, so a test
/// that launches notices.
#[cfg(target_os = "linux")]
fn worker_slice_files() -> io::Result<[(&'static str, u64); 4]> {
    let (high, max) = rsi_common::worker_memory::default_limits_mib();
    rsid_ops::process_scope::WorkerScopeLimits::new(high, max, 0, 20)
        .map(rsid_ops::process_scope::WorkerScopeLimits::expected_files)
        .map_err(|error| refused("worker slice limits", error))
}

/// #9516: the seed's worker slice as plain files under `root`, and the cgroup
/// directory of this user's systemd manager that it is bound over. The
/// stand-in `systemctl` starts nothing, so without it the launch path would
/// find no slice and refuse.
#[cfg(target_os = "linux")]
fn stub_worker_slice(root: &Path) -> io::Result<(PathBuf, PathBuf)> {
    let cgroup = fs::read_to_string("/proc/self/cgroup")?;
    let manager = rsid_ops::process_scope::user_manager_cgroup_root(&cgroup, getuid().as_raw())
        .map_err(|error| refused("user manager cgroup", error))?;
    let view = root.join("cgroup-view");
    let slice = view
        .join(rsi_common::identity::SLICE_PARENT)
        .join(rsi_common::identity::SLICE_WORKERS);
    fs::create_dir_all(&slice)?;
    for (file, value) in worker_slice_files()? {
        fs::write(slice.join(file), format!("{value}\n"))?;
    }
    fs::write(
        slice.join("memory.events"),
        "low 0\nhigh 0\nmax 0\noom 0\noom_kill 0\n",
    )?;
    Ok((view, manager))
}

/// What [`isolate`] arranged, for the test to place its files.
pub struct Isolated {
    /// The scratch root, canonical: the child's working directory.
    pub root: PathBuf,
    /// The child's `HOME`: `<root>/home`, empty unless the test fills it.
    pub user_home: PathBuf,
}

/// Arrange for `command` to start inside the private namespace described at
/// the top of this file. Everything is prepared here, in the parent; the
/// child only makes the namespace and the mounts, with paths already built.
///
/// `root` must exist and must lie outside the old harness's property: this
/// function writes into it, and the daemon binary no longer has a say.
pub fn isolate(command: &mut Command, root: &Path, stub_systemd_run: bool) -> io::Result<Isolated> {
    isolate_with(command, root, stub_systemd_run, None)
}

/// [`isolate`], and the child reads `own_cgroup` as its `/proc/self/cgroup`
/// (a file bound over it): how a test places the daemon, as far as the
/// daemon can tell, inside a unit it must refuse to run in.
#[cfg(target_os = "linux")]
pub fn isolate_with(
    command: &mut Command,
    root: &Path,
    stub_systemd_run: bool,
    own_cgroup: Option<&str>,
) -> io::Result<Isolated> {
    rsi_common::identity::check_not_old_harness(root)
        .map_err(|foreign| refused("scratch root", foreign))?;
    let (uid, gid) = (getuid(), getgid());
    let user = User::from_uid(uid)
        .map_err(|error| refused("passwd entry", error))?
        .ok_or_else(|| refused("passwd entry", "none for this uid"))?;
    let live = user
        .dir
        .canonicalize()?
        .join(rsi_common::identity::old_harness::HOME_DIR_NAME);
    let root = root.canonicalize()?;
    if !root.is_dir() || live.starts_with(&root) || root.starts_with(&live) {
        return Err(refused(
            "scratch root",
            "it must be a directory outside the old harness home",
        ));
    }
    let user_home = root.join("home");
    fs::create_dir_all(&user_home)?;

    // (source, target) of each bind mount, in order.
    let mut binds: Vec<(CString, CString)> = Vec::new();
    if stub_systemd_run {
        for (name, body, target) in [
            ("systemd-run.stub", SYSTEMD_RUN_STUB, SYSTEMD_RUN),
            ("systemctl.stub", SYSTEMCTL_STUB, SYSTEMCTL),
        ] {
            let stub = root.join(name);
            fs::write(&stub, body)?;
            fs::set_permissions(&stub, fs::Permissions::from_mode(0o755))?;
            binds.push((c_path(&stub)?, c_path(Path::new(target))?));
        }
        let (view, manager) = stub_worker_slice(&root)?;
        binds.push((c_path(&view)?, c_path(&manager)?));
    }
    // Optional fixture for socket admission. Only this daemon sees the test
    // process in the chosen cgroup; SO_PEERCRED and the peer screen are real.
    let peer = root.join("peer-cgroup");
    if peer.is_file() {
        let target = format!("/proc/{}/cgroup", std::process::id());
        binds.push((c_path(&peer)?, c_path(Path::new(&target))?));
    }
    let own_cgroup = match own_cgroup {
        Some(text) => {
            let file = root.join("own-cgroup");
            fs::write(&file, text)?;
            Some(c_path(&file)?)
        }
        None => None,
    };
    let mask = if live.is_dir() {
        Some(c_path(&live)?)
    } else {
        None
    };
    let uid_map = format!("{uid} {uid} 1");
    let gid_map = format!("{gid} {gid} 1");

    command.env("HOME", &user_home).current_dir(&root);
    // SAFETY: the closure runs in the forked child, which has one thread. It
    // calls `unshare`, `mount` and three short writes under `/proc/self`,
    // with every path and string built above.
    unsafe {
        command.pre_exec(move || {
            let step = |what: &str, error: nix::errno::Errno| {
                io::Error::other(format!("isolation refused: {what}: {error}"))
            };
            unshare(CloneFlags::CLONE_NEWUSER | CloneFlags::CLONE_NEWNS)
                .map_err(|error| step("private user and mount namespace", error))?;
            fs::write("/proc/self/setgroups", "deny")?;
            fs::write("/proc/self/uid_map", &uid_map)?;
            fs::write("/proc/self/gid_map", &gid_map)?;
            mount(
                None::<&str>,
                "/",
                None::<&str>,
                MsFlags::MS_REC | MsFlags::MS_PRIVATE,
                None::<&str>,
            )
            .map_err(|error| step("private mount propagation", error))?;
            if let Some(live) = &mask {
                mount(
                    Some("tmpfs"),
                    live.as_c_str(),
                    Some("tmpfs"),
                    MsFlags::MS_NOSUID | MsFlags::MS_NODEV,
                    Some("mode=0700"),
                )
                .map_err(|error| step("mask over the old harness home", error))?;
            }
            for (source, target) in &binds {
                mount(
                    Some(source.as_c_str()),
                    target.as_c_str(),
                    None::<&str>,
                    MsFlags::MS_BIND,
                    None::<&str>,
                )
                .map_err(|error| step("stand-in bind", error))?;
            }
            // Last: `/proc/self` is this child, and stays this process after exec.
            if let Some(file) = &own_cgroup {
                mount(
                    Some(file.as_c_str()),
                    "/proc/self/cgroup",
                    None::<&str>,
                    MsFlags::MS_BIND,
                    None::<&str>,
                )
                .map_err(|error| step("own cgroup view", error))?;
            }
            Ok(())
        });
    }
    Ok(Isolated { root, user_home })
}

#[cfg(not(target_os = "linux"))]
pub fn isolate_with(
    _command: &mut Command,
    _root: &Path,
    _stub_systemd_run: bool,
    _own_cgroup: Option<&str>,
) -> io::Result<Isolated> {
    Err(io::Error::other(
        "isolation refused: a private user and mount namespace needs Linux",
    ))
}
