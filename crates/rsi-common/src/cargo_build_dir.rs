//! #7839: one reader of both Cargo build-dir layouts for every target consumer.
//! Layout: flat (Cargo before 2026-07-31): `<profile>/deps/<crate>-<hash>.<ext>`, `<profile>/.fingerprint/<pkg>-<hash>/`, `<profile>/build/<pkg>-<hash>/`
//! Layout: per-unit (nightly-2026-07-31 on, stable 1.100): `<profile>/build/<pkg>/<hash>/{fingerprint,out,run}/`
//! Layout: both: `<profile>/<name>` hard links, `<profile>/examples/`, `<profile>/incremental/<crate>-<base36>/`

use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

pub const HASH_LEN: usize = 16;
pub const DEPS_DIR: &str = "deps";
pub const FINGERPRINT_DIR: &str = ".fingerprint";
pub const BUILD_DIR: &str = "build";
pub const EXAMPLES_DIR: &str = "examples";
pub const INCREMENTAL_DIR: &str = "incremental";
pub const UNIT_FINGERPRINT_DIR: &str = "fingerprint";
pub const UNIT_OUT_DIR: &str = "out";
pub const UNIT_RUN_DIR: &str = "run";
pub const PROFILE_DIRS: [&str; 5] = [
    FINGERPRINT_DIR,
    BUILD_DIR,
    DEPS_DIR,
    EXAMPLES_DIR,
    INCREMENTAL_DIR,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Layout {
    Flat,
    PerUnit,
}

#[must_use]
pub fn is_unit_hash(text: &str) -> bool {
    text.len() == HASH_LEN
        && text
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// Example: `librsi_common-0123456789abcdef.rlib` (with `allow_extension`) and `rsid-0123456789abcdef` give `0123456789abcdef`
#[must_use]
pub fn unit_hash(name: &str, allow_extension: bool) -> Option<&str> {
    let mut end = name.len();
    while let Some(dash) = name.get(..end).and_then(|head| head.rfind('-')) {
        let rest = &name[dash + 1..];
        if let Some(hash) = rest.get(..HASH_LEN).filter(|hash| is_unit_hash(hash)) {
            let tail = &rest[HASH_LEN..];
            if tail.is_empty() || (allow_extension && tail.starts_with('.')) {
                return Some(hash);
            }
        }
        end = dash;
    }
    None
}

/// Example: `rsid-store-0123456789abcdef` gives `("rsid-store", "0123456789abcdef")`
#[must_use]
pub fn split_unit_name(name: &str) -> Option<(&str, &str)> {
    let (stem, hash) = name.rsplit_once('-')?;
    (!stem.is_empty() && is_unit_hash(hash)).then_some((stem, hash))
}

#[must_use]
pub fn is_package_dir_name(name: &str) -> bool {
    !name.is_empty()
        && split_unit_name(name).is_none()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

/// Example: `build_script_build`, `build_script_build-0123456789abcdef`, `build-script-build`
#[must_use]
pub fn is_build_script_output(name: &str) -> bool {
    name.starts_with("build_script_") || name.starts_with("build-script-")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BuildEntry<'a> {
    FlatUnit { package: &'a str, hash: &'a str },
    PackageDir(&'a str),
}

/// Example: `rsid-0123456789abcdef` is `FlatUnit`, `rsid` is `PackageDir` (its `<hash>/` children are per-unit units)
#[must_use]
pub fn classify_build_entry(name: &str) -> Option<BuildEntry<'_>> {
    if let Some((package, hash)) = split_unit_name(name) {
        return Some(BuildEntry::FlatUnit { package, hash });
    }
    is_package_dir_name(name).then_some(BuildEntry::PackageDir(name))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArtifactUnit {
    pub profile: PathBuf,
    pub package: Option<String>,
    pub hash: String,
    pub layout: Layout,
}

/// Example: `<profile>/build/rsid/<hash>/out/build_script_build` and `<profile>/deps/librsid-<hash>.rlib` both name `<profile>` and `<hash>`
#[must_use]
pub fn artifact_unit(path: &Path) -> Option<ArtifactUnit> {
    let names: Vec<Option<&str>> = path
        .components()
        .map(|component| match component {
            Component::Normal(name) => name.to_str(),
            _ => None,
        })
        .collect();
    let at = |index: usize| names.get(index).copied().flatten();
    for index in (0..names.len()).rev() {
        let found = match at(index) {
            Some(BUILD_DIR) => match at(index + 1).and_then(classify_build_entry) {
                Some(BuildEntry::FlatUnit { package, hash }) => {
                    Some((Some(package), hash, Layout::Flat))
                }
                Some(BuildEntry::PackageDir(package)) => at(index + 2)
                    .filter(|hash| is_unit_hash(hash))
                    .map(|hash| (Some(package), hash, Layout::PerUnit)),
                None => None,
            },
            Some(FINGERPRINT_DIR) => at(index + 1)
                .and_then(split_unit_name)
                .map(|(package, hash)| (Some(package), hash, Layout::Flat)),
            Some(DEPS_DIR | EXAMPLES_DIR) if index + 2 == names.len() => at(index + 1)
                .and_then(|name| unit_hash(name, true))
                .map(|hash| (None, hash, Layout::Flat)),
            _ => None,
        };
        if let Some((package, hash, layout)) = found {
            return Some(ArtifactUnit {
                profile: path.components().take(index).collect(),
                package: package.map(str::to_owned),
                hash: hash.to_owned(),
                layout,
            });
        }
    }
    None
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct UnitDir {
    pub package: String,
    pub hash: String,
    pub path: PathBuf,
}

/// Example: `read_per_unit_dirs(<profile>/build)` lists every `<profile>/build/<pkg>/<hash>/`; a linked `build` lists nothing
///
/// # Errors
/// Reading `build` or one of its package directories failed (a missing `build` is empty).
pub fn read_per_unit_dirs(build: &Path) -> io::Result<Vec<UnitDir>> {
    let mut units = Vec::new();
    if !is_real_dir(build) {
        return Ok(units);
    }
    for package in real_dirs(build)? {
        let Some(BuildEntry::PackageDir(name)) = classify_build_entry(&package) else {
            continue;
        };
        let package_dir = build.join(name);
        for hash in real_dirs(&package_dir)? {
            if is_unit_hash(&hash) {
                units.push(UnitDir {
                    package: name.to_owned(),
                    path: package_dir.join(&hash),
                    hash,
                });
            }
        }
    }
    units.sort();
    Ok(units)
}

/// Example: true once `<profile>/build/<pkg>/<hash>/fingerprint/` is a real directory
#[must_use]
pub fn has_per_unit_units(profile: &Path) -> bool {
    let build = profile.join(BUILD_DIR);
    if !is_real_dir(&build) {
        return false;
    }
    let Ok(packages) = real_dirs(&build) else {
        return false;
    };
    packages
        .iter()
        .filter(|name| matches!(classify_build_entry(name), Some(BuildEntry::PackageDir(_))))
        .any(|package| {
            let package_dir = build.join(package);
            real_dirs(&package_dir).is_ok_and(|hashes| {
                hashes.iter().any(|hash| {
                    is_unit_hash(hash)
                        && is_real_dir(&package_dir.join(hash).join(UNIT_FINGERPRINT_DIR))
                })
            })
        })
}

/// Example: `<profile>/deps` and a compile unit's `<profile>/build/<pkg>/<hash>/out` are; a build-script run's `out` (beside `run/`) is not
#[must_use]
pub fn is_compile_out_dir(profile: &Path, dir: &Path) -> bool {
    let Ok(relative) = dir.strip_prefix(profile) else {
        return false;
    };
    let names: Option<Vec<&str>> = relative
        .components()
        .map(|component| match component {
            Component::Normal(name) => name.to_str(),
            _ => None,
        })
        .collect();
    match names.as_deref() {
        Some([DEPS_DIR]) => true,
        Some([BUILD_DIR, package, hash, UNIT_OUT_DIR]) => {
            is_package_dir_name(package)
                && is_unit_hash(hash)
                && dir
                    .parent()
                    .is_some_and(|unit| fs::symlink_metadata(unit.join(UNIT_RUN_DIR)).is_err())
        }
        _ => false,
    }
}

/// Example: `<profile>/deps` first, then each compile unit's `<profile>/build/<pkg>/<hash>/out`, real directories only
///
/// # Errors
/// Reading `<profile>/build` or one of its package directories failed.
pub fn compile_out_dirs(profile: &Path) -> io::Result<Vec<PathBuf>> {
    let mut dirs = Vec::new();
    let deps = profile.join(DEPS_DIR);
    if is_real_dir(&deps) {
        dirs.push(deps);
    }
    let build = profile.join(BUILD_DIR);
    if !is_real_dir(&build) {
        return Ok(dirs);
    }
    for unit in read_per_unit_dirs(&build)? {
        let out = unit.path.join(UNIT_OUT_DIR);
        if is_real_dir(&out) && is_compile_out_dir(profile, &out) {
            dirs.push(out);
        }
    }
    Ok(dirs)
}

fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir())
}

fn real_dirs(dir: &Path) -> io::Result<Vec<String>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_dir()
            && let Ok(name) = entry.file_name().into_string()
        {
            names.push(name);
        }
    }
    Ok(names)
}

#[cfg(test)]
#[path = "cargo_build_dir_tests.rs"]
mod tests;
