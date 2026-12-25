//! Package-manager content stores whose files a tree proof may leave linked (#6549).
//!
//! pnpm and bun install a package by hard-linking each file from a global,
//! content-addressed store into `node_modules`. A worktree that ran either
//! therefore holds regular files whose other names live outside it, and the
//! #1226 tree proof (every name of a multiply-linked inode inside the tree)
//! keeps it forever. Unlinking the tree's names never frees or changes such an
//! inode: the store's name keeps the data, and every other name (another
//! checkout's `node_modules`) is one more install of the same store file.
//!
//! The allowance is opt-in per proof and exact: an inode is excused only when
//! a regular file in a known store has the very same device and inode, found by
//! walking the store without following symlinks, and every in-tree name of it
//! sits under a `node_modules` directory. A link into another sandbox, the
//! operator's files or any path that is not a known store still retains the
//! tree. The walk shares the tree proof's deadline and an entry bound; running
//! out of either leaves the inode unexcused, so the tree is retained.

use std::collections::HashSet;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// A file's device and inode: what a tree proof compares by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FilesystemIdentity {
    pub device: u64,
    pub inode: u64,
}

impl FilesystemIdentity {
    pub const fn new(device: u64, inode: u64) -> Self {
        Self { device, inode }
    }

    pub fn from_metadata(metadata: &std::fs::Metadata) -> Self {
        Self::new(metadata.dev(), metadata.ino())
    }

    pub const fn device(self) -> u64 {
        self.device
    }

    pub const fn inode(self) -> u64 {
        self.inode
    }
}

/// Entries one proof may visit across every store walk. A store larger than
/// this leaves its remaining inodes unexcused (the tree is retained).
const PACKAGE_STORE_MAX_ENTRIES: usize = 2_000_000;

/// The layout of one known content store.
#[derive(Debug, Clone, PartialEq, Eq)]
enum StoreLayout {
    /// pnpm: `<store>/v<N>/files/<xx>/<sha512>`; only the `files` trees hold
    /// the content the installs link to.
    Pnpm,
    /// bun: `<cache>/<package>@<version>@@@<n>/...`, the whole cache.
    Bun,
}

/// The known package-manager content stores a tree proof may excuse links into.
/// The default (`none`) excuses nothing, so every existing caller keeps the
/// #1226 proof unchanged.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PackageStoreRoots {
    stores: Vec<(StoreLayout, PathBuf)>,
}

impl PackageStoreRoots {
    /// Excuse no link outside the tree.
    pub fn none() -> Self {
        Self::default()
    }

