//! One daemon owns the home. Writers hold its spawn gate; readers see a complete
//! snapshot on every request, including requests in an already running turn.
//! Every read and write first proves the home it goes through, and works on
//! that opened directory, so nothing can be swapped between check and use.
use super::{
    RouteRefusal,
    catalog::{self, Route, Slot},
};
use crate::vault::SecretString;
use chrono::{DateTime, Utc};
use nix::errno::Errno;
use nix::fcntl::{OFlag, openat, renameat};
use nix::sys::stat::Mode;
use nix::unistd::{UnlinkatFlags, unlinkat};
use rsi_common::harness_keys::{KeyStatus, POLICY, valid_key};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions, Permissions};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use zeroize::{Zeroize, Zeroizing};

type Check<T> = Result<T, RouteRefusal>;
type Entries = BTreeMap<Slot, Entry>;
static PLACE: OnceLock<Place> = OnceLock::new();

struct Place {
    home: PathBuf,
    /// The home as the operator named it, before links were followed.
    named: PathBuf,
    /// Whether a core dump of this process leaves its memory out.
    memory_excluded: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    route: String,
    origin: String,
    set_at: DateTime<Utc>,
    key: String,
}

impl Drop for Entry {
    fn drop(&mut self) {
        self.key.zeroize();
    }
}

fn unavailable() -> RouteRefusal {
    RouteRefusal::new(
        "harness_key_store_unavailable",
        "check the private Harness key file and Seed home",
    )
}

fn pending() -> String {
    format!("{}.pending", POLICY.filename)
}

/// The one path of the store, for messages and presence checks.
pub fn store_path() -> Check<PathBuf> {
    Ok(place()?.home.join(&POLICY.filename))
}

pub(super) fn initialize(home: &Path, named: &Path, memory_excluded: bool) -> std::io::Result<()> {
    rsi_common::identity::check_not_old_harness(&home.join(pending()))
        .map_err(std::io::Error::other)?;
    let place = Place {
        home: home.to_owned(),
        // A trailing separator would make a link look like its target.
        named: named.components().collect(),
        memory_excluded,
    };
    // The home lock excludes writers. A killed writer may have left its
    // uncommitted file. An unsafe home is refused by each later call instead.
    if let Ok(dir) = directory(&place) {
        discard(&dir)?;
    }
    assert!(PLACE.set(place).is_ok(), "one Seed home per daemon");
    Ok(())
}

fn place() -> Check<&'static Place> {
    PLACE.get().ok_or_else(unavailable)
}

/// The opened home, proven to be the operator's own private directory. Its
/// mode and owner are the operator's to change, never this daemon's.
fn directory(place: &Place) -> Check<File> {
    let unsafe_home = |detail| RouteRefusal::new("harness_key_home_unsafe", detail);
    let home = place.home.display();
    for path in [&place.named, &place.home] {
        if std::fs::symlink_metadata(path).is_ok_and(|m| m.is_symlink()) {
            return Err(unsafe_home(format!(
                "{} is a symbolic link; start Seed with the real directory, as in --home '{}'",
                path.display(),
                std::fs::canonicalize(path)
                    .unwrap_or_else(|_| path.clone())
                    .display()
            )));
        }
    }
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_NOFOLLOW)
        .open(&place.home)
        .map_err(|_| unsafe_home(format!("{home} cannot be opened as a directory")))?;
    let meta = dir.metadata().map_err(|_| unavailable())?;
    if meta.uid() != nix::unistd::Uid::effective().as_raw() {
        return Err(unsafe_home(format!(
            "{home} belongs to another user; run: sudo chown \"$(id -un)\" '{home}'"
        )));
    }
    if meta.mode() & 0o077 != 0 {
        return Err(unsafe_home(format!(
            "{home} is open to group or others; run: chmod 700 '{home}'"
        )));
    }
    Ok(dir)
}

fn outside_repository(home: &Path) -> Check<()> {
    for dir in home.ancestors() {
        if dir.join(".git").try_exists().map_err(|_| unavailable())?
            || (dir.join("HEAD").is_file() && dir.join("objects").is_dir())
        {
            return Err(RouteRefusal::new(
                "harness_key_home_in_repository",
                format!(
                    "{} is inside a repository; use a Seed home outside any",
                    home.display()
                ),
            ));
        }
    }
    Ok(())
}

fn memory_excluded(place: &Place) -> Check<()> {
    if place.memory_excluded {
        return Ok(());
    }
    Err(RouteRefusal::new(
        "harness_key_core_dumps_unprotected",
        "a core dump of this daemon could hold its memory (/proc is not writable), \
         so it neither stores nor reads a key",
    ))
}

fn entries(dir: &File) -> Check<Entries> {
    let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
    let file = match openat(dir, POLICY.filename.as_str(), flags, Mode::empty()) {
        Ok(file) => File::from(file),
        Err(Errno::ENOENT) => return Ok(Entries::new()),
        Err(_) => return Err(unavailable()),
    };
    let meta = file.metadata().map_err(|_| unavailable())?;
    if !meta.is_file()
        || meta.nlink() != 1
        || meta.mode() & 0o7777 != 0o600
        || meta.uid() != nix::unistd::Uid::effective().as_raw()
    {
        return Err(unavailable());
    }
    let mut buf = Zeroizing::new(Vec::new());
    file.take(POLICY.max_store_bytes as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|_| unavailable())?;
    if buf.len() > POLICY.max_store_bytes {
        return Err(unavailable());
    }
    let entries: Entries = serde_json::from_slice(&buf).map_err(|_| unavailable())?;
    if entries.values().any(|e| !valid_key(&e.key)) {
        return Err(unavailable());
    }
    Ok(entries)
}

