//! What the old harness owns, as an explicit list (#9516, #9517).
//!
//! The seed never uses any of this to find state or to run something. It is
//! read to refuse: a home (`identity::check_home`), a variable (`env_var`), a
//! path a guard, fence, prune or kill path is about to act on ([`Property`]),
//! a unit ([`owns_unit`]), and to take the old harness's variables out of a
//! binary's environment before it does anything ([`enter_process`]).
//!
//! The file uses the standard library only, and no `cfg` of a crate feature.
//! Three binaries of the tree cannot depend on `rsi-common` (it depends on one
//! of them, and two are kept dependency-free on purpose); they include this
//! file by path, so there is still one list and one entry call.
#![allow(dead_code)]

use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

/// The old harness's home directory name under the user's home. It holds the
/// database, the socket, the vault, backups, turns, the install directory and
/// every sandbox worktree.
pub const HOME_DIR_NAME: &str = ".rsi";

/// The directory of sandbox worktrees inside the old home.
pub const SANDBOXES_DIR_NAME: &str = "sandboxes";

/// The old harness's repository checkout, under the user's home.
pub const REPOSITORY_DIR_NAME: &str = "rsi";

/// The shared cargo target the old harness builds into, under the user's home.
pub const SHARED_TARGET_UNDER_USER_HOME: &str = ".cargo/shared-target";

/// The old harness's build volume: build targets, the target pool and the
/// compiler cache of its sessions and jobs.
pub const BUILD_VOLUME: &str = "/srv/rsi-build";

/// What every slice name of the old harness starts with.
pub const SLICE_STEM: &str = "rsi";

/// The old harness's provider and reviewer scopes, and its build budget
/// (including arbitrary tool units). Neither slice is an operator identity.
pub const SLICE_WORKERS: &str = "rsi-workers.slice";
pub const SLICE_BUILD: &str = "rsi-build.slice";

/// Unit names from the old harness at 54767c1d6148 (#9534). Match these
/// independently of slice placement. Jobs without a build environment and
/// detached tools need not run in the build slice.
pub const WORKER_UNIT_PREFIX: &str = "rsi-worker-";
pub const JOB_UNIT_PREFIX: &str = "rsi-job-";
pub const LANDER_UNIT_PREFIX: &str = "rsi-lander-";
// #9621: Include the fallback test service prefix alongside the other tool services.
pub const TOOL_SERVICE_PREFIXES: [&str; 5] = [
    "rsi-scoped-test-",
    "rsi-target-pool-",
    "rsi-canary-runner-",
    "rsi-test-fallback-",
    "repo-guard-detach-",
];

/// The old daemon's service unit.
pub const DAEMON_UNIT: &str = "rsid.service";

/// What the name of every unit and program of the old harness starts with,
/// followed by the end of the name or one of [`NAME_STEM_ENDS`]: `rsid`,
/// `rsid.service`, `rsi.slice`, `rsi-workers.slice`, `rsi-worker-<id>.scope`,
/// `rsi-job-<id>.service`, `rsi-lander-<id>.scope`.
pub const NAME_STEMS: [&str; 2] = ["rsi", "rsid"];

/// What may follow a [`NAME_STEMS`] entry in a name the old harness owns.
pub const NAME_STEM_ENDS: [char; 3] = ['-', '.', '@'];

/// Prefixes of the environment variables the old harness and its
/// predecessors own.
pub const ENV_PREFIXES: [&str; 6] = [
    "RSI_",
    "RSID_",
    "MOTHERSHIP_",
    "MOTHERSHIPD_",
    "FLYWHEEL_",
    "FLYWHL_",
];

/// Prefixes of the seed's own variables (`identity::ENV_PREFIX` and the daemon
/// profile's). [`disinherit`] never removes one: a seed variable that points
/// into the old harness's property must reach the refusal that ends the
/// process, not vanish so that a default is used in its place.
pub const SEED_ENV_PREFIXES: [&str; 2] = ["SEED_", "SEEDD_"];

/// Entries that mark a directory as an old harness home whatever it is
/// called: its database, its worker-scope snapshot, its installed daemon.
pub const HOME_MARKERS: [&str; 3] = ["rsi.db", "rsid-scope.env", "install/rsid"];

/// Whether `name` is an environment variable of the old harness.
#[must_use]
pub fn is_env_name(name: &OsStr) -> bool {
    let name = name.to_string_lossy();
    ENV_PREFIXES.iter().any(|prefix| name.starts_with(prefix))
}

