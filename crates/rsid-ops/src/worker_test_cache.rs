//! Reclaim superseded test executables after a green worker scoped_test (#4097).
//!
//! Cargo fingerprints identify test artifacts; ordinary binaries, libraries and
//! dependency metadata stay warm. Keep the newest executable of each package /
//! test kind / target. Older feature configurations may need relinking later.
//! Locks cover admission, shard execution and Cargo builds before any deletion.

use std::io;
use std::path::Path;
#[cfg(unix)]
use {
    crate::target_directory as dir,
    nix::sys::stat::SFlag,
    rsi_common::cargo_build_dir::{
        BUILD_DIR, BuildEntry, DEPS_DIR, FINGERPRINT_DIR, UNIT_FINGERPRINT_DIR, UNIT_OUT_DIR,
        classify_build_entry, is_unit_hash,
    },
    std::{
        collections::BTreeMap,
        fs::File,
        path::PathBuf,
        time::{Duration, Instant},
    },
};

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub removed: usize,
    pub bytes: u64,
    pub busy: bool,
}

#[cfg(unix)]
struct Executable {
    path: PathBuf,
    modified: i128,
    bytes: u64,
    identity: (u64, u64),
    parent: (u64, u64),
}

#[cfg(unix)]
impl Executable {
    fn pin_parent(&self, debug: &File) -> io::Result<Option<File>> {
        use std::os::unix::fs::MetadataExt;
        let mut parent = debug.try_clone()?;
        for component in self.path.parent().unwrap().iter() {
            let Some(child) = dir::child(&parent, component)? else {
                return Ok(None);
            };
            parent = child;
        }
        let meta = parent.metadata()?;
        Ok(((meta.dev(), meta.ino()) == self.parent).then_some(parent))
    }
}

#[cfg(not(unix))]
pub fn prune(_target: &Path) -> io::Result<Report> {
    Ok(Report::default())
}

#[cfg(unix)]
pub fn prune(target: &Path) -> io::Result<Report> {
    prune_with_discovery(target, || {})
}

