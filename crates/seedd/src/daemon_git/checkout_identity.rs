//! The checkout's local commit identity, copied into its sandbox.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::path::Path;
use std::process::Stdio;

use rsid_store::sandbox::git_worktree;

pub type Identity = BTreeMap<String, OsString>;

/// Read in the repository's domain. Git validates every boolean, including
/// a bare key (true). For names and addresses a bare key is an error.
pub fn read(origin: &Path) -> Result<Identity, String> {
    let mut identity = Identity::new();
    for args in [
        &["--get-regexp", r"^user\.(name|email)$"][..],
        &["--bool", "--get-regexp", r"^user\.useconfigonly$"],
    ] {
        let output = git_worktree::git_command()
            .current_dir(origin)
            .args(["config", "--local", "--null"])
            .args(args)
            .stdin(Stdio::null())
            .output()
            .map_err(|error| error.to_string())?;
        match output.status.code() {
            Some(0) => {}
            Some(1) => continue, // No matching keys.
            _ => return Err(String::from_utf8_lossy(&output.stderr).trim().to_owned()),
        }
        // With --null, only a key with a value has a newline separator.
        for record in output.stdout.split(|&b| b == 0).filter(|r| !r.is_empty()) {
            let mut parts = record.splitn(2, |&b| b == b'\n');
            let key = String::from_utf8_lossy(parts.next().unwrap_or_default());
            let value = parts
                .next()
                .ok_or_else(|| format!("missing value for {key}"))?;
            identity.insert(key.into_owned(), OsString::from_vec(value.to_vec()));
        }
    }
    Ok(identity)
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
