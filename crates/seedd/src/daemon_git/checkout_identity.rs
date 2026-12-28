//! The commit identity of a launch checkout, copied into its sandbox.
//!
//! The daemon's git is told of no user configuration, and a new sandbox has
//! none of the checkout's, so a worker's commit would take the user's global
//! identity where the checkout overrides it. [`read`] asks git in the
//! checkout, by git's own rules, for the identity keys alone; [`write`] puts
//! the answers into the sandbox's configuration.
//!
//! The read's domain holds the repository and the user's and system's git
//! configuration files with everything they may include, all read only, so
//! that an `includeIf` on the checkout's path is answered as in the checkout.

use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::sync::Arc;

use rsi_common::identity;
use rsid_leaf::worker_fs_isolation::landlock::WriteRights;
use rsid_store::sandbox::git_worktree;

use super::{
    Domain, Repository, Rules, SEED_HOME, TEMPLATES, Unconfinable, grantable_configuration,
    sync_scope, user_configuration,
};

/// All that is carried: no other key of any configuration reaches a sandbox.
const KEYS: &str = r"^user\.(name|email|useconfigonly)$";
const INCLUDES: &str = r"^include(if\..*)?\.path$";
/// git's own bound on nested includes.
const INCLUDE_DEPTH: usize = 10;
/// What of the daemon's environment decides which configuration git reads.
const ENVIRONMENT: &[&str] = &[
    "HOME",
    "XDG_CONFIG_HOME",
    "GIT_CONFIG_GLOBAL",
    "GIT_CONFIG_SYSTEM",
    "GIT_CONFIG_NOSYSTEM",
];

/// Keys and values in git's order: the last one of a key wins.
pub type Identity = Vec<(String, OsString)>;

fn domain(origin: Option<&Path>, files: &[PathBuf]) -> Result<Arc<Domain>, Unconfinable> {
    let mut rules = Rules::system()?;
    if let Some(origin) = origin
        && let Some(repository) = Repository::of(origin)?
    {
        rules.repository(&repository, WriteRights::None)?;
    }
    if let Some(templates) = TEMPLATES.get() {
        rules.add(templates, WriteRights::None)?;
    }
    for file in files {
        rules.add(file, WriteRights::None)?;
    }
    rules.build("reading a checkout's commit identity".into())
}

/// One confined git in `cwd`, with the daemon's own `environment` entries
/// in place of the ones the hook set.
fn git(
    domain: Arc<Domain>,
    cwd: &Path,
    environment: &[&str],
    args: &[&OsStr],
) -> Result<Output, String> {
    sync_scope(domain, || {
        let mut command = git_worktree::git_command();
        command.current_dir(cwd).args(args).stdin(Stdio::null());
        for name in environment {
            match identity::env_var_os(name) {
                Some(value) => command.env(name, value),
                None => command.env_remove(name),
            };
        }
        if let Some(home) = SEED_HOME.get() {
            command.env("GIT_CEILING_DIRECTORIES", home);
        }
        command.output().map_err(|error| error.to_string())
    })
}

/// The user's and the system's configuration files and whatever they may
/// include, whether or not a condition holds: real paths, to be read.
fn configuration_files(origin: &Path) -> Result<Vec<PathBuf>, String> {
    let apart = TEMPLATES
        .get()
        .ok_or("the daemon's git was not installed")?;
    let mut pending = user_configuration(identity::env_var_os, origin);
    pending.push(
        identity::env_var_os("GIT_CONFIG_SYSTEM")
            .map_or_else(|| PathBuf::from("/etc/gitconfig"), PathBuf::from),
    );
    let mut named = Vec::new();
    let mut files = Vec::new();
    for _ in 0..=INCLUDE_DEPTH {
        for path in std::mem::take(&mut pending) {
            let Some(real) = grantable_configuration(&path) else {
                continue;
            };
            if named.contains(&path) {
                continue;
            }
            let one = domain(None, std::slice::from_ref(&real)).map_err(|e| e.to_string())?;
            let output = git(
                one,
                apart,
                &["HOME"],
                &[
                    OsStr::new("config"),
                    OsStr::new("--file"),
                    path.as_os_str(),
                    OsStr::new("--null"),
                    OsStr::new("--path"),
                    OsStr::new("--get-regexp"),
                    OsStr::new(INCLUDES),
                ],
            )?;
            // A file git cannot parse names nothing here; if the checkout
            // reads it, the question below fails and says why.
            if output.status.success() {
                for (_, value) in entries(&output.stdout) {
                    let Some(value) = value else { continue };
                    let value = PathBuf::from(value);
                    pending.push(match path.parent() {
                        Some(parent) => parent.join(value),
                        None => value,
                    });
                }
            }
            named.push(path);
            files.push(real);
        }
        if pending.is_empty() {
            break;
        }
    }
    Ok(files)
}

/// The records of `git config --null`: a key, and its value unless the
/// configuration names the key alone.
fn entries(listing: &[u8]) -> impl Iterator<Item = (String, Option<OsString>)> {
    listing
        .split(|byte| *byte == 0)
        .filter(|record| !record.is_empty())
        .map(|record| {
            let mut parts = record.splitn(2, |byte| *byte == b'\n');
            let key = String::from_utf8_lossy(parts.next().unwrap_or_default()).into_owned();
            (key, parts.next().map(|v| OsString::from_vec(v.to_vec())))
        })
}

/// The identity a commit in the checkout at `origin` would be configured
/// with; empty when no configuration names one.
///
/// # Errors
/// git's reason, when it cannot say: a caller must not take that for "none".
pub fn read(origin: &Path) -> Result<Identity, String> {
    let files = configuration_files(origin)?;
    let checkout = domain(Some(origin), &files).map_err(|error| error.to_string())?;
    let output = git(
        checkout,
        origin,
        ENVIRONMENT,
        &[
            OsStr::new("config"),
            OsStr::new("--null"),
            OsStr::new("--get-regexp"),
            OsStr::new(KEYS),
        ],
    )?;
    match output.status.code() {
        Some(0) => Ok(entries(&output.stdout)
            .filter_map(|(key, value)| {
                // A key alone is `true`; a name or address alone is nothing.
                let alone = (key == "user.useconfigonly").then(|| "true".into());
                value.or(alone).map(|value| (key, value))
            })
            .collect()),
        Some(1) => Ok(Identity::new()),
        _ => Err(String::from_utf8_lossy(&output.stderr).trim().to_owned()),
    }
}

/// Put `identity` into the configuration of the sandbox at `root`, inside
/// the caller's domain.
///
/// # Errors
/// git's reason.
pub fn write(root: &Path, identity: &Identity) -> Result<(), String> {
    for (key, value) in identity {
        let mut command = git_worktree::git_command();
        command
            .current_dir(root)
            .args(["config", "--local", key])
            .arg(value)
            .stdin(Stdio::null());
        let output = command.output().map_err(|error| error.to_string())?;
        if !output.status.success() {
            return Err(String::from_utf8_lossy(&output.stderr).trim().to_owned());
        }
    }
    Ok(())
}
