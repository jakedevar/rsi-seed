//! #4551: an unreadable setuid FUSE mount helper is exempt only when the mount
//! tables prove it holds nothing at or under a root; every other unreadable
//! task still fails closed.

use super::super::*;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

const HELPER: i32 = 702;

/// A fake `/proc` holding one helper task like the hub's portal helper: real
/// uid ours, every other uid root, cwd, root and fd inventory denied.

struct Fixture {
    _tree_temp: tempfile::TempDir,
    tree: QuarantineTreeProof,
    proc_temp: tempfile::TempDir,
    uid: u32,
    namespace_root: PathBuf,
    denied: Vec<PathBuf>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for path in &self.denied {
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
        }
    }
}

impl Fixture {
    fn new() -> Self {
        let tree_temp = tempfile::tempdir().expect("tree fixture");
        let root = tree_temp.path().join("quarantine");
        std::fs::create_dir(&root).expect("quarantine root");
        std::fs::write(root.join("file"), "held\n").expect("quarantine file");
        let tree =
            crate::sandbox::git_worktree::prove_quarantine_tree_safe(&root).expect("safe tree");
        let proc_temp = tempfile::tempdir().expect("fake proc");
        let (uid, namespace_root) = initialize_fake_holder_proc(proc_temp.path());
        let denied = proc_temp.path().join("denied");
        std::fs::create_dir(&denied).expect("denied parent");
        std::fs::write(denied.join("target"), "denied\n").expect("denied target");
        let mut fixture = Self {
            _tree_temp: tree_temp,
            tree,
            proc_temp,
            uid,
            namespace_root,
            denied: vec![denied],
        };
        fixture.write_daemon_mounts("");
        fixture.add_helper(HELPER, HELPER);
        fixture
    }

    fn proc_root(&self) -> &Path {
        self.proc_temp.path()
    }

    fn mounts(&self, extra: &str) -> String {
        let uid = self.uid;
        format!(
            "1 0 00:00 / / rw - rootfs rootfs rw\n\
             2 1 0:50 / /run/user/{uid}/doc rw,nosuid,nodev - fuse.portal portal rw,user_id={uid}\n{extra}"
        )
    }

    fn write_daemon_mounts(&self, extra: &str) {
        std::fs::write(self.proc_root().join("self/mountinfo"), self.mounts(extra))
            .expect("daemon mountinfo");
    }

    fn task(&self, tgid: i32, tid: i32) -> PathBuf {
        self.proc_root()
            .join(tgid.to_string())
            .join("task")
            .join(tid.to_string())
    }

    fn add_helper(&mut self, tgid: i32, tid: i32) {
        let task = write_fake_holder_task(
            self.proc_root(),
            tgid,
            tid,
            &self.namespace_root,
            &self.namespace_root,
            b'S',
            10_003,
        );
        let process = self.proc_root().join(tgid.to_string());
        for stat in [task.join("stat"), process.join("stat")] {
            if let Ok(text) = std::fs::read_to_string(&stat) {
                std::fs::write(&stat, text.replace("(holder)", "(fusermount3)")).unwrap();
            }
        }
        std::fs::write(task.join("comm"), "fusermount3\n").unwrap();
        std::fs::write(
            task.join("cmdline"),
            portal_fuse_mount_helper_cmdline(self.uid),
        )
        .unwrap();
        self.set_credentials(tgid, tid, [self.uid, 0, 0, 0]);
        std::fs::write(task.join("mountinfo"), self.mounts("")).unwrap();
        let denied = self.proc_root().join("denied/target");
        for link in ["cwd", "root"] {
            std::fs::remove_file(task.join(link)).unwrap();
            std::os::unix::fs::symlink(&denied, task.join(link)).unwrap();
        }
        let fd = task.join("fd");
        std::fs::set_permissions(&fd, std::fs::Permissions::from_mode(0o000)).unwrap();
        self.denied.push(fd);
        std::fs::set_permissions(
            self.proc_root().join("denied"),
            std::fs::Permissions::from_mode(0o000),
        )
        .unwrap();
    }

    fn set_credentials(&self, tgid: i32, tid: i32, [real, effective, saved, fs]: [u32; 4]) {
        std::fs::write(
            self.task(tgid, tid).join("status"),
            format!(
                "Name:\tfusermount3\nTgid:\t{tgid}\nPid:\t{tid}\nUid:\t{real}\t{effective}\t{saved}\t{fs}\n"
            ),
        )
        .unwrap();
    }

    fn prove(&self) -> crate::error::Result<QuarantineHolderProof> {
        prove_quarantine_has_no_untrusted_same_uid_holders_at(
            self.proc_root(),
            self.uid,
            &self.tree,
            QuarantineHolderScanLimits::default(),
        )
    }
}

#[test]
fn unreadable_setuid_fuse_mount_helper_is_exempt_and_its_pid_is_recorded() {
    let fixture = Fixture::new();
    let proof = fixture
        .prove()
        .expect("a mount-proved FUSE mount helper does not block the proof");
    assert_eq!(proof.exempted_unreadable_pids(), [HELPER]);
    // One exemption per fixed-point pass; the recorded digest binds the task.
    assert_eq!(proof.trusted_platform_exemptions(), 2);
    let digest = |pid| {
        let mut counts = TrustedPlatformExemptionCounts::default();
        counts.record_fuse_mount_helper(pid, 10_003, 0).unwrap();
        counts.digest(2)
    };
    assert_ne!(digest(HELPER), digest(HELPER + 1));
}