    /// The default store locations of the daemon user: pnpm's
    /// `$XDG_DATA_HOME/pnpm/store` (default `~/.local/share/pnpm/store`; on
    /// macOS `~/Library/pnpm/store`) and bun's `~/.bun/install/cache`.
    /// npm and Yarn copy or zip packages rather than hard-link them from a
    /// shared cache, so they have no store here. With no home directory this
    /// excuses nothing.
    pub fn discover() -> Self {
        let Some(home) = dirs::home_dir() else {
            return Self::none();
        };
        let xdg_data_home = rsi_common::identity::env_var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute());
        Self::for_home(&home, xdg_data_home.as_deref())
    }

    fn for_home(home: &Path, xdg_data_home: Option<&Path>) -> Self {
        let mut stores = Vec::new();
        if let Some(data_home) = xdg_data_home {
            stores.push((StoreLayout::Pnpm, data_home.join("pnpm/store")));
        }
        stores.push((StoreLayout::Pnpm, home.join(".local/share/pnpm/store")));
        if cfg!(target_os = "macos") {
            stores.push((StoreLayout::Pnpm, home.join("Library/pnpm/store")));
        }
        stores.push((StoreLayout::Bun, home.join(".bun/install/cache")));
        stores.dedup();
        Self { stores }
    }

    /// A pnpm store at an exact path (tests).
    pub fn pnpm_store(path: PathBuf) -> Self {
        Self {
            stores: vec![(StoreLayout::Pnpm, path)],
        }
    }

    /// A bun cache at an exact path (tests).
    pub fn bun_cache(path: PathBuf) -> Self {
        Self {
            stores: vec![(StoreLayout::Bun, path)],
        }
    }

    /// These stores and `other`'s (tests).
    pub fn and(mut self, other: Self) -> Self {
        self.stores.extend(other.stores);
        self
    }

    pub fn is_empty(&self) -> bool {
        self.stores.is_empty()
    }

    /// Store roots this allowance lists, present on disk or not.
    pub fn len(&self) -> usize {
        self.stores.len()
    }

    /// Remove from `pending` every identity that a regular file in a known
    /// store on `device` also has. Returns early once `pending` is empty.
    /// Unreadable stores, symlinked store roots, the deadline and the entry
    /// bound all stop the search without error: what stays in `pending` is
    /// unexcused and the caller retains the tree. The returned walk says how
    /// many stores were searched and whether a bound stopped the search; it is
    /// evidence only (#6573).
    pub fn excuse_store_links(
        &self,
        device: u64,
        pending: &mut HashSet<FilesystemIdentity>,
        deadline: Instant,
    ) -> StoreWalk {
        let mut budget = PACKAGE_STORE_MAX_ENTRIES;
        let mut walk = StoreWalk {
            stores_consulted: 0,
            bounded: false,
        };
        for (layout, store) in &self.stores {
            if pending.is_empty() {
                return walk;
            }
            let Some(store_metadata) = exact_directory(store) else {
                continue;
            };
            if store_metadata.dev() != device {
                // A hard link never crosses a device.
                continue;
            }
            walk.stores_consulted += 1;
            let content_roots = match layout {
                StoreLayout::Bun => vec![store.clone()],
                StoreLayout::Pnpm => pnpm_content_roots(store),
            };
            for content_root in content_roots {
                if !walk_store(&content_root, device, pending, deadline, &mut budget) {
                    walk.bounded = true;
                    return walk;
                }
            }
        }
        walk
    }
}

/// What one store search did (#6573). Evidence only: the identities left
/// pending decide retention, never this.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoreWalk {
    /// Stores that exist as real directories on the tree's device and were
    /// searched.
    pub stores_consulted: u64,
    /// The deadline or the entry bound stopped the search.
    pub bounded: bool,
}

/// Path-free counts of the package-store allowance across tree proofs
/// (#6573), for the purge pass journal line. Report-only: no retention or
/// purge decision reads them. A proof without the allowance, or with no link
/// outside its tree, adds nothing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StoreAllowanceStats {
    /// Tree proofs that had an outside link and the allowance on.
    pub proofs: u64,
    /// Store roots those proofs listed (the discovered default locations).
    pub stores_listed: u64,
    /// Listed stores that existed on the tree's device and were searched.
    pub stores_consulted: u64,
    /// Outside-linked inodes a store file excused.
    pub inodes_excused: u64,
    /// Outside-linked inodes left unexcused (each such tree is retained).
    pub inodes_unexcused: u64,
}

impl StoreAllowanceStats {
    pub const fn add(&mut self, other: Self) {
        self.proofs += other.proofs;
        self.stores_listed += other.stores_listed;
        self.stores_consulted += other.stores_consulted;
        self.inodes_excused += other.inodes_excused;
        self.inodes_unexcused += other.inodes_unexcused;
    }
}

fn exact_directory(path: &Path) -> Option<std::fs::Metadata> {
    std::fs::symlink_metadata(path)
        .ok()
        .filter(|metadata| metadata.file_type().is_dir())
}

/// `<store>/v<digits>/files` directories (pnpm keeps one per store version).
fn pnpm_content_roots(store: &Path) -> Vec<PathBuf> {
    let Ok(children) = std::fs::read_dir(store) else {
        return Vec::new();
    };
    let mut roots = children
        .filter_map(std::result::Result::ok)
        .filter(|child| {
            child.file_name().to_str().is_some_and(|name| {
                name.len() > 1
                    && name.starts_with('v')
                    && name[1..].bytes().all(|byte| byte.is_ascii_digit())
            })
        })
        .map(|child| child.path().join("files"))
        .filter(|files| exact_directory(files).is_some())
        .collect::<Vec<_>>();
    roots.sort();
    roots
}

