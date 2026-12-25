//! #7387: test builds allocate linked sandboxes by default while production
//! allocates private ones (#7172), so a raw comparison of two custodies'
//! recorded identities passed every test and refused every production pair
//! (#7301). These tests run the comparison over both layouts through the
//! production allocator, and refuse a new raw field-to-field comparison
//! anywhere in the workspace.

use super::{custody_repository, same_custody_repository};
use crate::sandbox::git_worktree::{self, private_layout::SandboxLayout};
use rsid_core::sandbox_git::{source_pin_ref, with_default_layout_for_test};
use std::path::{Path, PathBuf};
use std::process::Command;
use uuid::Uuid;

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// A hub repository with one commit and a sandbox base beside it.
struct Hub {
    hub: PathBuf,
    base: PathBuf,
    head: String,
}

impl Hub {
    fn new(parent: &Path, name: &str) -> Self {
        let hub = parent.join(name);
        let base = parent.join(format!("{name}-sandboxes"));
        std::fs::create_dir_all(&hub).unwrap();
        std::fs::create_dir_all(&base).unwrap();
        git(&hub, &["init", "-q", "-b", "rolling", "."]);
        std::fs::write(hub.join("tracked.txt"), format!("{name}\n")).unwrap();
        git(&hub, &["add", "tracked.txt"]);
        git(&hub, &["commit", "-q", "-m", name]);
        let head = git(&hub, &["rev-parse", "HEAD"]);
        Self { hub, base, head }
    }