/// Every condition of the exemption is load-bearing: break any one and the
/// unreadable task fails closed, naming the condition that failed.

#[test]
fn unreadable_task_fails_closed_unless_every_fuse_helper_condition_holds() {
    type Mutation = fn(&mut Fixture);
    let cases: [(&str, Mutation, &str); 9] = [
        (
            "own uid in every slot",
            |f| f.set_credentials(HELPER, HELPER, [f.uid; 4]),
            "not a single setuid-root task started by the daemon's uid",
        ),
        (
            "a second thread",
            |f| f.add_helper(HELPER, HELPER + 1),
            "not a single setuid-root task started by the daemon's uid",
        ),
        (
            "argv names another program",
            |f| {
                let argv = format!("sudo\0--\0/run/user/{}/doc\0", f.uid);
                std::fs::write(f.task(HELPER, HELPER).join("cmdline"), argv).unwrap();
            },
            "argv does not name the helper and an absolute normalized mountpoint",
        ),
        (
            "a relative mountpoint",
            |f| {
                std::fs::write(f.task(HELPER, HELPER).join("cmdline"), "fusermount3\0doc\0")
                    .unwrap();
            },
            "argv does not name the helper and an absolute normalized mountpoint",
        ),
        (
            "a mountpoint under the root",
            |f| {
                let argv = format!("fusermount3\0--\0{}\0", f.tree.root().join("mnt").display());
                std::fs::write(f.task(HELPER, HELPER).join("cmdline"), argv).unwrap();
            },
            "its mountpoint argument is at or under a root",
        ),
        (
            "a daemon mount under the root",
            |f| {
                let mount = f.tree.root().join("mnt").display().to_string();
                f.write_daemon_mounts(&format!("3 1 0:51 / {mount} rw - fuse fuse rw\n"));
            },
            "a mount lies at or under a root",
        ),
        (
            "another mount namespace",
            |f| {
                let mounts = f.mounts("").replace("1 0 00:00", "91 0 00:00");
                std::fs::write(f.task(HELPER, HELPER).join("mountinfo"), mounts).unwrap();
            },
            "its mount namespace is not the daemon's",
        ),
        (
            "an unreadable daemon mount table",
            |f| std::fs::remove_file(f.proc_root().join("self/mountinfo")).unwrap(),
            "the daemon's mountinfo is unreadable",
        ),
        (
            "another program",
            |f| std::fs::write(f.task(HELPER, HELPER).join("comm"), "bash\n").unwrap(),
            "persistent unreadable task tgid 702 pid 702 uid 0 comm \"bash\"",
        ),
    ];
    for (case, mutate, expected) in cases {
        let mut fixture = Fixture::new();
        mutate(&mut fixture);
        let error = fixture.prove().expect_err(case).to_string();
        assert!(
            error.contains("persistent unreadable task") && error.contains(expected),
            "{case}: {error}"
        );
    }
}

/// A non-permission failure is never exempt, even for a helper.

#[test]
fn fuse_mount_helper_with_a_vanished_inventory_entry_fails_closed() {
    let fixture = Fixture::new();
    std::fs::remove_file(fixture.task(HELPER, HELPER).join("maps")).unwrap();
    let error = fixture.prove().expect_err("maps vanished").to_string();
    assert!(
        error.contains("maps inventory disappeared for pid 702"),
        "{error}"
    );
}

/// The shared preliminary inventory records the helper's and the daemon's
/// mount paths, so only the root they name is refused.

#[test]
fn shared_inventory_exempts_the_helper_and_refuses_only_the_root_a_mount_names() {
    let fixture = Fixture::new();
    let (_other_temp, other) = {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("quarantine");
        std::fs::create_dir(&root).unwrap();
        let tree = crate::sandbox::git_worktree::prove_quarantine_tree_safe(&root).unwrap();
        (temp, tree)
    };
    let mount = fixture.tree.root().join("mnt").display().to_string();
    fixture.write_daemon_mounts(&format!("3 1 0:51 / {mount} rw - fuse fuse rw\n"));
    with_quarantine_holder_test_proc(fixture.proc_root(), fixture.uid, || {
        let inventory = std::sync::Arc::new(SharedQuarantineHolderInventory::capture(vec![
            fixture.tree.clone(),
            other.clone(),
        ]));
        assert!(inventory.failure.is_none(), "{:?}", inventory.failure);
        assert_eq!(inventory.exemptions.exempted_unreadable_pids(), [HELPER]);
        with_shared_quarantine_holder_inventory(inventory, || {
            let refused = prove_preliminary_quarantine_holders(&fixture.tree)
                .expect_err("a mount names this root")
                .to_string();
            assert!(refused.contains("retains quarantine"), "{refused}");
            let proof =
                prove_preliminary_quarantine_holders(&other).expect("the other root has a proof");
            assert_eq!(proof.exempted_unreadable_pids(), [HELPER]);
        });
    });
}
