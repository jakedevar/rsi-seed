use std::fs;
use std::io;
use std::path::{Path, PathBuf};

mod migration_source;

fn collect_store_sources(directory: &Path, files: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            collect_store_sources(&path, files)?;
        } else if path.extension().is_some_and(|extension| extension == "rs")
            && path.file_name().is_none_or(|name| name != "tests.rs")
        {
            files.push(path);
        }
    }
    Ok(())
}

/// A `rerun-if-changed` path relative to this package (#1741). Cargo stores
/// paths under the package root relative to it but keeps any other path
/// absolute; an absolute workspace path (`Cargo.lock`) pins the fingerprint to
/// one checkout, so a target seeded from another sandbox at the same commit
/// would rerun this script and rebuild every dependent crate. Cargo resolves a
/// relative path against the package root, so `../../Cargo.lock` is the same
/// file in every checkout.
fn package_relative(manifest_directory: &Path, path: &Path) -> PathBuf {
    if let Ok(inside) = path.strip_prefix(manifest_directory) {
        return inside.to_path_buf();
    }
    let mut prefix = PathBuf::new();
    for ancestor in manifest_directory.ancestors().skip(1) {
        prefix.push("..");
        if let Ok(rest) = path.strip_prefix(ancestor) {
            return prefix.join(rest);
        }
    }
    path.to_path_buf()
}

fn store_source_digest(manifest_directory: &Path) -> io::Result<String> {
    let workspace = manifest_directory
        .parent()
        .and_then(Path::parent)
        .ok_or_else(|| io::Error::other("rsid-store manifest is not inside the workspace"))?;
    let mut files = Vec::new();
    collect_store_sources(&manifest_directory.join("src/store"), &mut files)?;
    files.extend([
        manifest_directory.join("Cargo.toml"),
        workspace.join("Cargo.lock"),
        workspace.join("rust-toolchain.toml"),
    ]);
    files.sort();

    let mut hasher = blake3::Hasher::new();
    hasher.update(b"rsid-current-schema-template-source-v1\0");
    for path in files {
        let relative = path.strip_prefix(workspace).map_err(io::Error::other)?;
        let relative = relative.to_string_lossy();
        let contents = fs::read(&path)?;
        hasher.update(&(relative.len() as u64).to_le_bytes());
        hasher.update(relative.as_bytes());
        hasher.update(&(contents.len() as u64).to_le_bytes());
        hasher.update(&contents);
        println!(
            "cargo:rerun-if-changed={}",
            package_relative(manifest_directory, &path).display()
        );
    }
    Ok(hasher.finalize().to_hex().to_string())
}

/// Write `$OUT_DIR/store_migrations.rs` from `src/store/migrations/vNNN.rs`
/// (rendered by `migration_source.rs`). It embeds the migration text rather
/// than a path to it, so cargo reusing this output in a relocated or seeded
/// target (#1741, #5979) still compiles.
fn generate_store_migrations(manifest_directory: &Path, out_directory: &Path) -> io::Result<()> {
    let directory = manifest_directory.join("src/store/migrations");
    fs::write(
        out_directory.join("store_migrations.rs"),
        migration_source::render(&directory)?,
    )?;
    // A directory path makes cargo rescan it, so a new file reruns this script.
    println!(
        "cargo:rerun-if-changed={}",
        package_relative(manifest_directory, &directory).display()
    );
    Ok(())
}

// SEAM-GUARD-BEGIN
/// `test-seam` carries fake capabilities and route-validation bypasses; it must
/// never be compiled into a release build. A release-mode test run that needs
/// it opts in explicitly with `SEEDD_ALLOW_TEST_SEAM_RELEASE=1`.
fn refuse_test_seam_in_release() {
    println!("cargo:rerun-if-env-changed=SEEDD_ALLOW_TEST_SEAM_RELEASE");
    let seam = std::env::var_os("CARGO_FEATURE_TEST_SEAM").is_some();
    let release = std::env::var("PROFILE").is_ok_and(|profile| profile == "release");
    let allowed = std::env::var("SEEDD_ALLOW_TEST_SEAM_RELEASE").is_ok_and(|value| value == "1");
    assert!(
        !(seam && release && !allowed),
        "the `test-seam` feature is enabled in a release build; it must never ship \
         (set SEEDD_ALLOW_TEST_SEAM_RELEASE=1 only for a release-mode test run)"
    );
}
// SEAM-GUARD-END

fn main() {
    refuse_test_seam_in_release();
    let manifest_directory = PathBuf::from(
        std::env::var_os("CARGO_MANIFEST_DIR").expect("Cargo sets CARGO_MANIFEST_DIR"),
    );
    let digest = store_source_digest(&manifest_directory)
        .expect("hash production Store sources for the test schema-template cache");
    println!("cargo:rustc-env=SEEDD_TEST_SCHEMA_SOURCE_DIGEST={digest}");

    let out_directory = PathBuf::from(std::env::var_os("OUT_DIR").expect("Cargo sets OUT_DIR"));
    generate_store_migrations(&manifest_directory, &out_directory)
        .expect("generate the store migration list");
}
