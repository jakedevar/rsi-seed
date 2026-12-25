#![allow(dead_code)]

/// Full commit SHA embedded as `SEED_BUILD_SHA` for `AgentGetDaemonInfo`
/// (#1045). `SEED_BUILD_SHA` in the build environment wins (release builds from
/// a source tarball, merge-queue gate builds); otherwise `git rev-parse HEAD`;
/// otherwise `unknown`.
///
/// A pinned id never consults git, so nothing in the repository can change it
/// and the script must not rerun when `HEAD` moves (#2508): a warm lander slot
/// re-clones the candidate at every gate, which rewrites `.git/HEAD`, and a
/// rerun makes Cargo recompile this crate and everything above it.
pub fn emit_build_sha() -> (String, bool) {
    println!("cargo:rerun-if-env-changed=SEED_BUILD_SHA");
    if let Some(sha) = std::env::var("SEED_BUILD_SHA")
        .ok()
        .filter(|value| !value.trim().is_empty())
    {
        println!("cargo:rustc-env=SEED_BUILD_SHA={sha}");
        return (sha, true);
    }
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .args(args)
            .output()
            .ok()
            .filter(|out| out.status.success())
            .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
            .filter(|text| !text.is_empty())
    };
    for path in ["HEAD", "logs/HEAD"] {
        if let Some(found) = git(&["rev-parse", "--git-path", path]) {
            println!("cargo:rerun-if-changed={found}");
        }
    }
    let sha = git(&["rev-parse", "HEAD"]).unwrap_or_else(|| "unknown".to_string());
    println!("cargo:rustc-env=SEED_BUILD_SHA={sha}");
    (sha, false)
}

pub const SANDBOX_BASE_VARS: [&str; 1] = ["SEED_SANDBOX_BASE"];

fn home() -> Option<std::path::PathBuf> {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .filter(|home| !home.is_empty())
        .map(std::path::PathBuf::from)
}

#[must_use]
pub fn sandbox_base() -> std::path::PathBuf {
    SANDBOX_BASE_VARS
        .iter()
        .find_map(|name| std::env::var_os(name).filter(|base| !base.is_empty()))
        .map(std::path::PathBuf::from)
        .or_else(|| home().map(|home| home.join(".rsi-seed").join("sandboxes")))
        .unwrap_or_default()
}

#[must_use]
pub fn is_under_sandbox_base(path: &std::path::Path, sandbox_base: &std::path::Path) -> bool {
    let canonical =
        |path: &std::path::Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    !sandbox_base.as_os_str().is_empty() && canonical(path).starts_with(canonical(sandbox_base))
}

// #7752: a checkout under the sandbox base is reclaimable, so it embeds no build_main and the runtime falls back to the stable root.
#[must_use]
pub fn build_main_worktree(
    common_dir: &std::path::Path,
    sandbox_base: &std::path::Path,
) -> Option<std::path::PathBuf> {
    common_dir
        .file_name()
        .is_some_and(|name| name == ".git")
        .then(|| common_dir.parent().map(std::path::Path::to_path_buf))
        .flatten()
        .filter(|main| !is_under_sandbox_base(main, sandbox_base))
}
