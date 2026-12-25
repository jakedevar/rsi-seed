//! Test support: the worker-built fake hub of review #7444 (hub #7445), shared
//! by the hostile tests of every caller of the daemon's hub ingest.
//!
//! A private sandbox's `.git/objects/info/alternates` names its hub, and the
//! file is worker-writable. A worker can build a repository of its own that
//! holds a loose `refs/seed/sources/<id>` (the daemon's pin proof) and whose own
//! alternates name a sibling sandbox's store (an alternates line needs no read
//! access to its target), then point its sandbox's alternates at it. Nothing in
//! the chain is a symlink.

use std::path::{Path, PathBuf};

/// Plain git for the fixture (never the daemon's hardened git).
fn git(cwd: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(cwd)
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

/// Build the fake hub inside the private sandbox `root`'s own `.git` (worker
/// writable, and invisible to `git status`, so the sandbox stays clean): a
/// clone of `canonical` (so the sandbox's history stays readable) holding a
/// loose `refs/seed/sources/<id>` for `root`'s id, with alternates naming
/// `sibling_objects` when given. Then rewrite `root`'s alternates to the fake
/// hub's store. Returns the fake hub's working tree.
///
/// # Panics
/// `root` is not named by a sandbox id, or a git step fails.
#[must_use]
pub fn plant(root: &Path, canonical: &Path, sibling_objects: Option<&Path>) -> PathBuf {
    let id = super::root_id(root).expect("a sandbox root is named by its id");
    let fake = root.join(".git").join("fake-hub");
    let (Some(source), Some(target)) = (canonical.to_str(), fake.to_str()) else {
        panic!("utf-8 fixture paths");
    };
    git(root, &["clone", "-q", "--no-hardlinks", source, target]);
    let pinned = git(&fake, &["rev-parse", "HEAD"]);
    let pin = fake.join(".git").join(super::source_pin_ref(id));
    std::fs::create_dir_all(pin.parent().expect("pin parent")).expect("pin directory");
    std::fs::write(&pin, format!("{pinned}\n")).expect("loose pin");
    if let Some(sibling) = sibling_objects {
        std::fs::write(
            fake.join(".git/objects/info/alternates"),
            format!("{}\n", sibling.display()),
        )
        .expect("fake hub alternates");
    }
    std::fs::write(
        root.join(".git/objects/info/alternates"),
        format!("{}\n", fake.join(".git/objects").display()),
    )
    .expect("sandbox alternates");
    fake
}

/// Whether the daemon ever fetched `root`'s source into `hub`: its
/// `refs/seed/ingest/<id>` exists there.
#[must_use]
pub fn ingested(hub: &Path, root: &Path) -> bool {
    let id = super::root_id(root).expect("a sandbox root is named by its id");
    let reference = super::ingest_ref(id);
    !git(hub, &["for-each-ref", &reference]).is_empty()
}

/// Whether `repo` holds the object `oid`.
#[must_use]
pub fn holds(repo: &Path, oid: &str) -> bool {
    std::process::Command::new("git")
        .args(["cat-file", "-e", oid])
        .current_dir(repo)
        .status()
        .is_ok_and(|status| status.success())
}

/// Hub #7439: move the branch of the private sandbox `root` to a commit git's
/// fsck rejects (`badDate`: an author line with no valid date) whose tree is
/// HEAD's own, so the worktree stays clean and every caller that checks
/// cleanliness first still reaches the ingest. Returns the commit.
///
/// # Panics
/// A git step fails.
#[must_use]
pub fn commit_malformed(root: &Path) -> String {
    let tree = git(root, &["rev-parse", "HEAD^{tree}"]);
    let parent = git(root, &["rev-parse", "HEAD"]);
    let body = format!(
        "tree {tree}\nparent {parent}\nauthor t <t@t> notadate +0000\ncommitter t <t@t> 1 +0000\n\nmalformed\n"
    );
    let file = root.join(".git").join("malformed-commit");
    std::fs::write(&file, body).expect("commit body");
    let path = file.to_str().expect("utf-8 fixture path");
    let commit = git(
        root,
        &["hash-object", "-t", "commit", "-w", "--literally", path],
    );
    std::fs::remove_file(&file).expect("commit body removed");
    git(root, &["update-ref", "HEAD", &commit]);
    commit
}

/// Review #7466 (hub #7467) variant 1: append the sibling sandbox's store as a
/// second line of `root`'s alternates (writing a line needs no read access to
/// its target), so plain git in `root` reads the sibling's objects.
///
/// # Panics
/// The alternates file cannot be written.
pub fn plant_sibling_alternates(root: &Path, sibling: &Path) {
    let alternates = root.join(".git/objects/info/alternates");
    let mut lines = std::fs::read_to_string(&alternates).expect("sandbox alternates");
    lines.push_str(&format!("{}\n", sibling.join(".git/objects").display()));
    std::fs::write(&alternates, lines).expect("sandbox alternates");
}

/// Review #7466 (hub #7467) variant 2: replace `root`'s `.git/objects` with a
/// symlink to the sibling sandbox's store (whose alternates name the same
/// hub), and `root`'s branch ref file with a symlink to the sibling's, so git
/// in `root` resolves the sibling's tip with no SHA known to the worker.
/// Returns the sibling's tip.
///
/// # Panics
/// A file step fails, or `root`'s HEAD is not a loose branch.
#[cfg(unix)]
#[must_use]
pub fn plant_symlinked_store_and_ref(root: &Path, sibling: &Path) -> String {
    use std::os::unix::fs::symlink;
    let theirs = git(sibling, &["rev-parse", "HEAD"]);
    let own_ref = git(root, &["symbolic-ref", "-q", "HEAD"]);
    let sibling_ref = git(sibling, &["symbolic-ref", "-q", "HEAD"]);
    let objects = root.join(".git/objects");
    std::fs::rename(&objects, root.join(".git/objects-own")).expect("move own store");
    symlink(sibling.join(".git/objects"), &objects).expect("symlinked store");
    let ref_file = root.join(".git").join(&own_ref);
    let _ = std::fs::remove_file(&ref_file);
    symlink(sibling.join(".git").join(&sibling_ref), &ref_file).expect("symlinked ref");
    theirs
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The fixture has the shape the hostile tests rely on: the sandbox's
    /// alternates name the fake hub's store, which holds a loose pin for the
    /// sandbox's id and names the sibling's store, the sandbox's history stays
    /// readable through it, and `git status` does not see it.
    #[test]
    fn plant_builds_the_review_7444_fake_hub() {
        let temp = tempfile::tempdir().unwrap();
        let canonical = temp.path().join("hub");
        std::fs::create_dir(&canonical).unwrap();
        git(&canonical, &["init", "-q", "-b", "rolling"]);
        std::fs::write(canonical.join("base.txt"), "base\n").unwrap();
        git(&canonical, &["add", "base.txt"]);
        git(&canonical, &["commit", "-q", "-m", "base"]);
        let base = git(&canonical, &["rev-parse", "HEAD"]);
        let id = uuid::Uuid::new_v4();
        let root = temp.path().join(id.to_string());
        let (Some(source), Some(target)) = (canonical.to_str(), root.to_str()) else {
            panic!("utf-8 fixture paths");
        };
        git(temp.path(), &["clone", "-q", "--shared", source, target]);
        let sibling = temp.path().join("sibling-objects");
        std::fs::create_dir_all(sibling.join("info")).unwrap();

        let fake = plant(&root, &canonical, Some(&sibling));
        let named = std::fs::read_to_string(root.join(".git/objects/info/alternates")).unwrap();
        assert_eq!(
            named.trim(),
            fake.join(".git/objects").display().to_string()
        );
        let chained = std::fs::read_to_string(fake.join(".git/objects/info/alternates")).unwrap();
        assert_eq!(chained.trim(), sibling.display().to_string());
        let pin = git(
            &fake,
            &[
                "for-each-ref",
                "--format=%(objectname)",
                &super::super::source_pin_ref(id),
            ],
        );
        assert_eq!(pin, base);
        assert_eq!(
            super::super::hub_of_private(&root),
            Some(std::fs::canonicalize(&fake).unwrap())
        );
        assert_eq!(git(&root, &["cat-file", "-t", &base]), "commit");
        assert_eq!(git(&root, &["status", "--porcelain"]), "");
        assert!(!ingested(&fake, &root));
    }
}