/// Whether `name` is one of the seed's own variables ([`SEED_ENV_PREFIXES`]).
#[must_use]
pub fn is_seed_env_name(name: &OsStr) -> bool {
    let name = name.to_string_lossy();
    SEED_ENV_PREFIXES
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

/// Whether `dir` holds what an old harness home holds.
#[must_use]
pub fn looks_like_home(dir: &Path) -> bool {
    HOME_MARKERS
        .iter()
        .any(|marker| dir.join(marker).symlink_metadata().is_ok())
}

/// Whether `name` (a unit, with or without its suffix, or a program's file
/// name) is one the old harness owns: a [`NAME_STEMS`] entry alone or followed
/// by one of [`NAME_STEM_ENDS`]. The seed's own names start with `seed`, so no
/// name of the seed matches.
#[must_use]
pub fn owns_name(name: &str) -> bool {
    NAME_STEMS.iter().any(|stem| {
        name.strip_prefix(stem)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(NAME_STEM_ENDS))
    })
}

/// Whether the systemd unit `unit` is the old harness's ([`owns_name`]).
#[must_use]
pub fn owns_unit(unit: &str) -> bool {
    owns_name(unit)
}

/// `path` with `.` and `..` folded away, without touching the filesystem.
#[must_use]
pub fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(component);
                }
            }
            other => out.push(other),
        }
    }
    out
}

/// How many symlinks [`resolved`] follows before it stops, as the kernel does.
const MAX_SYMLINKS_FOLLOWED: usize = 40;

/// `path` with every symlink resolved, component by component, so a path that
/// does not exist yet still compares by where it would be created.
///
/// A symlink is followed whether or not its target exists (#9517): a dangling
/// link into the old harness's property leads there the moment the target is
/// created, so it is read with `read_link` and never judged by the link's own
/// place. A component that is missing, or that cannot be read, is kept as
/// written. A relative path is returned unchanged.
#[must_use]
pub fn resolved(path: &Path) -> PathBuf {
    if !path.is_absolute() {
        return path.to_path_buf();
    }
    let mut out = PathBuf::new();
    // The components still to walk, last first.
    let mut pending: Vec<OsString> = Vec::new();
    for component in path.components().rev() {
        match component {
            Component::Prefix(_) | Component::RootDir => out = PathBuf::from(component.as_os_str()),
            other => pending.push(other.as_os_str().to_os_string()),
        }
    }
    if !out.has_root() {
        out.push(Component::RootDir);
    }
    let root = out.clone();
    let mut followed = 0;
    while let Some(part) = pending.pop() {
        if part == "." {
            continue;
        }
        if part == ".." {
            out.pop();
            continue;
        }
        let candidate = out.join(&part);
        let is_link = candidate
            .symlink_metadata()
            .is_ok_and(|meta| meta.file_type().is_symlink());
        if is_link
            && followed < MAX_SYMLINKS_FOLLOWED
            && let Ok(target) = std::fs::read_link(&candidate)
        {
            followed += 1;
            if target.is_absolute() {
                out = root.clone();
            }
            for component in target.components().rev() {
                match component {
                    Component::Prefix(_) | Component::RootDir => {}
                    other => pending.push(other.as_os_str().to_os_string()),
                }
            }
            continue;
        }
        out = candidate;
    }
    out
}

/// Every place the absolute path `path` may mean, without duplicates (#9517):
/// - as written, with `.` and `..` folded and no link followed;
/// - where the kernel finds it: each symlink followed and each `..` applied to
///   what the link led to, which is what a program that opens the path gets
///   (`link/..` behind `link -> ~/.rsi/sandboxes` is `~/.rsi`);
/// - the folded spelling with its links followed, which is what a shell's
///   logical `cd link/..` gets.
///
/// The old harness's property is asked about all of them: folding `..` before
/// following links would hide the second reading, following links only would
/// hide the first.
#[must_use]
pub fn readings(path: &Path) -> Vec<PathBuf> {
    let written = lexical(path);
    let mut readings = Vec::with_capacity(3);
    for reading in [resolved(path), resolved(&written)] {
        if reading != written && !readings.contains(&reading) {
            readings.push(reading);
        }
    }
    readings.insert(0, written);
    readings
}

