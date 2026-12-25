//! Contract regression for cross-repository validator availability.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

#[derive(Debug, Eq, PartialEq)]
enum Availability {
    Present,
    Buildable,
    Path,
    Unavailable,
    ProbeError,
}

fn metadata(manifest_path: &Path) -> Value {
    let output = Command::new("cargo")
        .args([
            "metadata",
            "--no-deps",
            "--format-version",
            "1",
            "--manifest-path",
        ])
        .arg(manifest_path)
        .output()
        .expect("run cargo metadata");
    assert!(
        output.status.success(),
        "cargo metadata failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("metadata is JSON")
}

fn has_target(metadata: &Value, validator: &str) -> bool {
    metadata["packages"].as_array().is_some_and(|packages| {
        packages.iter().any(|package| {
            package["name"] == "rsi-common"
                && package["targets"].as_array().is_some_and(|targets| {
                    targets.iter().any(|target| {
                        target["name"] == validator
                            && target["kind"]
                                .as_array()
                                .is_some_and(|kinds| kinds.iter().any(|kind| kind == "bin"))
                    })
                })
        })
    })
}

fn classify(
    repo_executable: bool,
    metadata: Result<&Value, ()>,
    path_executable: bool,
    validator: &str,
) -> Availability {
    if repo_executable {
        Availability::Present
    } else {
        match metadata {
            Ok(metadata) if has_target(metadata, validator) => Availability::Buildable,
            Ok(_) if path_executable => Availability::Path,
            Ok(_) => Availability::Unavailable,
            Err(()) if path_executable => Availability::Path,
            Err(()) => Availability::ProbeError,
        }
    }
}

fn copy_dir(source: &Path, destination: &Path) {
    fs::create_dir_all(destination).expect("create fixture destination");
    for entry in fs::read_dir(source).expect("read fixture") {
        let entry = entry.expect("fixture entry");
        let destination = destination.join(entry.file_name());
        if entry.file_type().expect("fixture type").is_dir() {
            copy_dir(&entry.path(), &destination);
        } else {
            fs::copy(entry.path(), destination).expect("copy fixture file");
        }
    }
}

fn repository_root() -> PathBuf {
    Path::new(rsi_common::manifest_dir!())
        .parent()
        .and_then(Path::parent)
        .expect("workspace root")
        .to_path_buf()
}

#[test]
fn consumer_fixture_is_unavailable_without_build_or_path() {
    let fixture = repository_root()
        .join("crates/rsi-common/tests/fixtures/validator_portability/consumer_no_rsi_common");
    let temp = tempfile::tempdir().expect("temporary fixture directory");
    let copied = temp.path().join("consumer");
    copy_dir(&fixture, &copied);
    let metadata = metadata(&copied.join("Cargo.toml"));

    for validator in ["rsi-research-validate", "rsi-handoff-validate"] {
        assert!(
            !has_target(&metadata, validator),
            "fixture must not expose {validator}"
        );
        assert_eq!(
            classify(false, Ok(&metadata), false, validator),
            Availability::Unavailable,
            "consumer must not attempt a validator build"
        );
    }
}

#[test]
fn rsi_workspace_requires_buildable_validators_and_preserves_failures() {
    let root = repository_root();
    let metadata = metadata(&root.join("Cargo.toml"));

    for validator in ["rsi-research-validate", "rsi-handoff-validate"] {
        assert!(
            has_target(&metadata, validator),
            "workspace must expose {validator}"
        );
        assert_eq!(
            classify(false, Ok(&metadata), false, validator),
            Availability::Buildable
        );
        assert_eq!(
            classify(true, Ok(&metadata), false, validator),
            Availability::Present
        );
    }

    assert_eq!(
        classify(false, Err(()), false, "rsi-research-validate"),
        Availability::ProbeError
    );
    assert_eq!(
        classify(false, Err(()), true, "rsi-research-validate"),
        Availability::Path
    );
}
