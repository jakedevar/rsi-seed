use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use nix::errno::Errno;
use nix::sys::stat::{Mode, SFlag, mkdirat};
use nix::unistd::{UnlinkatFlags, unlinkat};
use rsi_common::cargo_build_dir::{
    BUILD_DIR, FINGERPRINT_DIR, UNIT_FINGERPRINT_DIR, is_package_dir_name, is_unit_hash,
};

use super::{
    ADMISSION_LOCK, ARTIFACT_LOCK, CARGO_OUTPUT, CapOutcome, FileLock, GUARD_TARGET_IDLE,
    MAX_SCAN_ENTRIES, STANDALONE_TARGET_MAX_BYTES, cleanup,
};
use crate::target_directory as dir;

fn children(root: &File) -> io::Result<impl Iterator<Item = io::Result<(OsString, File)>> + '_> {
    Ok(dir::names(root)?.filter_map(|name| {
        let name = match name {
            Ok(name) => name,
            Err(error) => return Some(Err(error)),
        };
        dir::child(root, &name)
            .transpose()
            .map(|child| child.map(|child| (name, child)))
    }))
}

fn cargo_profile(profile: &File) -> io::Result<bool> {
    if dir::child(profile, FINGERPRINT_DIR.as_ref())?.is_some() {
        return Ok(true);
    }
    let Some(build) = dir::child(profile, BUILD_DIR.as_ref())? else {
        return Ok(false);
    };
    for package in children(&build)? {
        let (name, package) = package?;
        if name.to_str().is_some_and(is_package_dir_name) {
            for unit in children(&package)? {
                let (name, unit) = unit?;
                if name.to_str().is_some_and(is_unit_hash)
                    && dir::child(&unit, UNIT_FINGERPRINT_DIR.as_ref())?.is_some()
                {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

#[derive(Default)]
pub(super) struct Profiles {
    pub(super) main: BTreeMap<OsString, File>,
    pub(super) standalone: BTreeMap<PathBuf, File>,
}

impl Profiles {
    pub(super) fn discover(target: &File) -> io::Result<Self> {
        let mut found = Self::default();
        for child in children(target)? {
            let (name, child) = child?;
            if name == "release" || name == "debug" {
                found.main.insert(name, child);
            } else if !CARGO_OUTPUT.iter().any(|known| name == *known) {
                if cargo_profile(&child)? {
                    found.main.insert(name, child);
                } else if dir::stat(&child, "CACHEDIR.TAG".as_ref())?
                    .is_some_and(|st| dir::file_type(&st) == SFlag::S_IFREG)
                {
                    for nested in children(&child)? {
                        let (profile, nested) = nested?;
                        if cargo_profile(&nested)? {
                            found
                                .standalone
                                .insert(Path::new(&name).join(profile), nested);
                        }
                    }
                }
            }
        }
        Ok(found)
    }
}

struct Target {
    root: File,
    profiles: Profiles,
    bytes: u64,
    standalone_bytes: u64,
}

impl Target {
    fn prepare(root: File, locks: &mut Vec<FileLock>) -> io::Result<Option<Self>> {
        let profiles = Profiles::discover(&root)?;
        for (parent, name) in [(&root, ARTIFACT_LOCK), (&root, ".cargo-lock")]
            .into_iter()
            .chain(
                profiles
                    .main
                    .values()
                    .chain(profiles.standalone.values())
                    .map(|profile| (profile, ".cargo-lock")),
            )
        {
            let Some(file) = dir::lock(parent, name, false)? else {
                return Ok(None);
            };
            locks.extend(file);
        }
        Ok(Some(Self {
            root,
            profiles,
            bytes: 0,
            standalone_bytes: 0,
        }))
    }

    fn measure(&mut self) -> io::Result<()> {
        let root = &self.root;
        let profiles = &self.profiles;
        let size =
            |dir: &File| -> io::Result<u64> { Ok(cleanup::measure(dir)?.unwrap_or(u64::MAX)) };
        let mut bytes = 0u64;
        for profile in profiles.main.values() {
            bytes = bytes.saturating_add(size(profile)?);
        }
        for name in CARGO_OUTPUT.map(OsStr::new) {
            if profiles.main.contains_key(name) {
                continue;
            }
            if let Some(stat) = dir::stat(root, name)? {
                let count = if dir::file_type(&stat) == SFlag::S_IFDIR {
                    let Some(child) = dir::child(root, name)? else {
                        continue;
                    };
                    size(&child)?
                } else {
                    stat.st_size as u64
                };
                bytes = bytes.saturating_add(count);
            }
        }
        let mut standalone_bytes = 0u64;
        for profile in profiles.standalone.values() {
            standalone_bytes = standalone_bytes.saturating_add(size(profile)?);
        }
        self.bytes = bytes;
        self.standalone_bytes = standalone_bytes;
        Ok(())
    }

    fn clear_main(&self) -> io::Result<usize> {
        let mut retained = clear_profiles(&self.root, self.profiles.main.values(), 1)?;
        for name in CARGO_OUTPUT.map(OsStr::new) {
            if self.profiles.main.contains_key(name) {
                continue;
            }
            let Some(stat) = dir::stat(&self.root, name)? else {
                continue;
            };
            if dir::file_type(&stat) == SFlag::S_IFDIR {
                let Some(child) = dir::child(&self.root, name)? else {
                    continue;
                };
                if cleanup::contains_git(&child) || name == "debug" || name == "release" {
                    retained += 1;
                } else {
                    cleanup::remove_directory(&self.root, name, child)?;
                }
            } else {
                unlinkat(&self.root, name, UnlinkatFlags::NoRemoveDir)?;
            }
        }
        Ok(retained)
    }

    fn idle(&self, now: SystemTime) -> bool {
        let Ok(file) = self.root.try_clone() else {
            return false;
        };
        let root = cap_std::fs::Dir::from_std_file(file);
        self.bytes > 0
            && crate::stray_target_reclaim::newest_write_in(&root, MAX_SCAN_ENTRIES, None)
                .is_ok_and(|latest| {
                    now.duration_since(latest)
                        .is_ok_and(|age| age >= GUARD_TARGET_IDLE)
                })
    }
}

fn clear_profiles<'a>(
    root: &File,
    profiles: impl Iterator<Item = &'a File>,
    depth: usize,
) -> io::Result<usize> {
    let mut retained = 0;
    for profile in profiles {
        if !dir::beneath(root, profile, depth)? || cleanup::contains_git(profile) {
            retained += 1;
        } else {
            cleanup::clear_directory(profile, true)?;
        }
    }
    Ok(retained)
}

pub(super) fn enforce_queue_size_cap_with(
    path: &Path,
    cap: u64,
    held: impl FnOnce(&File) -> bool,
    now: SystemTime,
) -> io::Result<CapOutcome> {
    let root = match dir::open_root(path) {
        Ok(root) => root,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(CapOutcome::Absent),
        Err(error) => return Err(error),
    };
    let (scratch_name, cache_name) = super::QUEUE_CACHE_LOCK.split_once('/').unwrap();
    match mkdirat(&root, scratch_name, Mode::from_bits_truncate(0o777)) {
        Ok(()) | Err(Errno::EEXIST) => {}
        Err(error) => return Err(error.into()),
    }
    let scratch = dir::child(&root, scratch_name.as_ref())?
        .ok_or_else(|| io::Error::other("queue scratch is not a real directory"))?;
    let Some(Some(cache)) = dir::lock(&scratch, cache_name, true)? else {
        return Ok(CapOutcome::Busy);
    };
    let Some(admission) = dir::admission(path, &root)? else {
        return Ok(CapOutcome::Busy);
    };
    let mut locks = vec![cache, admission];
    let Some(main) = Target::prepare(root, &mut locks)? else {
        return Ok(CapOutcome::Busy);
    };
    let mut targets = vec![main];
    let guard_name = OsStr::new("repo-guard-checkouts");
    if dir::stat(&targets[0].root, guard_name)?.is_some() {
        let guards = dir::child(&targets[0].root, guard_name)?
            .ok_or_else(|| io::Error::other("queue guard targets are not a real directory"))?;
        for name in dir::names(&guards)? {
            let name = name?;
            if !name.as_encoded_bytes().iter().all(u8::is_ascii_digit) {
                continue;
            }
            let Some(guard) = dir::child(&guards, &name)? else {
                continue;
            };
            if targets.len() > 4096 {
                return Err(io::Error::other("too many queue guard targets"));
            }
            let Some(Some(admission)) = dir::lock(&guard, ADMISSION_LOCK, true)? else {
                return Ok(CapOutcome::Busy);
            };
            locks.push(admission);
            let Some(guard) = Target::prepare(guard, &mut locks)? else {
                return Ok(CapOutcome::Busy);
            };
            targets.push(guard);
        }
    }
    for target in &mut targets {
        target.measure()?;
    }
    let bytes = targets
        .iter()
        .fold(0u64, |total, target| total.saturating_add(target.bytes));
    let standalone_bytes = targets.iter().fold(0u64, |total, target| {
        total.saturating_add(target.standalone_bytes)
    });
    let occupied = || -> io::Result<bool> {
        let root = &targets[0].root;
        if held(root) {
            return Ok(true);
        }
        for guard in &targets[1..] {
            if !dir::beneath(root, &guard.root, 2)? {
                return Ok(true);
            }
        }
        Ok(false)
    };
    if bytes <= cap && standalone_bytes > cap.min(STANDALONE_TARGET_MAX_BYTES) {
        if occupied()? {
            return Ok(CapOutcome::Held {
                bytes: standalone_bytes,
            });
        }
        for target in &targets {
            clear_profiles(&target.root, target.profiles.standalone.values(), 2)?;
        }
        return Ok(CapOutcome::StandalonePruned {
            bytes: standalone_bytes,
        });
    }
    if bytes <= cap {
        let idle: Vec<_> = targets[1..]
            .iter()
            .filter(|target| target.idle(now))
            .collect();
        if idle.is_empty() {
            return Ok(CapOutcome::WithinCap { bytes });
        }
        if occupied()? {
            return Ok(CapOutcome::Held { bytes });
        }
        for target in &idle {
            target.clear_main()?;
        }
        return Ok(CapOutcome::IdleGuardsPruned {
            bytes,
            pruned: idle.len(),
        });
    }
    if occupied()? {
        return Ok(CapOutcome::Held { bytes });
    }
    let mut retained = 0;
    for target in &targets {
        retained += target.clear_main()?;
        retained += clear_profiles(&target.root, target.profiles.standalone.values(), 2)?;
    }
    Ok(CapOutcome::Reclaimed {
        bytes: bytes.saturating_add(standalone_bytes),
        retained,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn per_unit_custom_profiles_and_standalone_targets_are_found_7839() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("queue/target");
        fs::create_dir_all(dir.join("release")).unwrap();
        let unit = "build/app/0123456789abcdef/fingerprint";
        fs::create_dir_all(dir.join("desktop-tauri").join(unit)).unwrap();
        fs::create_dir_all(dir.join("lane/debug").join(unit)).unwrap();
        fs::write(dir.join("lane/CACHEDIR.TAG"), b"Signature: x").unwrap();
        for not_a_profile in [
            "notes/build/app/0123456789abcdef/out",
            "scratch/build/app-0123456789abcdef/fingerprint",
            "lane/copy/build/app/not-a-hash/fingerprint",
        ] {
            fs::create_dir_all(dir.join(not_a_profile)).unwrap();
        }

        let root = cleanup::open(&dir).unwrap().unwrap();
        let profiles = Profiles::discover(&root).unwrap();
        assert_eq!(
            profiles.main.into_keys().collect::<Vec<_>>(),
            ["desktop-tauri", "release"]
        );
        assert_eq!(
            profiles.standalone.into_keys().collect::<Vec<_>>(),
            [PathBuf::from("lane/debug")]
        );
    }
}