/// The user's home directories this file can find without a dependency:
/// `HOME`, and the passwd file's entry for the process's user, so that a
/// redirected `HOME` does not hide the old home. (`rsi-common` adds the
/// name-service answer; see `identity::user_homes`.)
#[must_use]
pub fn user_homes() -> Vec<PathBuf> {
    let mut homes = Vec::new();
    #[cfg(unix)]
    if let Some(home) = passwd_file_home() {
        homes.push(home);
    }
    if let Some(home) = std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .filter(|home| home.is_absolute())
        && !homes.contains(&home)
    {
        homes.push(home);
    }
    homes
}

#[cfg(unix)]
fn passwd_file_home() -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let uid = std::fs::metadata("/proc/self").ok()?.uid();
    let passwd = std::fs::read_to_string("/etc/passwd").ok()?;
    passwd.lines().find_map(|line| {
        let mut fields = line.split(':');
        let id = fields.nth(2)?;
        let home = fields.nth(2)?;
        (id.parse::<u32>().ok()? == uid && home.starts_with('/')).then(|| PathBuf::from(home))
    })
}

/// The old harness's property on a host: the roots nothing built from the
/// seed tree may write, prune, kill in, grant to a fence or point a custody
/// command at (invariant part 2 of #9517).
///
/// A path belongs to it by place (it is one of the listed roots or lies
/// inside one, compared with `..` folded and with symlinks resolved) or by
/// content (it lies in a directory that holds [`HOME_MARKERS`], wherever that
/// directory is and whatever it is called).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Property {
    roots: Vec<PathBuf>,
    /// Directories that hold an old home's markers and are nevertheless not
    /// treated as one. Empty outside a test build; see
    /// [`Self::without_what_holds`].
    not_by_content: Vec<PathBuf>,
}

impl Property {
    /// No property at all: for a test that states its own roots.
    #[must_use]
    pub fn none() -> Self {
        Self::default()
    }

    /// The list. For every user home: the old home (with its sandboxes), the
    /// repository checkout and the shared cargo target; and the build volume.
    /// Each root is listed as written and with its symlinks resolved.
    #[must_use]
    pub fn for_user_homes(user_homes: &[PathBuf]) -> Self {
        Self::under_user_homes(user_homes).with_root(Path::new(BUILD_VOLUME))
    }

    /// The part of the list that lies under a user's home: the old home, the
    /// repository checkout and the shared cargo target.
    #[must_use]
    pub fn under_user_homes(user_homes: &[PathBuf]) -> Self {
        let mut property = Self::none();
        for home in user_homes {
            for name in [
                HOME_DIR_NAME,
                REPOSITORY_DIR_NAME,
                SHARED_TARGET_UNDER_USER_HOME,
            ] {
                property = property.with_root(&home.join(name));
            }
        }
        property
    }

    /// The list plus one more root.
    #[must_use]
    pub fn with_root(mut self, root: &Path) -> Self {
        if !root.is_absolute() {
            return self;
        }
        for spelling in readings(root) {
            if !self.roots.contains(&spelling) {
                self.roots.push(spelling);
            }
        }
        self
    }

    /// The list without every root, and every old home recognised by content,
    /// that one of `places` lies in.
    ///
    /// Only a test build calls this, with the places the test process itself
    /// lives in (its temporary directory, working directory and executable):
    /// a test job of the seed tree runs inside an old harness sandbox, where
    /// every scratch directory would rightly be foreign. Nothing else is
    /// taken off the list.
    #[must_use]
    pub fn without_what_holds(mut self, places: &[PathBuf]) -> Self {
        for place in places {
            // Where the kernel finds the place: only that reading says where
            // the test process really lives.
            let place = resolved(place);
            self.roots.retain(|root| !place.starts_with(root));
            for ancestor in place.ancestors() {
                if looks_like_home(ancestor) && !self.not_by_content.iter().any(|p| p == ancestor) {
                    self.not_by_content.push(ancestor.to_path_buf());
                }
            }
        }
        self
    }

    /// The listed roots.
    #[must_use]
    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    /// The root `path` is or lies inside, by place or by content, in any of
    /// its [`readings`]. `None` for a relative path: the caller says what it
    /// is relative to.
    #[must_use]
    pub fn owner_of(&self, path: &Path) -> Option<PathBuf> {
        if !path.is_absolute() {
            return None;
        }
        let readings = readings(path);
        for spelling in &readings {
            if let Some(root) = self.roots.iter().find(|root| spelling.starts_with(root)) {
                return Some(root.clone());
            }
        }
        // By content: a directory above any reading holds what an old home holds.
        readings.iter().find_map(|real| {
            real.ancestors()
                .filter(|ancestor| !self.not_by_content.iter().any(|kept| kept == ancestor))
                .find(|ancestor| looks_like_home(ancestor))
                .map(Path::to_path_buf)
        })
    }