/// Remove an uncommitted file, whatever it is, without following it.
fn discard(dir: &File) -> std::io::Result<()> {
    match unlinkat(dir, pending().as_str(), UnlinkatFlags::NoRemoveDir) {
        Ok(()) | Err(Errno::ENOENT) => Ok(()),
        Err(errno) => Err(errno.into()),
    }
}

fn write(dir: &File, entries: &Entries) -> std::io::Result<()> {
    let bytes = Zeroizing::new(serde_json::to_vec(entries)?);
    if bytes.len() > POLICY.max_store_bytes {
        return Err(ErrorKind::InvalidData.into());
    }
    discard(dir)?;
    let flags = OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW;
    let mut temp = File::from(openat(
        dir,
        pending().as_str(),
        flags | OFlag::O_CLOEXEC,
        Mode::S_IRUSR | Mode::S_IWUSR,
    )?);
    let written = temp
        .set_permissions(Permissions::from_mode(0o600))
        .and_then(|()| temp.write_all(&bytes))
        .and_then(|()| temp.sync_all())
        .and_then(|()| {
            renameat(dir, pending().as_str(), dir, POLICY.filename.as_str()).map_err(Into::into)
        });
    if written.is_err() {
        let _ = discard(dir);
    }
    written.and_then(|()| dir.sync_all())
}

fn origin(endpoint: &str) -> Check<String> {
    let invalid = || RouteRefusal::new("harness_endpoint_invalid", "invalid Harness endpoint");
    let url = reqwest::Url::parse(endpoint).map_err(|_| invalid())?;
    let origin = url.origin();
    if !origin.is_tuple() || !url.username().is_empty() || url.password().is_some() {
        return Err(invalid());
    }
    Ok(origin.ascii_serialization())
}

/// Whether any key is stored. A home with no store file holds none, whatever
/// its mode; a store that is there is read, and so is proven first.
pub fn any_set() -> Check<bool> {
    let place = place()?;
    match std::fs::symlink_metadata(place.home.join(&POLICY.filename)) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        _ => Ok(!entries(&directory(place)?)?.is_empty()),
    }
}

pub fn status() -> Check<Vec<KeyStatus>> {
    let routes = &catalog::get()?.routes;
    let entries = entries(&directory(place()?)?)?;
    let row = |route: &str, slot: &Slot, entry: Option<&Entry>| KeyStatus {
        route: route.to_owned(),
        slot: slot.0.clone(),
        is_set: entry.is_some(),
        set_at: entry.map(|e| e.set_at),
    };
    // A key whose route left the data stays listed, so it can be cleared.
    let orphans = entries
        .iter()
        .filter(|(slot, _)| routes.iter().all(|route| route.slot != **slot))
        .map(|(slot, entry)| row(&entry.route, slot, Some(entry)));
    Ok(routes
        .iter()
        .map(|route| row(&route.id, &route.slot, entries.get(&route.slot)))
        .chain(orphans)
        .collect())
}

pub fn update(id: &str, key: Option<String>) -> Check<()> {
    let route = catalog::get()?.routes.iter().find(|r| r.id == id);
    let unknown =
        || RouteRefusal::new("harness_route_unknown", "choose a configured Harness route");
    if key.is_some() && route.is_none() {
        return Err(unknown());
    }
    let place = place()?;
    let dir = directory(place)?;
    let mut entries = entries(&dir)?;
    if let Some((key, route)) = key.zip(route) {
        if !valid_key(&key) {
            return Err(RouteRefusal::new(
                "harness_key_invalid",
                "enter a single nonempty API key without whitespace",
            ));
        }
        if route.unavailable {
            return Err(unavailable());
        }
        memory_excluded(place)?;
        outside_repository(&place.home)?;
        entries.insert(
            route.slot.clone(),
            Entry {
                route: id.into(),
                origin: origin(&route.endpoint)?,
                set_at: Utc::now(),
                key,
            },
        );
    } else {
        // By configured route; for a removed one, by its id or slot.
        let before = entries.len();
        entries.retain(|slot, entry| {
            entry.route != id && route.map_or(slot.0 != id, |route| *slot != route.slot)
        });
        if entries.len() == before {
            return route.map(|_| ()).ok_or_else(unknown);
        }
    }
    write(&dir, &entries).map_err(|_| unavailable())
}

#[derive(Clone)]
pub struct RouteKey(pub(super) &'static Route);

impl RouteKey {
    pub(crate) fn resolve(&self, url: &str) -> Check<SecretString> {
        let route = self.0;
        let help = format!("use seed key set {} or press F8 in Seed", route.id);
        let missing = || {
            RouteRefusal::new(
                "harness_credential_missing",
                format!("no {} API key is configured, {help}", route.display_name),
            )
        };
        if route.unavailable {
            return Err(missing());
        }
        let place = place()?;
        memory_excluded(place)?;
        let dir = directory(place)?;
        outside_repository(&place.home)?;
        let mut entry = entries(&dir)?.remove(&route.slot).ok_or_else(missing)?;
        if entry.route != route.id || entry.origin != origin(url)? {
            return Err(RouteRefusal::new(
                "harness_credential_origin_changed",
                format!("route or endpoint changed, {help}"),
            ));
        }
        Ok(SecretString::new(std::mem::take(&mut entry.key)))
    }
}

#[cfg(test)]
mod tests {
    use super::origin;

    #[test]
    fn origin_refuses_an_opaque_origin_or_userinfo_9680() {
        assert_eq!(
            origin("https://Example.test:443/api/v1").unwrap(),
            "https://example.test"
        );
        for endpoint in [
            "data:text/plain,hello",
            "file:///var/tmp/x",
            "https://user@example.test/v1",
            "https://:secret@example.test/v1",
        ] {
            assert!(origin(endpoint).is_err(), "{endpoint}");
        }
    }
}