    /// Allocate through the production entry point in `layout` and return the
    /// sandbox root and the identity custody records for it (the canonical
    /// git common dir seen from the root).
    fn allocate(&self, layout: SandboxLayout) -> (PathBuf, String) {
        let allocation = with_default_layout_for_test(layout, || {
            git_worktree::allocate(&self.base, Uuid::new_v4(), &self.hub, &self.head, None)
        })
        .expect("allocation");
        let identity = git_worktree::repository_identity_path(&allocation.root)
            .expect("identity")
            .display()
            .to_string();
        (allocation.root, identity)
    }
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
#[test]
fn custodies_of_one_hub_share_a_repository_in_every_layout_pair_7387() {
    let temp = tempfile::tempdir().unwrap();
    let parent = std::fs::canonicalize(temp.path()).unwrap();
    let hub = Hub::new(&parent, "hub");
    let hub_git = std::fs::canonicalize(hub.hub.join(".git")).unwrap();
    let (_, linked_a) = hub.allocate(SandboxLayout::Linked);
    let (_, linked_b) = hub.allocate(SandboxLayout::Linked);
    let (_, private_a) = hub.allocate(SandboxLayout::Private);
    let (_, private_b) = hub.allocate(SandboxLayout::Private);

    // What production records: linked roots share the hub's `.git`, each
    // private root records its own, so a raw comparison refuses the pair.
    assert_eq!(linked_a, hub_git.display().to_string());
    assert_eq!(linked_a, linked_b);
    assert_ne!(private_a, private_b);
    assert_ne!(private_a, linked_a);

    for identity in [&linked_a, &linked_b, &private_a, &private_b] {
        assert_eq!(custody_repository(identity), hub_git, "{identity}");
    }
    for (a, b) in [
        (&linked_a, &linked_b),
        (&linked_a, &private_a),
        (&private_a, &linked_b),
        (&private_a, &private_b),
    ] {
        assert!(same_custody_repository(a, b), "{a} and {b}");
    }
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
#[test]
fn custodies_of_different_or_unproven_hubs_stay_distinct_7387() {
    let temp = tempfile::tempdir().unwrap();
    let parent = std::fs::canonicalize(temp.path()).unwrap();
    let hub = Hub::new(&parent, "hub");
    let other = Hub::new(&parent, "other");
    let (_, linked) = hub.allocate(SandboxLayout::Linked);
    let (_, private) = hub.allocate(SandboxLayout::Private);
    let (_, other_linked) = other.allocate(SandboxLayout::Linked);
    let (_, other_private) = other.allocate(SandboxLayout::Private);
    for (a, b) in [
        (&linked, &other_linked),
        (&linked, &other_private),
        (&private, &other_linked),
        (&private, &other_private),
    ] {
        assert!(!same_custody_repository(a, b), "{a} and {b}");
    }

    // Without the hub's source pin a private root's worker-writable
    // alternates prove nothing: it is its own repository.
    let (root, unpinned) = hub.allocate(SandboxLayout::Private);
    let id = rsid_core::sandbox_git::root_id(&root).unwrap();
    git(&hub.hub, &["update-ref", "-d", &source_pin_ref(id)]);
    assert_eq!(custody_repository(&unpinned), PathBuf::from(&unpinned));
    assert!(!same_custody_repository(&unpinned, &linked));
    assert!(!same_custody_repository(&unpinned, &private));
}

/// Raw comparisons of two `repository_identity` fields that are known to
/// compare one custody's own snapshots (or one run-level hub identity), so a
/// raw `==` is exact in both layouts. Each entry is one occurrence:
/// (workspace-relative path, normalised comparison, why it is raw).
const RAW_IDENTITY_COMPARISONS: &[(&str, &str, &str)] = &[
    (
        "crates/rsid-store/src/sandbox/git_worktree.rs",
        "after.repository_identity != before.repository_identity",
        "one worktree before and after its own move",
    ),
    (
        "crates/rsid-store/src/sandbox/git_worktree.rs",
        "before.repository_identity != after.repository_identity",
        "one worktree before and after its own move",
    ),
    (
        "crates/rsid-store/src/store/cohort_settlement.rs",
        "item.repository_identity != run.repository_identity",
        "settlement items copy their run's repository identity",
    ),
    (
        "crates/rsid-store/src/store/cohort_settlement.rs",
        "summary.repository_identity == fixture.repository_identity",
        "test: a summary read back against the fixture that wrote it",
    ),
    (
        "crates/rsid/src/session/archive_cleanup.rs",
        "row.repository_identity == custody.repository_identity",
        "the inventory row of the same custody",
    ),
    (
        "crates/rsid/src/session/archive_cleanup.rs",
        "intent.repository_identity == run.repository_identity",
        "an intent and its run snapshot of one custody",
    ),
    (
        "crates/rsid/src/session/archive_cleanup.rs",
        "custody.repository_identity != run.repository_identity",
        "a run snapshot against its own custody",
    ),
    (
        "crates/rsid/src/session/archive_cleanup.rs",
        "target.repository_identity != run.repository_identity",
        "linked-only archive cleanup: the hub target against the custody snapshot (#7395)",
    ),
    (
        "crates/rsid/src/session/cohort_settlement.rs",
        "row.repository_identity == item.repository_identity",
        "the live row of the same custody a settlement item names",
    ),
    (
        "crates/rsi/src/ui/overlay/cohort_settlement.rs",
        "cohort.repository_identity == audit.repository_identity",
        "a cohort and the audit of the same cohort",
    ),
];

fn is_ident(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// Every `<receiver>.repository_identity ==|!= <expr>.repository_identity`
/// in `text`, normalised to single spaces. SQL (`NEW.`/`OLD.` receivers) and
/// longer field names (`repository_identity_digest`) are not matches.
fn raw_identity_comparisons(text: &str) -> Vec<String> {
    const FIELD: &str = ".repository_identity";
    let bytes = text.as_bytes();
    let mut found = Vec::new();
    for (at, _) in text.match_indices(FIELD) {
        let end = at + FIELD.len();
        if bytes.get(end).copied().is_some_and(is_ident) {
            continue;
        }
        let mut start = at;
        while start > 0 && is_ident(bytes[start - 1]) {
            start -= 1;
        }
        let receiver = &text[start..at];
        if receiver.is_empty() || receiver.bytes().all(|b| b.is_ascii_uppercase()) {
            continue;
        }
        let rest = text[end..].trim_start();
        let Some(op) = ["==", "!="].into_iter().find(|op| rest.starts_with(op)) else {
            continue;
        };
        let operand_text = rest[2..].trim_start().trim_start_matches(['&', '*']);
        let operand_len = operand_text
            .bytes()
            .take_while(|&b| is_ident(b) || matches!(b, b'.' | b'(' | b')'))
            .count();
        let operand = &operand_text[..operand_len];
        if operand.ends_with(FIELD) && operand.len() > FIELD.len() {
            found.push(format!("{receiver}{FIELD} {op} {operand}"));
        }
    }
    found
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            if name != "target" && !name.starts_with('.') && name != "node_modules" {
                rust_files(&path, out);
            }
        } else if kind.is_file() && name.ends_with(".rs") {
            out.push(path);
        }
    }
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
#[test]
fn the_scanner_finds_the_7301_comparison_and_ignores_sql_and_helpers() {
    let regression = "|| p.repository_identity\n    != c.repository_identity\n";
    assert_eq!(
        raw_identity_comparisons(regression),
        vec!["p.repository_identity != c.repository_identity".to_string()]
    );
    let reference = "if custody.repository_identity != source_custody.repository_identity {";
    assert_eq!(
        raw_identity_comparisons(reference),
        vec!["custody.repository_identity != source_custody.repository_identity".to_string()]
    );
    for allowed in [
        "OR NEW.repository_identity!=OLD.repository_identity",
        "a.repository_identity_digest == b.repository_identity_digest",
        "!same_custody_repository(&p.repository_identity, &c.repository_identity)",
        "row.repository_identity == repository_identity",
    ] {
        assert!(raw_identity_comparisons(allowed).is_empty(), "{allowed}");
    }
}

/// The acceptance of #7387: a raw comparison of two custodies' recorded
/// identities (the #7301 regression) fails this default-tier test wherever in
/// the workspace it is written, even though linked test fixtures would pass it.
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-other-01"))]
#[test]
fn no_new_raw_comparison_of_two_repository_identities_7387() {
    let workspace = Path::new(rsi_common::manifest_dir!())
        .join("../..")
        .canonicalize()
        .unwrap();
    let mut files = Vec::new();
    rust_files(&workspace.join("crates"), &mut files);
    rust_files(&workspace.join("desktop/src-tauri/src"), &mut files);
    assert!(
        files.len() > 100,
        "the workspace scan found {} files",
        files.len()
    );
    let this_dir = Path::new(file!()).parent().unwrap();
    let skipped = [
        this_dir.join("repository_identity.rs"),
        this_dir.join("repository_identity_tests.rs"),
    ];

    let mut unexpected = Vec::new();
    let mut allowed: Vec<(&str, &str)> = RAW_IDENTITY_COMPARISONS
        .iter()
        .map(|(path, comparison, _)| (*path, *comparison))
        .collect();
    for file in files {
        let relative = file.strip_prefix(&workspace).unwrap().to_path_buf();
        if skipped.iter().any(|skip| relative == *skip) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue;
        };
        let relative = relative.to_string_lossy().replace('\\', "/");
        for comparison in raw_identity_comparisons(&text) {
            match allowed
                .iter()
                .position(|(path, known)| *path == relative && *known == comparison)
            {
                Some(index) => {
                    allowed.swap_remove(index);
                }
                None => unexpected.push(format!("{relative}: {comparison}")),
            }
        }
    }
    assert!(
        unexpected.is_empty(),
        "raw comparison of two repository identities (#7301, #7387): a production \
         private-layout sandbox records its own `.git`, so compare two custodies with \
         rsid_store::sandbox::repository_identity::same_custody_repository. If both \
         sides are snapshots of one custody, add the site to RAW_IDENTITY_COMPARISONS \
         with the reason:\n{}",
        unexpected.join("\n")
    );
}