    /// The root `path` is, lies inside or holds. Use it where acting on
    /// `path` acts on everything below it (a recursive delete, a fence grant).
    #[must_use]
    pub fn overlaps(&self, path: &Path) -> Option<PathBuf> {
        if let Some(root) = self.owner_of(path) {
            return Some(root);
        }
        if !path.is_absolute() {
            return None;
        }
        let readings = readings(path);
        self.roots
            .iter()
            .find(|root| readings.iter().any(|reading| root.starts_with(reading)))
            .cloned()
    }

    /// Whether an environment value names a path of the old harness: the
    /// value itself, or one entry of a `:`-separated list.
    #[must_use]
    pub fn owns_env_value(&self, value: &OsStr) -> bool {
        const LONGEST_VALUE_CHECKED: usize = 8192;
        if value.len() > LONGEST_VALUE_CHECKED {
            return false;
        }
        let text = value.to_string_lossy();
        std::iter::once(text.as_ref())
            .chain(text.split(':'))
            .filter(|entry| entry.starts_with('/'))
            .any(|entry| self.owner_of(Path::new(entry)).is_some())
    }
}

/// What [`enter_process`] took out of the environment a binary inherited.
/// Names only: no value of a removed variable is kept.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Disinherited {
    /// Variables removed because the old harness owns the name
    /// ([`ENV_PREFIXES`]): its socket, its session token, its settings.
    pub old_names: Vec<OsString>,
    /// Variables removed because the value is a path inside the old harness's
    /// property (a build target, a temporary directory, a compiler wrapper in
    /// its install directory), whatever the variable is called, except the
    /// seed's own variables, which are refused where they are read.
    pub foreign_valued: Vec<OsString>,
    /// How many `PATH` entries inside the old harness's property were dropped.
    pub path_entries_dropped: usize,
    /// `HOME`, when it is a path inside the old harness's property. It is not
    /// removed: without it the user's home would be found some other way and a
    /// default used where a refusal is due, so [`enter_process`] ends the
    /// process instead ([`FOREIGN_HOME_EXIT_CODE`]).
    pub foreign_home: Option<PathBuf>,
}

/// Exit status of a binary whose `HOME` lies in the old harness's property:
/// `EX_CONFIG`, the status of a refused seed home.
pub const FOREIGN_HOME_EXIT_CODE: i32 = 78;

static DISINHERITED: OnceLock<Disinherited> = OnceLock::new();

/// The one place a binary of the seed tree sheds the old harness: called
/// first in every `main`, before an argument is parsed or a thread exists.
///
/// It removes, from this process's own environment and so from every child's:
/// every variable the old harness owns by name; every other variable whose
/// value is a path inside the old harness's property; and the `PATH` entries
/// inside it. Started from an old harness session, a binary then sees what it
/// would see from a clean login shell. A second call returns the first
/// answer.
///
/// The process must still be single-threaded, because another thread reading
/// the environment while a variable is removed is undefined behaviour. On
/// Linux that is checked, and a process that already has a second thread is
/// ended with status 70 instead.
pub fn enter_process() -> &'static Disinherited {
    enter_process_knowing(&[], |_| {})
}

/// [`enter_process`] for a caller that knows more homes of the user than this
/// file can find by itself (`rsi-common` passes the name service's answer, so
/// that a redirected `HOME` hides nothing on a host whose users are not in the
/// passwd file). `on_refusal` is given the line a refused `HOME` prints.
pub fn enter_process_knowing(
    more_user_homes: &[PathBuf],
    on_refusal: fn(&str),
) -> &'static Disinherited {
    DISINHERITED.get_or_init(|| {
        let mut homes = user_homes();
        for home in more_user_homes {
            if !homes.contains(home) {
                homes.push(home.clone());
            }
        }
        if let Some(threads) = thread_count()
            && threads > 1
        {
            eprintln!(
                "seed: refusing to start: the old harness's variables must be removed before \
                 a second thread exists, and this process already has {threads}"
            );
            std::process::exit(70);
        }
        // SAFETY: this is the first statement of `main`, so no other thread of
        // this process exists (checked above where the platform can tell).
        let report = unsafe { disinherit(&Property::for_user_homes(&homes)) };
        if let Some(home) = &report.foreign_home {
            let line = format!(
                "seed: refusing to start: HOME ({}) lies in the old harness's property; the \
                 seed keeps no state there and uses no default in its place",
                home.display()
            )
            .replace(char::is_control, " ");
            eprintln!("{line}");
            on_refusal(&line);
            std::process::exit(FOREIGN_HOME_EXIT_CODE);
        }
        report
    })
}