/// Walk one content tree without following symlinks. Returns `false` when the
/// deadline or the entry budget stopped the walk.
fn walk_store(
    root: &Path,
    device: u64,
    pending: &mut HashSet<FilesystemIdentity>,
    deadline: Instant,
    budget: &mut usize,
) -> bool {
    let mut stack = vec![root.to_path_buf()];
    while let Some(directory) = stack.pop() {
        let Ok(children) = std::fs::read_dir(&directory) else {
            continue;
        };
        for child in children {
            if Instant::now() >= deadline || *budget == 0 {
                return false;
            }
            *budget -= 1;
            let Ok(child) = child else {
                continue;
            };
            let Ok(metadata) = std::fs::symlink_metadata(child.path()) else {
                continue;
            };
            if metadata.dev() != device {
                continue;
            }
            let file_type = metadata.file_type();
            if file_type.is_dir() {
                stack.push(child.path());
            } else if file_type.is_file()
                && pending.remove(&FilesystemIdentity::from_metadata(&metadata))
                && pending.is_empty()
            {
                return true;
            }
        }
    }
    true
}

/// Whether a tree-relative path has a `node_modules` directory component.
pub fn under_node_modules(relative_path: &[u8]) -> bool {
    let mut components = relative_path.split(|byte| *byte == b'/');
    // The last component is the file itself; only directories count.
    components.next_back();
    components.any(|component| component == b"node_modules")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn node_modules_component_is_a_directory_of_the_file() {
        assert!(under_node_modules(b"node_modules/preact/LICENSE"));
        assert!(under_node_modules(
            b"frontend/node_modules/.pnpm/a@1/node_modules/a/index.js"
        ));
        assert!(!under_node_modules(b"node_modules"));
        assert!(!under_node_modules(b"src/node_modules.rs"));
        assert!(!under_node_modules(b"target/release/rsi"));
    }

    #[test]
    fn default_stores_are_pnpm_and_bun_under_home() {
        let roots = PackageStoreRoots::for_home(Path::new("/h"), Some(Path::new("/x")));
        assert_eq!(roots.stores[0], (StoreLayout::Pnpm, "/x/pnpm/store".into()));
        assert!(
            roots
                .stores
                .contains(&(StoreLayout::Pnpm, "/h/.local/share/pnpm/store".into()))
        );
        assert!(
            roots
                .stores
                .contains(&(StoreLayout::Bun, "/h/.bun/install/cache".into()))
        );
        assert!(PackageStoreRoots::none().is_empty());
    }

    #[test]
    fn only_pnpm_content_files_excuse_an_identity() {
        let temp = tempfile::tempdir().expect("store fixture");
        let store = temp.path().join("store");
        let files = store.join("v10/files/ab");
        std::fs::create_dir_all(&files).expect("pnpm files tree");
        std::fs::create_dir_all(store.join("v10/index")).expect("pnpm index tree");
        let content = files.join("cdef");
        std::fs::write(&content, "content\n").expect("store content");
        let index = store.join("v10/index/entry.json");
        std::fs::write(&index, "{}\n").expect("store index");
        let identity = |path: &Path| {
            FilesystemIdentity::from_metadata(&std::fs::metadata(path).expect("identity"))
        };
        let device = std::fs::metadata(&store).expect("store").dev();
        let deadline = Instant::now() + Duration::from_secs(5);

        let mut pending = HashSet::from([identity(&content), identity(&index)]);
        PackageStoreRoots::pnpm_store(store.clone()).excuse_store_links(
            device,
            &mut pending,
            deadline,
        );
        assert_eq!(pending, HashSet::from([identity(&index)]));

        // A symlinked store root is not followed.
        let link = temp.path().join("store-link");
        std::os::unix::fs::symlink(&store, &link).expect("store symlink");
        let mut pending = HashSet::from([identity(&content)]);
        PackageStoreRoots::pnpm_store(link).excuse_store_links(device, &mut pending, deadline);
        assert_eq!(pending, HashSet::from([identity(&content)]));

        // An expired deadline excuses nothing.
        let mut pending = HashSet::from([identity(&content)]);
        PackageStoreRoots::pnpm_store(store).excuse_store_links(
            device,
            &mut pending,
            Instant::now(),
        );
        assert_eq!(pending, HashSet::from([identity(&content)]));
    }
}
