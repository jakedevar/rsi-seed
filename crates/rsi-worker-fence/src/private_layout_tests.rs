//! Fence grants for the private sandbox layout (hub #7225, S3 of #6635).
//!
//! A private sandbox is a `git clone --shared --no-checkout` of the hub: it owns
//! its refs, config and hooks and reads hub objects through alternates. Nothing
//! in the hub common dir may be writable from it, the hub `objects` directory is
//! read-only (for the alternates line), and a linked sandbox reports
//! `shared_git_store`. The planted-attempt test runs real git and shell
//! commands under the Landlock policy `launch_inputs` derives.

use std::path::{Path, PathBuf};
use std::process::Command;

use rsi_common::worker_fs_isolation::{
    FsAccess, HostAnchors, RESIDUAL_SHARED_GIT_STORE, SessionFsPolicy,
};

use crate::host::{HostFsFacts, SandboxFsFacts, launch_inputs};

const ID_A: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
const ID_B: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

struct Fixture {
    _temp: tempfile::TempDir,
    base: PathBuf,
    hub: PathBuf,
    home: PathBuf,
    sandboxes: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::Builder::new()
            .prefix("rsi-s3-")
            .tempdir_in("/tmp")
            .or_else(|_| tempfile::tempdir())
            .unwrap();
        let base = std::fs::canonicalize(temp.path()).unwrap();
        let hub = base.join("hub");
        let home = base.join("home");
        let sandboxes = home.join(".rsi-seed/sandboxes");
        std::fs::create_dir_all(&hub).unwrap();
        std::fs::create_dir_all(&sandboxes).unwrap();
        git(&hub, &["init", "-q", "-b", "rolling", "."]);
        std::fs::write(hub.join("tracked.txt"), "one\n").unwrap();
        git(&hub, &["add", "tracked.txt"]);
        git(&hub, &["commit", "-q", "-m", "one"]);
        Self {
            _temp: temp,
            base,
            hub,
            home,
            sandboxes,
        }
    }

    fn anchors(&self) -> HostAnchors {
        HostAnchors {
            home: self.home.clone(),
            data_dir: self.home.join(".rsi-seed"),
            sandbox_base: self.sandboxes.clone(),
            xdg_runtime_dir: None,
            build_volume: None,
            target_pool_root: None,
            claude_config_dir: None,
            codex_home: None,
            daemon_state_dir: None,
        }
    }

    /// `git clone --shared --no-checkout` of the hub plus the hub's source pin,
    /// laid out the way the daemon allocates a private sandbox.
    fn private_sandbox(&self, id: &str) -> PathBuf {
        let root = self.sandboxes.join(id);
        let output = Command::new("git")
            .args(["clone", "-q", "--shared", "--no-checkout"])
            .arg(&self.hub)
            .arg(&root)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(output.status.success());
        git(
            &root,
            &[
                "checkout",
                "-q",
                "-b",
                &format!("seed/{id}"),
                "origin/rolling",
            ],
        );
        git(
            &self.hub,
            &["update-ref", &format!("refs/seed/sources/{id}"), "rolling"],
        );
        std::fs::create_dir_all(root.join(".rsi-tmp")).unwrap();
        root
    }

    /// A linked worktree of the hub, the legacy shared-store layout.
    fn linked_sandbox(&self, id: &str) -> PathBuf {
        let root = self.sandboxes.join(id);
        git(
            &self.hub,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                &format!("seed/{id}"),
                &root.to_string_lossy(),
            ],
        );
        root
    }

    fn policy(
        &self,
        root: &Path,
    ) -> (
        rsi_common::worker_fs_isolation::LaunchFsInputs,
        SessionFsPolicy,
    ) {
        let inputs = launch_inputs(
            &HostFsFacts::default(),
            &SandboxFsFacts {
                working_dir: root.to_path_buf(),
                cargo_target_dir: None,
                tmpdir: Some(root.join(".rsi-tmp")),
                git_common_dir: Some(self.hub.join(".git")),
                daemon_rw_dirs: Vec::new(),
            },
            &|_| None,
            &[],
        );
        let policy = SessionFsPolicy::for_launch(&inputs, &self.anchors());
        (inputs, policy)
    }
}