/// What [`enter_process`] removed, when it has run in this process.
#[must_use]
pub fn disinherited() -> Option<&'static Disinherited> {
    DISINHERITED.get()
}

fn thread_count() -> Option<usize> {
    #[cfg(target_os = "linux")]
    {
        Some(std::fs::read_dir("/proc/self/task").ok()?.count())
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// What [`disinherit`] would do to `vars`, without doing it: the variables to
/// remove, and `PATH`'s new value when entries were dropped from it.
#[must_use]
pub fn disinherit_plan(
    vars: &[(OsString, OsString)],
    property: &Property,
) -> (Disinherited, Option<OsString>) {
    let mut report = Disinherited::default();
    let mut new_path = None;
    for (name, value) in vars {
        if is_env_name(name) {
            report.old_names.push(name.clone());
        } else if name == "HOME" {
            let home = PathBuf::from(value);
            if home.is_absolute() && property.owner_of(&home).is_some() {
                report.foreign_home = Some(home);
            }
        } else if name == "PATH" {
            let entries: Vec<PathBuf> = std::env::split_paths(value).collect();
            let kept: Vec<&PathBuf> = entries
                .iter()
                .filter(|entry| !entry.is_absolute() || property.owner_of(entry).is_none())
                .collect();
            if kept.len() != entries.len()
                && let Ok(joined) = std::env::join_paths(kept.iter())
            {
                report.path_entries_dropped = entries.len() - kept.len();
                new_path = Some(joined);
            }
        } else if !is_seed_env_name(name) && property.owns_env_value(value) {
            report.foreign_valued.push(name.clone());
        }
    }
    (report, new_path)
}

/// Apply [`disinherit_plan`] to this process's environment.
///
/// # Safety
/// The process must be single-threaded: removing a variable while another
/// thread reads the environment is undefined behaviour.
#[must_use]
pub unsafe fn disinherit(property: &Property) -> Disinherited {
    let vars: Vec<(OsString, OsString)> = std::env::vars_os().collect();
    let (report, new_path) = disinherit_plan(&vars, property);
    for name in report.old_names.iter().chain(&report.foreign_valued) {
        // SAFETY: the caller guarantees no other thread exists.
        unsafe { std::env::remove_var(name) };
    }
    if let Some(path) = new_path {
        // SAFETY: as above.
        unsafe { std::env::set_var("PATH", path) };
    }
    report
}

/// The old harness's variables this process still carries, by name only. It
/// is empty in a binary, whose `main` called [`enter_process`]; a launcher
/// removes each from the environment of a process it starts all the same, so
/// a library user that never entered cannot pass one on.
#[must_use]
pub fn inherited_env_names() -> Vec<OsString> {
    std::env::vars_os()
        .map(|(name, _)| name)
        .filter(|name| is_env_name(name))
        .collect()
}

/// This process's environment as a child may have it: what a helper that
/// builds a child's environment from scratch copies. Everything
/// [`enter_process`] sheds is left out here too (#9517), so a library user
/// that never entered hands a child no variable of the old harness, no value
/// that points into its property and no `PATH` entry inside it.
#[must_use]
pub fn env_for_child(property: &Property) -> Vec<(OsString, OsString)> {
    env_for_child_from(std::env::vars_os().collect(), property)
}

/// [`env_for_child`] for a stated environment.
#[must_use]
pub fn env_for_child_from(
    vars: Vec<(OsString, OsString)>,
    property: &Property,
) -> Vec<(OsString, OsString)> {
    let (report, new_path) = disinherit_plan(&vars, property);
    vars.into_iter()
        .filter(|(name, _)| {
            !report.old_names.contains(name)
                && !report.foreign_valued.contains(name)
                // A `HOME` in the old property ends a binary that enters; a child that a
                // library user builds gets none, as it gets no other such value.
                && !(report.foreign_home.is_some() && name == "HOME")
        })
        .map(|(name, value)| match &new_path {
            Some(path) if name == "PATH" => (name, path.clone()),
            _ => (name, value),
        })
        .collect()
}
