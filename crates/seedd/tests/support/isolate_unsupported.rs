// #1612: the private user and mount namespace exists only on Linux.
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct Isolated {
    pub root: PathBuf,
    pub user_home: PathBuf,
}

pub fn isolate(command: &mut Command, root: &Path, stub_systemd_run: bool) -> io::Result<Isolated> {
    isolate_with(command, root, stub_systemd_run, None)
}

// #1623: macOS has no mount namespace; bind an isolated temp HOME outside the live old harness home and leave Seatbelt for seedd's own children.
#[cfg(target_os = "macos")]
pub fn isolate_with(
    command: &mut Command,
    root: &Path,
    _stub_systemd_run: bool,
    own_cgroup: Option<&str>,
) -> io::Result<Isolated> {
    let refused = |what: &str, error: &dyn std::fmt::Display| {
        io::Error::other(format!("isolation refused: {what}: {error}"))
    };
    if own_cgroup.is_some() {
        return Err(refused(
            "own cgroup view",
            &"a private /proc/self/cgroup needs Linux",
        ));
    }
    rsi_common::identity::check_not_old_harness(root)
        .map_err(|foreign| refused("scratch root", &foreign))?;
    let user = nix::unistd::User::from_uid(nix::unistd::getuid())
        .map_err(|error| refused("passwd entry", &error))?
        .ok_or_else(|| refused("passwd entry", &"none for this uid"))?;
    let live = user
        .dir
        .canonicalize()?
        .join(rsi_common::identity::old_harness::HOME_DIR_NAME);
    let root = root.canonicalize()?;
    if !root.is_dir() || live.starts_with(&root) || root.starts_with(&live) {
        return Err(refused(
            "scratch root",
            &"it must be a directory outside the old harness home",
        ));
    }
    let user_home = root.join("home");
    std::fs::create_dir_all(&user_home)?;
    command.env("HOME", &user_home).current_dir(&root);
    Ok(Isolated { root, user_home })
}

#[cfg(not(target_os = "macos"))]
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