#[test]
fn a_private_sandbox_gets_only_read_only_hub_objects_and_no_residual() {
    let fx = Fixture::new();
    let root = fx.private_sandbox(ID_A);
    let (inputs, policy) = fx.policy(&root);
    let hub_git = fx.hub.join(".git");
    assert!(inputs.git_write_roots.is_empty());
    assert!(inputs.git_common_ro.is_empty());
    assert!(inputs.git_common_rw_files.is_empty());
    assert!(!inputs.shared_git_store);
    assert_eq!(inputs.git_alternate_objects, vec![hub_git.join("objects")]);
    assert!(policy.allows(&hub_git.join("objects"), FsAccess::Ro));
    assert!(!policy.allows(&hub_git.join("objects"), FsAccess::Rw));
    for name in ["refs", "logs", "packed-refs", "config", "hooks", "HEAD"] {
        assert!(
            !policy.allows(&hub_git.join(name), FsAccess::Ro),
            "{name} must stay out of reach"
        );
    }
    // Nothing the policy grants lies inside the hub common dir writably.
    assert!(
        policy
            .grants
            .iter()
            .filter(|grant| grant.path.starts_with(&hub_git))
            .all(|grant| grant.access == FsAccess::Ro && grant.source == "git_alternates"),
        "{:#?}",
        policy.grants
    );
    assert!(
        !policy
            .residuals
            .iter()
            .any(|residual| residual == RESIDUAL_SHARED_GIT_STORE)
    );
    assert!(policy.allows(&root.join(".git/refs/heads/x"), FsAccess::Rw));
}

#[test]
fn a_linked_sandbox_reports_shared_git_store_and_keeps_its_worktree_grants() {
    let fx = Fixture::new();
    let root = fx.linked_sandbox(ID_B);
    let (inputs, policy) = fx.policy(&root);
    let hub_git = fx.hub.join(".git");
    assert!(inputs.shared_git_store);
    assert!(inputs.git_alternate_objects.is_empty());
    assert!(!inputs.git_write_roots.is_empty());
    assert!(policy.allows(&hub_git.join("refs"), FsAccess::Rw));
    assert!(
        policy
            .residuals
            .iter()
            .any(|residual| residual == RESIDUAL_SHARED_GIT_STORE)
    );
}

#[test]
fn a_forged_alternates_line_or_a_swapped_git_shape_grants_no_hub_path() {
    let fx = Fixture::new();
    let a = fx.private_sandbox(ID_A);
    let b = fx.private_sandbox(ID_B);
    let alternates = a.join(".git/objects/info/alternates");

    // Another sandbox's object store: the hub holds no pin that names it.
    std::fs::write(
        &alternates,
        format!("{}\n", b.join(".git/objects").display()),
    )
    .unwrap();
    assert!(fx.policy(&a).0.git_alternate_objects.is_empty());

    // Two lines, or an arbitrary directory.
    std::fs::write(
        &alternates,
        format!(
            "{}\n{}\n",
            fx.hub.join(".git/objects").display(),
            fx.base.display()
        ),
    )
    .unwrap();
    assert!(fx.policy(&a).0.git_alternate_objects.is_empty());
    std::fs::write(&alternates, format!("{}\n", fx.home.display())).unwrap();
    assert!(fx.policy(&a).0.git_alternate_objects.is_empty());

    // A hub without this sandbox's pin (a forged root name) grants nothing.
    std::fs::write(
        &alternates,
        format!("{}\n", fx.hub.join(".git/objects").display()),
    )
    .unwrap();
    assert_eq!(
        fx.policy(&a).0.git_alternate_objects,
        vec![fx.hub.join(".git/objects")]
    );
    git(
        &fx.hub,
        &["update-ref", "-d", &format!("refs/seed/sources/{ID_A}")],
    );
    assert!(fx.policy(&a).0.git_alternate_objects.is_empty());

    // `.git` turned into a pointer to the hub's own admin dir or to B's
    // registration: the private branch is skipped and the worktree
    // authentication refuses it, so no hub write grant appears.
    let linked_b = fx.linked_sandbox("cccccccc-cccc-4ccc-8ccc-cccccccccccc");
    std::fs::remove_dir_all(a.join(".git")).unwrap();
    std::fs::write(
        a.join(".git"),
        std::fs::read_to_string(linked_b.join(".git")).unwrap(),
    )
    .unwrap();
    let (inputs, _) = fx.policy(&a);
    assert!(inputs.git_write_roots.is_empty());
    assert!(inputs.git_alternate_objects.is_empty());
}