#[cfg(unix)]
fn prune_with_discovery(target: &Path, discovered: impl FnOnce()) -> io::Result<Report> {
    use crate::release_target::{ARTIFACT_LOCK, SCOPED_LOCK};
    let started = Instant::now();
    let Some(root) = dir::open_target(target)? else {
        return Ok(Report::default());
    };
    let Some(debug) = dir::child(&root, "debug".as_ref())? else {
        return Ok(Report::default());
    };
    let deps = dir::child(&debug, DEPS_DIR.as_ref())?;
    let fingerprints = dir::child(&debug, FINGERPRINT_DIR.as_ref())?;
    let build = dir::child(&debug, BUILD_DIR.as_ref())?;
    let flat = deps.as_ref().zip(fingerprints.as_ref());
    if flat.is_none() && build.is_none() {
        return Ok(Report::default());
    }
    let Some(_admission) = dir::admission(target, &root)? else {
        return Ok(Report {
            busy: true,
            ..Report::default()
        });
    };
    let mut locks = Vec::new();
    for (parent, name) in [
        (&root, ARTIFACT_LOCK),
        (&root, SCOPED_LOCK),
        (&debug, ".cargo-lock"),
    ] {
        let Some(Some(file)) = dir::lock(parent, name, true)? else {
            return Ok(Report {
                busy: true,
                ..Report::default()
            });
        };
        locks.push(file);
    }
    if !dir::beneath(&root, &debug, 1)? {
        return Ok(Report::default());
    }

    let mut groups = Groups::new();
    let mut seen = 0_usize;
    let mut bounded = || {
        seen += 1;
        seen > 20_000 || started.elapsed() > Duration::from_secs(5)
    };
    if let Some((deps, fingerprints)) = flat {
        for entry in dir::names(fingerprints)? {
            if bounded() {
                return Ok(Report::default());
            }
            let unit = entry?;
            let Some((package, hash)) = unit.to_str().and_then(|name| name.rsplit_once('-')) else {
                continue;
            };
            if hash.len() != 16 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
                continue;
            }
            if let Some(markers) = dir::child(fingerprints, &unit)? {
                collect_executables(
                    &markers,
                    deps,
                    Path::new(DEPS_DIR),
                    package,
                    hash,
                    &mut groups,
                )?;
            }
        }
    }
    if let Some(build) = &build {
        for package in dir::names(build)? {
            if started.elapsed() > Duration::from_secs(5) {
                return Ok(Report::default());
            }
            let package = package?;
            let Some(name) = package.to_str().filter(|name| {
                matches!(classify_build_entry(name), Some(BuildEntry::PackageDir(_)))
            }) else {
                continue;
            };
            if bounded() {
                return Ok(Report::default());
            }
            let Some(package_dir) = dir::child(build, &package)? else {
                continue;
            };
            for unit in dir::names(&package_dir)? {
                if bounded() {
                    return Ok(Report::default());
                }
                let unit = unit?;
                let Some(hash) = unit.to_str().filter(|hash| is_unit_hash(hash)) else {
                    continue;
                };
                let Some(unit) = dir::child(&package_dir, &unit)? else {
                    continue;
                };
                let Some(markers) = dir::child(&unit, UNIT_FINGERPRINT_DIR.as_ref())? else {
                    continue;
                };
                let Some(out) = dir::child(&unit, UNIT_OUT_DIR.as_ref())? else {
                    continue;
                };
                let relative = Path::new(BUILD_DIR)
                    .join(name)
                    .join(hash)
                    .join(UNIT_OUT_DIR);
                collect_executables(&markers, &out, &relative, name, hash, &mut groups)?;
            }
        }
    }
    let mut stale = Vec::new();
    for mut group in groups.into_values() {
        group.sort_by(|a, b| {
            b.modified
                .cmp(&a.modified)
                .then_with(|| a.path.cmp(&b.path))
        });
        for old in group.into_iter().skip(1).take(128 - stale.len()) {
            if let Some(parent) = old.pin_parent(&debug)? {
                stale.push((parent, old));
            }
        }
        if stale.len() == 128 {
            break;
        }
    }
    discovered();
    let mut report = Report::default();
    for (parent, old) in stale {
        let name = old.path.file_name().unwrap();
        if !dir::beneath(&root, &parent, old.path.components().count())?
            || !dir::stat(&parent, name)?.is_some_and(|st| dir::identity(&st) == old.identity)
        {
            continue;
        }
        match nix::unistd::unlinkat(&parent, name, nix::unistd::UnlinkatFlags::NoRemoveDir) {
            Ok(()) => {
                report.removed += 1;
                report.bytes += old.bytes;
            }
            Err(nix::errno::Errno::ENOENT) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(report)
}

#[cfg(unix)]
type Groups = BTreeMap<(String, String), Vec<Executable>>;

#[cfg(unix)]
fn collect_executables(
    markers: &File,
    outputs: &File,
    relative: &Path,
    package: &str,
    hash: &str,
    groups: &mut Groups,
) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let parent = outputs.metadata()?;
    for marker in dir::names(markers)?.take(64) {
        let marker = marker?;
        if !dir::stat(markers, &marker)?.is_some_and(|st| dir::file_type(&st) == SFlag::S_IFREG) {
            continue;
        }
        let Some(name) = marker.to_str().and_then(|name| name.strip_suffix(".json")) else {
            continue;
        };
        let Some(test_name) = ["test-integration-test-", "test-lib-", "test-bin-"]
            .iter()
            .find_map(|prefix| name.strip_prefix(prefix))
        else {
            continue;
        };
        if test_name.is_empty()
            || !test_name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            continue;
        }
        let stem = format!("{}-{hash}", test_name.replace('-', "_"));
        for suffix in ["", ".exe"] {
            let file = format!("{stem}{suffix}");
            if let Some(st) = dir::stat(outputs, file.as_ref())?
                && dir::file_type(&st) == SFlag::S_IFREG
            {
                groups
                    .entry((package.to_owned(), name.to_owned()))
                    .or_default()
                    .push(Executable {
                        path: relative.join(file),
                        identity: dir::identity(&st),
                        parent: (parent.dev(), parent.ino()),
                        bytes: st.st_size as u64,
                        modified: dir::mtime(&st),
                    });
            }
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::{
        fs::{self, OpenOptions},
        time::SystemTime,
    };

    #[cfg(unix)]
    #[test]
    fn prune_finishes_in_the_discovered_directory_7864() {
        for move_root in [true, false] {
            let root = crate::test_support::disk_backed_tempdir("cache-parent-identity");
            let target = root.path().join("target");
            let old_hash = "0000000000000001";
            let old =
                per_unit_executable(&target, old_hash, "test-lib-rsid", SystemTime::UNIX_EPOCH);
            let new = per_unit_executable(
                &target,
                "0000000000000002",
                "test-lib-rsid",
                SystemTime::now(),
            );
            let neighbor = root.path().join("neighbor");
            fs::create_dir(&neighbor).unwrap();
            fs::write(neighbor.join("keep"), b"neighbor").unwrap();
            let original = if move_root {
                target.clone()
            } else {
                target.join("debug")
            };
            let moved = original.with_file_name("held");
            let report = prune_with_discovery(&target, || {
                fs::rename(&original, &moved).unwrap();
                fs::rename(&neighbor, &original).unwrap();
            })
            .unwrap();
            assert_eq!(
                report,
                Report {
                    removed: 1,
                    bytes: 15,
                    busy: false
                }
            );
            let old_parent = moved
                .join(old.strip_prefix(&original).unwrap())
                .parent()
                .unwrap()
                .to_owned();
            assert_eq!(fs::read_dir(old_parent).unwrap().count(), 0);
            assert_eq!(
                fs::read(moved.join(new.strip_prefix(&original).unwrap())).unwrap(),
                b"test executable"
            );
            assert_eq!(fs::read_dir(&original).unwrap().count(), 1);
            assert_eq!(fs::read(original.join("keep")).unwrap(), b"neighbor");
        }
    }

    fn executable(target: &Path, hash: &str, marker: &str, modified: SystemTime) -> PathBuf {
        let fingerprint = target.join(format!("debug/.fingerprint/rsid-{hash}"));
        fs::create_dir_all(&fingerprint).unwrap();
        fs::write(fingerprint.join(format!("{marker}.json")), "{}").unwrap();
        let name = marker
            .strip_prefix("test-integration-test-")
            .or_else(|| marker.strip_prefix("test-lib-"))
            .or_else(|| marker.strip_prefix("test-bin-"))
            .unwrap();
        let deps = target.join("debug/deps");
        fs::create_dir_all(&deps).unwrap();
        let path = deps.join(format!("{name}-{hash}{}", std::env::consts::EXE_SUFFIX));
        fs::write(&path, "test executable").unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(modified))
            .unwrap();
        path
    }

    #[test]
    fn keeps_latest_per_test_target_and_non_test_artifacts() {
        let root = crate::test_support::disk_backed_tempdir("worker-test-cache");
        let target = root.path();
        let old_time = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(10);
        let new_time = old_time + std::time::Duration::from_secs(10);
        executable(target, "0000000000000001", "test-lib-rsid", old_time);
        let newest = executable(target, "0000000000000002", "test-lib-rsid", new_time);
        let integration = executable(
            target,
            "0000000000000003",
            "test-integration-test-api",
            old_time,
        );
        let binary = executable(target, "0000000000000004", "test-bin-rsid", old_time);
        let library = target.join("debug/deps/librsid-0000000000000001.rlib");
        fs::write(&library, "library").unwrap();
        let harness = target.join(".rsi-tmp/output");
        fs::create_dir_all(harness.parent().unwrap()).unwrap();
        fs::write(&harness, "active harness").unwrap();
        assert_eq!(
            prune(target).unwrap(),
            Report {
                removed: 1,
                bytes: 15,
                busy: false
            }
        );
        for path in [newest, integration, binary, library, harness] {
            assert!(path.is_file(), "{}", path.display());
        }
        assert_eq!(prune(target).unwrap(), Report::default());
    }

    #[test]
    fn held_admission_or_cargo_lock_retains_both_generations() {
        let root = crate::test_support::disk_backed_tempdir("worker-cache-lock");
        let a = executable(
            root.path(),
            "0000000000000001",
            "test-lib-rsid",
            SystemTime::UNIX_EPOCH,
        );
        let b = executable(
            root.path(),
            "0000000000000002",
            "test-lib-rsid",
            SystemTime::now(),
        );
        for lock in [
            ".seed-job-admission.lock",
            ".rsid-test-shards.lock",
            "debug/.cargo-lock",
        ] {
            let held = OpenOptions::new()
                .create(true)
                .read(true)
                .append(true)
                .open(root.path().join(lock))
                .unwrap();
            held.lock().unwrap();
            assert!(prune(root.path()).unwrap().busy);
            assert!(a.is_file() && b.is_file());
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_layout_keeps_external_executables() {
        let root = crate::test_support::disk_backed_tempdir("worker-cache-symlink");
        let external = root.path().join("external");
        let a = executable(
            &external,
            "0000000000000001",
            "test-lib-rsid",
            SystemTime::UNIX_EPOCH,
        );
        let b = executable(
            &external,
            "0000000000000002",
            "test-lib-rsid",
            SystemTime::now(),
        );
        let target = root.path().join("target");
        fs::create_dir(&target).unwrap();
        std::os::unix::fs::symlink(external.join("debug"), target.join("debug")).unwrap();
        assert_eq!(prune(&target).unwrap(), Report::default());
        assert!(a.is_file() && b.is_file());
    }

    fn per_unit_executable(
        target: &Path,
        hash: &str,
        marker: &str,
        modified: SystemTime,
    ) -> PathBuf {
        let unit = target.join(format!("debug/build/rsid/{hash}"));
        fs::create_dir_all(unit.join("fingerprint")).unwrap();
        fs::write(unit.join(format!("fingerprint/{marker}.json")), "{}").unwrap();
        let name = marker
            .strip_prefix("test-integration-test-")
            .or_else(|| marker.strip_prefix("test-lib-"))
            .or_else(|| marker.strip_prefix("test-bin-"))
            .unwrap();
        fs::create_dir_all(unit.join("out")).unwrap();
        let path = unit.join(format!("out/{name}-{hash}{}", std::env::consts::EXE_SUFFIX));
        fs::write(&path, "test executable").unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(modified))
            .unwrap();
        path
    }

    #[test]
    fn keeps_latest_per_test_target_in_the_per_unit_layout_7839() {
        let root = crate::test_support::disk_backed_tempdir("worker-test-cache-per-unit");
        let target = root.path();
        let old_time = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(10);
        let new_time = old_time + std::time::Duration::from_secs(10);
        let oldest = per_unit_executable(target, "0000000000000001", "test-lib-rsid", old_time);
        let newest = per_unit_executable(target, "0000000000000002", "test-lib-rsid", new_time);
        let integration = per_unit_executable(
            target,
            "0000000000000003",
            "test-integration-test-api",
            old_time,
        );
        let library =
            target.join("debug/build/rsid/0000000000000001/out/librsid-0000000000000001.rlib");
        fs::write(&library, "library").unwrap();
        fs::create_dir_all(target.join("debug/build/rsid/0000000000000009/out")).unwrap();
        assert_eq!(
            prune(target).unwrap(),
            Report {
                removed: 1,
                bytes: 15,
                busy: false
            }
        );
        assert!(!oldest.exists());
        for path in [newest, integration, library] {
            assert!(path.is_file(), "{}", path.display());
        }
        assert_eq!(prune(target).unwrap(), Report::default());
    }

    #[test]
    fn a_mixed_target_keeps_the_newest_generation_across_both_layouts_7839() {
        let root = crate::test_support::disk_backed_tempdir("worker-test-cache-mixed");
        let target = root.path();
        let old_time = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(10);
        let new_time = old_time + std::time::Duration::from_secs(10);
        let flat = executable(target, "0000000000000001", "test-lib-rsid", old_time);
        let per_unit = per_unit_executable(target, "0000000000000002", "test-lib-rsid", new_time);
        assert_eq!(prune(target).unwrap().removed, 1);
        assert!(!flat.exists());
        assert!(per_unit.is_file());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_per_unit_build_directory_keeps_external_executables_7839() {
        let root = crate::test_support::disk_backed_tempdir("worker-cache-per-unit-symlink");
        let external = root.path().join("external");
        let a = per_unit_executable(
            &external,
            "0000000000000001",
            "test-lib-rsid",
            SystemTime::UNIX_EPOCH,
        );
        let b = per_unit_executable(
            &external,
            "0000000000000002",
            "test-lib-rsid",
            SystemTime::now(),
        );
        let target = root.path().join("target");
        fs::create_dir_all(target.join("debug")).unwrap();
        std::os::unix::fs::symlink(external.join("debug/build"), target.join("debug/build"))
            .unwrap();
        std::os::unix::fs::symlink(
            external.join("debug/build/rsid"),
            external.join("debug/build/linked"),
        )
        .unwrap();
        assert_eq!(prune(&target).unwrap(), Report::default());
        assert!(a.is_file() && b.is_file());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_per_unit_out_directory_keeps_the_external_executable_7858() {
        let root = crate::test_support::disk_backed_tempdir("worker-cache-linked-out");
        let external = root.path().join("external");
        let foreign = per_unit_executable(
            &external,
            "0000000000000001",
            "test-lib-rsid",
            SystemTime::UNIX_EPOCH,
        );
        let target = root.path().join("target");
        let old_unit = target.join("debug/build/rsid/0000000000000001");
        fs::create_dir_all(old_unit.join("fingerprint")).unwrap();
        fs::write(old_unit.join("fingerprint/test-lib-rsid.json"), "{}").unwrap();
        std::os::unix::fs::symlink(foreign.parent().unwrap(), old_unit.join("out")).unwrap();
        let local = per_unit_executable(
            &target,
            "0000000000000002",
            "test-lib-rsid",
            SystemTime::now(),
        );
        assert_eq!(prune(&target).unwrap(), Report::default());
        assert!(foreign.is_file() && local.is_file());
    }
}
