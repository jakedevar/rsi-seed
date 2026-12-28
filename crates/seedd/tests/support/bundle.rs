//! Plain programs shared by the launcher and agent-tool tests.
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use rsi_common::identity::{
    CLI_BINARY, DAEMON_BINARY, HELPER_AGENT_MCP, HELPER_RPC, HELPER_TURN_SHIM,
};
use sha2::{Digest, Sha256};

// A build directory of their own, nested under Cargo's `tmp/`: the programs stay
// apart from the feature-unified `debug/`, and the host cache cleanup still
// recognizes every top-level entry of the outer build directory.
const NESTED_BUILD_DIR: &str = "tmp/seed-plain";
// Offline probes. With no directory, export-scan prints usage before opening the terminal.
const PROGRAMS: &[(&str, &[&str], i32)] = &[
    (CLI_BINARY, &["export-scan"], 2),
    (DAEMON_BINARY, &["--check"], 0),
    (HELPER_AGENT_MCP, &["--listing-footprint"], 0),
    (HELPER_RPC, &["--help"], 0),
    (HELPER_TURN_SHIM, &["--help"], 0),
];

pub fn plain_programs(seedd: &Path) -> &'static Path {
    // One invocation per test executable. Cargo's profile lock and fingerprints
    // share the compilation across executables without trusting debug/ leftovers.
    static DIR: OnceLock<Result<PathBuf, String>> = OnceLock::new();
    DIR.get_or_init(|| build_programs(seedd))
        .as_deref()
        .unwrap_or_else(|err| panic!("{err}"))
}

fn build_programs(seedd: &Path) -> Result<PathBuf, String> {
    let target = seedd.ancestors().nth(2).expect("Cargo target directory");
    let nested = target.join(NESTED_BUILD_DIR);
    let dir = nested.join("debug");
    let mut cargo = Command::new(env!("CARGO"));
    cargo
        .current_dir(rsi_common::manifest_dir!("/../.."))
        .args(["build", "--locked", "--workspace", "--target-dir"])
        .arg(&nested)
        // The incremental cache was over 2 GB of this directory, for rebuilds
        // only a few seconds faster.
        .env("CARGO_INCREMENTAL", "0");
    for &(name, _, _) in PROGRAMS {
        cargo.args(["--bin", name]);
    }
    let status = cargo.status().map_err(|err| format!("{cargo:?}: {err}"))?;
    if !status.success() {
        return Err(format!("{cargo:?} failed with {status}"));
    }
    verify_programs(&dir, &cargo)?;
    Ok(dir)
}

pub fn verify_programs(dir: &Path, cargo: &Command) -> Result<(), String> {
    let home = super::disk_scratch();
    for &(name, args, expected) in PROGRAMS {
        let path = dir.join(name);
        // Clear all test markers so a seam build refuses at process entry.
        let output = Command::new(&path)
            .args(args)
            .env_clear()
            .env("HOME", home.path())
            .output()
            .map_err(|err| format!("probe {} after {cargo:?}: {err}", path.display()))?;
        if output.status.code() != Some(expected) {
            return Err(format!(
                "{} built by {cargo:?} failed its plain-build probe {args:?} ({}): {}",
                path.display(),
                output.status,
                String::from_utf8_lossy(&output.stderr)
            ));
        }
    }
    Ok(())
}

pub fn stage_bundle(scratch: &Path) -> PathBuf {
    stage_bundle_with(scratch, "bundle", PROGRAMS.iter().map(|&(name, _, _)| name))
}

pub fn stage_bundle_with<'a>(
    scratch: &Path,
    dir_name: &str,
    programs: impl IntoIterator<Item = &'a str>,
) -> PathBuf {
    let source = plain_programs(Path::new(env!("CARGO_BIN_EXE_seedd")));
    let bundle = scratch.join(dir_name);
    fs::create_dir(&bundle).expect("create bundle dir");
    let mut sums = String::new();
    for name in programs {
        let dst = bundle.join(name);
        fs::copy(source.join(name), &dst).unwrap_or_else(|err| panic!("copy {name}: {err}"));
        fs::set_permissions(&dst, fs::Permissions::from_mode(0o755)).expect("chmod 0755");
        super::staged::ready(&dst);
        let digest = hex::encode(Sha256::digest(fs::read(&dst).expect("read staged binary")));
        sums.push_str(&format!("{digest}  {name}\n"));
    }
    fs::write(bundle.join("SHA256SUMS"), sums).expect("write SHA256SUMS");
    bundle.canonicalize().expect("canonical bundle dir")
}