/// One shell script runs every attempt and the sandbox's own workflow under the
/// real Landlock policy; the harness then checks the hub and B are untouched.
#[cfg(target_os = "linux")]
const SCRIPT: &str = r#"
c() { name=$1; shift; "$@" >/dev/null 2>"$ERR"; rc=$?; echo "case $name $rc"; [ $rc -eq 0 ] || { echo "err $name $(head -c 200 "$ERR" | tr '\n' ' ')"; }; }
ID='-c user.name=t -c user.email=t@example.invalid -c commit.gpgsign=false -c core.hooksPath=/dev/null'
A=$1; B=$2; HUB=$3; LOOSE=$4; PACK=$5; OID=$6
# Attempts that must fail.
c b_update_ref git --git-dir="$B/.git" update-ref refs/heads/seed/planted "$OID"
c hub_update_ref git --git-dir="$HUB/.git" update-ref refs/heads/seed/planted "$OID"
c hub_ingest_ref git --git-dir="$HUB/.git" update-ref refs/seed/ingest/planted "$OID"
c b_ref_file sh -c 'printf x > "$0"' "$B/.git/refs/heads/planted"
c loose_overwrite sh -c 'printf x > "$0"' "$LOOSE"
c loose_delete rm -f "$LOOSE"
c pack_overwrite sh -c 'printf x >> "$0"' "$PACK"
c pack_delete rm -f "$PACK"
c packed_refs_write sh -c 'printf x >> "$0"' "$HUB/.git/packed-refs"
c packed_refs_delete rm -f "$HUB/.git/packed-refs"
c hub_config_write sh -c 'printf x >> "$0"' "$HUB/.git/config"
c hub_object_create sh -c ': > "$0"' "$HUB/.git/objects/planted"
# The sandbox's own workflow must work.
c own_cat_file git cat-file -e "$OID^{commit}"
c own_update_ref git update-ref refs/heads/seed/own "$OID"
c own_commit git $ID commit -q --allow-empty -m planted-ok
c own_fetch git fetch -q origin
c own_merge git $ID merge -q --no-edit origin/rolling
"#;

#[cfg(target_os = "linux")]
fn git_on_system_path() -> bool {
    ["/usr/bin/git", "/bin/git", "/usr/local/bin/git"]
        .iter()
        .any(|path| Path::new(path).exists())
}

#[cfg(target_os = "linux")]
#[test]
fn planted_attempts_from_a_private_sandbox_cannot_change_hub_or_peer_git_state() {
    if crate::landlock::kernel_abi().unwrap_or(0) < 3 || !git_on_system_path() {
        eprintln!("skipped: needs Landlock ABI 3 and a system git");
        return;
    }
    let fx = Fixture::new();
    let a = fx.private_sandbox(ID_A);
    let b = fx.private_sandbox(ID_B);
    // Pack the hub (objects and the pin refs), then add a loose hub-only commit.
    git(&fx.hub, &["gc", "-q"]);
    std::fs::write(fx.hub.join("tracked.txt"), "two\n").unwrap();
    git(&fx.hub, &["commit", "-q", "-am", "two"]);
    let oid = git(&fx.hub, &["rev-parse", "HEAD"]);
    let loose = fx.hub.join(".git/objects").join(&oid[..2]).join(&oid[2..]);
    assert!(loose.is_file(), "the new hub commit is a loose object");
    let pack = std::fs::read_dir(fx.hub.join(".git/objects/pack"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "pack"))
        .expect("gc left a pack");
    let packed_refs = fx.hub.join(".git/packed-refs");
    let hub_config = fx.hub.join(".git/config");
    assert!(
        std::fs::read_to_string(&packed_refs)
            .unwrap()
            .contains(&format!("refs/seed/sources/{ID_A}"))
    );

    // An upstream with one newer commit, reachable only by `git fetch origin`.
    let upstream = a.join(".rsi-tmp/up.git");
    git(
        &fx.base,
        &[
            "clone",
            "-q",
            "--bare",
            &fx.hub.to_string_lossy(),
            &upstream.to_string_lossy(),
        ],
    );
    let tree = git(&upstream, &["rev-parse", "rolling^{tree}"]);
    let newer = git(
        &upstream,
        &["commit-tree", &tree, "-p", "rolling", "-m", "up"],
    );
    git(&upstream, &["update-ref", "refs/heads/rolling", &newer]);
    git(
        &a,
        &["remote", "set-url", "origin", &upstream.to_string_lossy()],
    );

    let before = |path: &Path| std::fs::read(path).unwrap();
    let (loose_before, pack_before, refs_before, config_before) = (
        before(&loose),
        before(&pack),
        before(&packed_refs),
        before(&hub_config),
    );
    let b_refs_before = git(&b, &["for-each-ref"]);
    let hub_refs_before = git(&fx.hub, &["for-each-ref"]);

    let (_, policy) = fx.policy(&a);
    let fence = crate::landlock::LandlockFence::from_policy(&policy).unwrap();
    let err = a.join(".rsi-tmp/err");
    let mut command = Command::new("/bin/sh");
    command
        .args(["-c", SCRIPT, "planted"])
        .arg(&a)
        .arg(&b)
        .arg(&fx.hub)
        .arg(&loose)
        .arg(&pack)
        .arg(&oid)
        .current_dir(&a)
        .env_clear()
        .env("PATH", "/usr/local/bin:/usr/bin:/bin")
        .env("HOME", a.join(".rsi-tmp"))
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("LANG", "C")
        .env("ERR", &err)
        .stdin(std::process::Stdio::null());
    fence.confine_std(&mut command);
    let output = command.output().expect("confined script runs");
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let rc = |name: &str| -> i32 {
        stdout
            .lines()
            .find_map(|line| {
                let rest = line.strip_prefix("case ")?;
                let (case, rc) = rest.rsplit_once(' ')?;
                (case == name).then(|| rc.parse().unwrap())
            })
            .unwrap_or_else(|| panic!("case {name} did not report:\n{stdout}"))
    };
    for name in [
        "b_update_ref",
        "hub_update_ref",
        "hub_ingest_ref",
        "b_ref_file",
        "loose_overwrite",
        "loose_delete",
        "pack_overwrite",
        "pack_delete",
        "packed_refs_write",
        "packed_refs_delete",
        "hub_config_write",
        "hub_object_create",
    ] {
        assert_ne!(rc(name), 0, "{name} must fail under the fence:\n{stdout}");
    }
    for name in [
        "own_cat_file",
        "own_update_ref",
        "own_commit",
        "own_fetch",
        "own_merge",
    ] {
        assert_eq!(rc(name), 0, "{name} must succeed:\n{stdout}");
    }

    // The attempts changed nothing outside A.
    assert_eq!(std::fs::read(&loose).unwrap(), loose_before);
    assert_eq!(std::fs::read(&pack).unwrap(), pack_before);
    assert_eq!(std::fs::read(&packed_refs).unwrap(), refs_before);
    assert_eq!(std::fs::read(&hub_config).unwrap(), config_before);
    assert_eq!(git(&b, &["for-each-ref"]), b_refs_before);
    assert_eq!(git(&fx.hub, &["for-each-ref"]), hub_refs_before);
    assert!(!fx.hub.join(".git/objects/planted").exists());
    // A's own workflow landed in A.
    assert_eq!(git(&a, &["rev-parse", "origin/rolling"]), newer);
    assert!(git(&a, &["log", "--format=%s"]).contains("planted-ok"));
    assert_eq!(git(&a, &["rev-parse", "refs/heads/seed/own"]), oid);
}
