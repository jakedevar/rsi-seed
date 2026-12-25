//! macOS holder inventory for the quarantine proof (#102): the libproc
//! counterpart of the Linux `/proc` walk in `scan_quarantine_holders`.
//!
//! A process of this uid (real or effective) holds the quarantined tree when
//! its working directory or executable lies beneath the root, when one of its
//! open vnode descriptors lies beneath the root or has the identity
//! (`st_dev`, `st_ino`) of a tree entry, or when any memory mapping does (a
//! mapping outlives the descriptor that made it; regions are read one by one
//! with `PROC_PIDREGIONPATHINFO`). A process that exits or turns zombie during
//! the scan holds nothing. Credentials are observed: when libproc withholds a
//! process's basic record (`EPERM`) its owner is read from the process table.
//!
//! Anything else unreadable about a same-uid process keeps the root, keeping
//! the errno, as does an over-long table, a work bound or the deadline. The one
//! exemption is proved exactly (`trusted_platform_process`): `EPERM` from a
//! platform binary running from an OS-owned root, the OS's own daemons that
//! hide their descriptors from every caller.

use super::{
    QUARANTINE_HOLDER_INVENTORY_INCOMPLETE, QuarantineHolderScanLimits, QuarantineHolderTarget,
};
use nix::libc;
use rsid_core::holders_macos as shared;
use rsid_core::libproc_macos::{errno, list_pids};
use std::cell::Cell;
use std::path::Path;
use std::time::Instant as StdInstant;

fn incomplete(pid: libc::pid_t, what: &str, code: i32) -> crate::error::DaemonError {
    crate::error::DaemonError::Process(format!(
        "{QUARANTINE_HOLDER_INVENTORY_INCOMPLETE} {what} unreadable for pid {pid}: errno {code}"
    ))
}

fn retained(pid: libc::pid_t, through: &str) -> crate::error::DaemonError {
    crate::error::DaemonError::Process(format!(
        "same-UID process {pid} retains quarantine through {through}"
    ))
}

/// The shared reader's target: the tree answers whether a read named the
/// quarantined tree, by path or identity, exactly as `holds` did. The
/// executable's identity is never read; no environment value is asked for.
struct ReaderTarget<'a> {
    tree: &'a dyn QuarantineHolderTarget,
    /// Set once the process's descriptor table was read: the reader reports
    /// the stage it reached, so `finish_task` keeps the same meaning it had
    /// when this module owned the walk.
    live: &'a Cell<bool>,
}

impl shared::HolderTarget for ReaderTarget<'_> {
    fn names_executable(&self, path: &Path) -> bool {
        self.tree.names_path(path)
    }
    fn observes(&self, path: &Path, identity: Option<shared::Identity>) -> bool {
        self.tree.names_path(path)
            || identity
                .is_some_and(|identity| self.tree.contains_identity(identity.dev, identity.ino))
    }
    fn descriptor_table_read(&self) {
        self.live.set(true);
    }
}

/// Why the pacing refused to continue: the deadline passed, or a work bound
/// was exceeded.
enum PaceRefusal {
    Deadline,
    FdCountOverflow,
    FdCountExceeded,
    RegionCountExceeded,
}

impl From<PaceRefusal> for crate::error::DaemonError {
    fn from(refusal: PaceRefusal) -> Self {
        match refusal {
            PaceRefusal::Deadline => crate::error::DaemonError::QuarantineProofDeferred,
            PaceRefusal::FdCountOverflow => {
                crate::error::DaemonError::Process("quarantine holder fd count overflowed".into())
            }
            PaceRefusal::FdCountExceeded => crate::error::DaemonError::Process(
                "quarantine holder fd count exceeded bound".into(),
            ),
            PaceRefusal::RegionCountExceeded => crate::error::DaemonError::Process(
                "quarantine holder memory region count exceeded bound".into(),
            ),
        }
    }
}

/// One complete pass over every process on the host.
pub(super) fn scan_quarantine_holders(
    self_uid: u32,
    tree: &dyn QuarantineHolderTarget,
    deadline: StdInstant,
    limits: QuarantineHolderScanLimits,
) -> crate::error::Result<()> {
    let pids = list_pids().ok_or_else(|| {
        crate::error::DaemonError::Process(format!(
            "quarantine holder process list failed: errno {}",
            errno()
        ))
    })?;
    scan_pids(&pids, self_uid, tree, deadline, limits)
}

fn scan_pids(
    pids: &[libc::pid_t],
    self_uid: u32,
    tree: &dyn QuarantineHolderTarget,
    deadline: StdInstant,
    limits: QuarantineHolderScanLimits,
) -> crate::error::Result<()> {
    if pids.len() > limits.max_proc_entries {
        return Err(crate::error::DaemonError::Process(
            "quarantine holder process count exceeded bound".into(),
        ));
    }
    let mut fd_entries = 0_usize;
    for &pid in pids {
        if StdInstant::now() >= deadline {
            return Err(crate::error::DaemonError::QuarantineProofDeferred);
        }
        // pid 0 is the kernel.
        if pid <= 0 {
            continue;
        }
        tree.begin_task();
        scan_process(
            &rsid_core::holders_macos::Libproc,
            pid,
            self_uid,
            tree,
            deadline,
            limits,
            &mut fd_entries,
        )?;
    }
    Ok(())
}

/// Whether `pid` was a live same-uid process whose inventory was read.
fn scan_process(
    inventory: &impl shared::Inventory,
    pid: libc::pid_t,
    self_uid: u32,
    tree: &dyn QuarantineHolderTarget,
    deadline: StdInstant,
    limits: QuarantineHolderScanLimits,
    fd_entries: &mut usize,
) -> crate::error::Result<bool> {
    let live_seen = Cell::new(false);
    let target = ReaderTarget {
        tree,
        live: &live_seen,
    };
    // The pacing the shared reader consults before every descriptor read and
    // every region query: the same fd and maps bounds, and the same deadline,
    // this module's own walk checked.
    let mut pace = |stage: shared::Pace| -> Result<(), PaceRefusal> {
        match stage {
            shared::Pace::Descriptor => {
                *fd_entries = fd_entries
                    .checked_add(1)
                    .ok_or(PaceRefusal::FdCountOverflow)?;
                if *fd_entries > limits.max_fd_entries {
                    return Err(PaceRefusal::FdCountExceeded);
                }
                if StdInstant::now() >= deadline {
                    return Err(PaceRefusal::Deadline);
                }
                Ok(())
            }
            shared::Pace::Region { index } => {
                if StdInstant::now() >= deadline {
                    return Err(PaceRefusal::Deadline);
                }
                // `index` counts the entries the walk has already read; the
                // query that finds the map's end reads no entry, so the bound
                // admits it. The Linux reader refuses the same way after its
                // read (`map_records > limits.max_maps_records`): more
                // entries than the bound is not proven complete, exactly the
                // bound is.
                if index > limits.max_maps_records {
                    return Err(PaceRefusal::RegionCountExceeded);
                }
                Ok(())
            }
        }
    };
    let outcome = match shared::scan_process(inventory, pid, self_uid, &target, &mut pace) {
        Err(shared::ScanStop::Fatal(refusal)) => return Err(refusal.into()),
        Err(shared::ScanStop::Outcome(outcome)) | Ok(outcome) => outcome,
    };
    // A live same-uid read reached at least the descriptor table and nothing
    // failed after it: the reader reports the stage it reached, and the
    // outcome whether the rest was read. A process that exits mid-walk counts
    // as live, the same as this module's own walk decided.
    let live = live_seen.get()
        && matches!(
            outcome,
            shared::ProcessOutcome::Unrelated | shared::ProcessOutcome::Clear
        );
    tree.finish_task(live);
    match outcome {
        shared::ProcessOutcome::Unrelated | shared::ProcessOutcome::Clear => Ok(live),
        shared::ProcessOutcome::Held(through) => {
            let through = match through {
                shared::Through::Executable => "its executable".to_string(),
                shared::Through::WorkingDirectory => "cwd".to_string(),
                shared::Through::Descriptor(fd) => format!("fd {fd}"),
                shared::Through::Mapping => "a memory mapping".to_string(),
                shared::Through::EnvironmentDirectory => {
                    unreachable!("the quarantine target asks for no environment")
                }
            };
            Err(retained(pid, &through))
        }
        shared::ProcessOutcome::Unproven(read) => {
            Err(incomplete(pid, read.read.as_str(), read.errno))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::git_worktree::{QuarantineTreeProof, prove_quarantine_tree_safe};
    use rsid_core::libproc_macos::{Credentials, Region, VnodeRef};
    use std::path::PathBuf;
    use std::time::Duration;

    /// A tree proof over a fresh canonical directory holding one file.
    fn tree_fixture() -> (tempfile::TempDir, QuarantineTreeProof, PathBuf) {
        let temp = tempfile::tempdir().expect("holder tree fixture");
        let root = std::fs::canonicalize(temp.path())
            .expect("canonical temp")
            .join("quarantine");
        std::fs::create_dir(&root).expect("quarantine root");
        let file = root.join("held");
        std::fs::write(&file, "holder bytes\n").expect("tree file");
        let proof = prove_quarantine_tree_safe(&root).expect("safe holder tree");
        (temp, proof, file)
    }

    fn scan_pids_for_test(
        tree: &QuarantineTreeProof,
        pids: &[libc::pid_t],
    ) -> crate::error::Result<()> {
        scan_pids(
            pids,
            nix::unistd::getuid().as_raw(),
            tree,
            StdInstant::now() + Duration::from_secs(60),
            QuarantineHolderScanLimits::default(),
        )
    }

    fn scan(tree: &QuarantineTreeProof) -> crate::error::Result<()> {
        scan_pids_for_test(tree, &[std::process::id() as libc::pid_t])
    }

    #[test]
    fn macos_scan_finds_a_process_holding_a_file_open_under_the_tree() {
        let (_temp, tree, file) = tree_fixture();
        scan(&tree).expect("an idle tree has no holder");
        let open = std::fs::File::open(&file).expect("hold the file open");
        let error = scan(&tree).expect_err("an open descriptor under the tree is a holder");
        assert!(error.to_string().contains("through fd"), "{error}");
        drop(open);
        scan(&tree).expect("the holder released the file");
    }

    #[test]
    fn macos_scan_finds_a_process_whose_cwd_is_inside_the_tree() {
        let (_temp, tree, _file) = tree_fixture();
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .current_dir(tree.root())
            .spawn()
            .expect("spawn a child inside the tree");
        let verdict = scan_pids_for_test(&tree, &[child.id() as libc::pid_t]);
        child.kill().ok();
        child.wait().ok();
        let error = verdict.expect_err("a child inside the tree is a holder");
        assert!(error.to_string().contains("through cwd"), "{error}");
        scan(&tree).expect("the child is gone");
    }

    #[test]
    fn macos_scan_finds_a_descriptor_by_identity_after_the_file_left_the_tree() {
        let (temp, tree, file) = tree_fixture();
        let open = std::fs::File::open(&file).expect("hold the file open");
        let outside = temp.path().join("moved");
        std::fs::rename(&file, &outside).expect("move the held file out of the tree");
        let error = scan(&tree).expect_err("the held inode is a tree entry");
        assert!(error.to_string().contains("through fd"), "{error}");
        drop(open);
    }

    #[test]
    fn macos_full_proof_retains_a_held_tree_and_proves_a_released_one() {
        let (_temp, tree, file) = tree_fixture();
        let uid = nix::unistd::getuid().as_raw();
        let open = std::fs::File::open(&file).expect("hold the file open");
        let prove = || {
            super::super::prove_quarantine_holders_with(
                &tree,
                QuarantineHolderScanLimits::default(),
                |tree, deadline, _| {
                    scan_pids(
                        &[std::process::id() as libc::pid_t],
                        uid,
                        tree,
                        deadline,
                        QuarantineHolderScanLimits::default(),
                    )
                },
            )
        };
        let error = prove().expect_err("a holder retains the quarantine");
        assert!(error.to_string().contains("retains quarantine"), "{error}");
        drop(open);
        let proof = prove().expect("no holder remains");
        assert!(proof.fixed_point_passes() >= 2);
    }

    /// A scripted process for driving each failure path of `scan_process`.
    struct Fake {
        credentials: Result<Credentials, i32>,
        cwd: Result<VnodeRef, i32>,
        executable: Result<Option<PathBuf>, i32>,
        fds: Result<Vec<shared::Descriptor>, i32>,
        fd: Result<Option<VnodeRef>, i32>,
        regions: Vec<Result<Option<Region>, i32>>,
        platform: Result<bool, i32>,
        next_region: std::cell::Cell<usize>,
    }

    impl Fake {
        fn quiet() -> Self {
            let uid = nix::unistd::getuid().as_raw();
            Self {
                credentials: Ok(Credentials {
                    uid,
                    ruid: uid,
                    zombie: false,
                }),
                cwd: Ok(vnode("/nowhere/cwd", 1, 1)),
                executable: Ok(Some(PathBuf::from("/usr/bin/true"))),
                fds: Ok(Vec::new()),
                fd: Ok(Some(vnode("/nowhere/fd", 1, 2))),
                regions: vec![Ok(None)],
                platform: Ok(false),
                next_region: std::cell::Cell::new(0),
            }
        }
    }

    fn vnode(path: &str, device: u64, inode: u64) -> VnodeRef {
        VnodeRef {
            path: PathBuf::from(path),
            device,
            inode,
        }
    }

    fn region(address: u64, size: u64, vnode: Option<VnodeRef>) -> Region {
        Region {
            address,
            size,
            vnode,
        }
    }

    fn one_vnode_fd() -> Result<Vec<shared::Descriptor>, i32> {
        Ok(vec![shared::Descriptor { fd: 3, vnode: true }])
    }

    impl shared::Inventory for Fake {
        // Never read: the quarantine target does not want the executable's
        // identity.
        fn exe_identity(&self, _: &Path) -> Result<Option<shared::Identity>, i32> {
            Ok(None)
        }
        fn credentials(&self, _: libc::pid_t) -> Result<Credentials, i32> {
            self.credentials
        }
        fn working_directory(&self, _: libc::pid_t) -> Result<VnodeRef, i32> {
            self.cwd.clone()
        }
        fn executable(&self, _: libc::pid_t) -> Result<Option<PathBuf>, i32> {
            self.executable.clone()
        }
        fn list_fds(&self, _: libc::pid_t) -> Result<Vec<shared::Descriptor>, i32> {
            self.fds.clone()
        }
        fn fd_vnode(&self, _: libc::pid_t, _: i32) -> Result<Option<VnodeRef>, i32> {
            self.fd.clone()
        }
        fn region_at(&self, _: libc::pid_t, _: u64) -> Result<Option<Region>, i32> {
            let index = self.next_region.get();
            self.next_region.set(index + 1);
            self.regions.get(index).cloned().unwrap_or(Ok(None))
        }
        fn platform_binary(&self, _: libc::pid_t) -> Result<bool, i32> {
            self.platform
        }
    }

    fn scan_fake(fake: &Fake, tree: &QuarantineTreeProof) -> crate::error::Result<bool> {
        scan_fake_with(fake, tree, QuarantineHolderScanLimits::default())
    }

    fn scan_fake_with(
        fake: &Fake,
        tree: &QuarantineTreeProof,
        limits: QuarantineHolderScanLimits,
    ) -> crate::error::Result<bool> {
        let mut fd_entries = 0;
        scan_process(
            fake,
            4242,
            nix::unistd::getuid().as_raw(),
            tree,
            StdInstant::now() + Duration::from_secs(60),
            limits,
            &mut fd_entries,
        )
    }

    #[test]
    fn every_unexplained_read_failure_of_a_same_uid_process_keeps_the_root() {
        let (_temp, tree, _file) = tree_fixture();
        assert!(scan_fake(&Fake::quiet(), &tree).expect("a quiet process holds nothing"));
        type Break = fn(&mut Fake, i32);
        let breaks: [(&str, Break); 6] = [
            ("credentials", |f, c| f.credentials = Err(c)),
            ("working directory", |f, c| f.cwd = Err(c)),
            ("executable", |f, c| f.executable = Err(c)),
            ("descriptor table", |f, c| f.fds = Err(c)),
            ("descriptor", |f, c| {
                f.fds = one_vnode_fd();
                f.fd = Err(c);
            }),
            ("memory regions", |f, c| f.regions = vec![Err(c)]),
        ];
        for (what, break_it) in breaks {
            // EPERM is no exemption for a same-uid process: it is not a proof of
            // foreign credentials, only an unread inventory. Nor is EIO.
            for code in [libc::EPERM, libc::EIO, libc::ENOMEM] {
                let mut fake = Fake::quiet();
                break_it(&mut fake, code);
                let error = scan_fake(&fake, &tree)
                    .expect_err(&format!("{what} errno {code} must keep the root"));
                let text = error.to_string();
                assert!(
                    text.contains(QUARANTINE_HOLDER_INVENTORY_INCOMPLETE)
                        && text.contains(&format!("{what} unreadable"))
                        && text.contains(&format!("errno {code}")),
                    "{what} {code}: {text}"
                );
            }
        }
    }

    #[test]
    fn a_confirmed_exit_a_foreign_owner_or_a_pathless_descriptor_holds_nothing() {
        let (_temp, tree, _file) = tree_fixture();
        type Break = fn(&mut Fake);
        let gone: [(&str, Break); 5] = [
            ("credentials", |f| f.credentials = Err(libc::ESRCH)),
            ("working directory", |f| f.cwd = Err(libc::ESRCH)),
            ("descriptor table", |f| f.fds = Err(libc::ESRCH)),
            ("descriptor", |f| {
                f.fds = one_vnode_fd();
                f.fd = Err(libc::ESRCH);
            }),
            ("memory regions", |f| f.regions = vec![Err(libc::ESRCH)]),
        ];
        for (what, break_it) in gone {
            let mut fake = Fake::quiet();
            break_it(&mut fake);
            // A process that exited mid-scan is not a live reader of anything.
            let live = scan_fake(&fake, &tree).unwrap_or_else(|e| panic!("{what}: {e}"));
            assert_eq!(live, what == "memory regions", "{what}");
        }
        // The owner is observed: a process of another user is skipped without
        // reading its inventory, which would fail.
        let mut foreign = Fake::quiet();
        foreign.credentials = Ok(Credentials {
            uid: u32::MAX - 1,
            ruid: u32::MAX - 1,
            zombie: false,
        });
        foreign.cwd = Err(libc::EPERM);
        assert!(!scan_fake(&foreign, &tree).expect("foreign owner is skipped"));
        let mut zombie = Fake::quiet();
        zombie.credentials = zombie
            .credentials
            .map(|c| Credentials { zombie: true, ..c });
        zombie.cwd = Err(libc::EPERM);
        assert!(!scan_fake(&zombie, &tree).expect("a zombie is skipped"));
        // An exited executable and an unlinked descriptor name no tree entry.
        let mut pathless = Fake::quiet();
        pathless.executable = Ok(None);
        pathless.fds = one_vnode_fd();
        pathless.fd = Ok(None);
        assert!(scan_fake(&pathless, &tree).expect("nothing to hold"));
    }

    #[test]
    fn a_mapped_region_of_a_tree_file_holds_it_by_path_or_identity() {
        use std::os::unix::fs::MetadataExt;
        let (_temp, tree, file) = tree_fixture();
        let meta = std::fs::metadata(&file).unwrap();
        let mut by_path = Fake::quiet();
        by_path.regions = vec![
            Ok(Some(region(0x1000, 0x1000, None))),
            Ok(Some(region(
                0x4000,
                0x1000,
                Some(vnode(file.to_str().unwrap(), 0, 0)),
            ))),
        ];
        let error = scan_fake(&by_path, &tree).expect_err("a mapped tree path holds the tree");
        assert!(error.to_string().contains("a memory mapping"), "{error}");
        let mut by_identity = Fake::quiet();
        by_identity.regions = vec![Ok(Some(region(
            0x4000,
            0x1000,
            Some(vnode("/moved/away", meta.dev(), meta.ino())),
        )))];
        let error = scan_fake(&by_identity, &tree).expect_err("a mapped tree inode holds it");
        assert!(error.to_string().contains("a memory mapping"), "{error}");
        // A mapping of something else does not.
        let mut elsewhere = Fake::quiet();
        elsewhere.regions = vec![Ok(Some(region(
            0x4000,
            0x1000,
            Some(vnode("/usr/lib/dyld", 1, 3)),
        )))];
        assert!(scan_fake(&elsewhere, &tree).expect("an unrelated mapping"));
    }

    #[test]
    fn the_region_walk_is_bounded_and_must_advance() {
        let (_temp, tree, _file) = tree_fixture();
        let crowded = |count: usize| {
            let mut fake = Fake::quiet();
            fake.regions = (0..count)
                .map(|n| {
                    Ok(Some(region(
                        0x1000 * (u64::try_from(n).unwrap() + 1),
                        0x1000,
                        None,
                    )))
                })
                .collect();
            fake
        };
        let mut limits = QuarantineHolderScanLimits::default();
        limits.max_maps_records = 3;
        let error = scan_fake_with(&crowded(4), &tree, limits).expect_err("over the bound");
        assert!(error.to_string().contains("exceeded bound"), "{error}");
        // A fresh fake per call: the fake's region cursor is consumed by a
        // scan. The bound counts entries read, so exactly its entries are
        // read to the end, not refused at the query that finds the map's end.
        limits.max_maps_records = 4;
        assert!(scan_fake_with(&crowded(4), &tree, limits).expect("within the bound"));
        // An empty region has no extent: the walk steps past it and ends.
        let mut empty = Fake::quiet();
        empty.regions = vec![Ok(Some(region(0x1000, 0, None))), Ok(None)];
        assert!(scan_fake(&empty, &tree).expect("an empty region is skipped"));
        // A region that does not move the walk on never ends: refuse it.
        for backwards in [region(0x1000, 0x1000, None), region(0x4000, u64::MAX, None)] {
            let mut fake = Fake::quiet();
            fake.regions = vec![Ok(Some(region(0x4000, 0x1000, None))), Ok(Some(backwards))];
            let error = scan_fake(&fake, &tree).expect_err("a stuck walk is incomplete");
            assert!(
                error.to_string().contains("memory regions unreadable"),
                "{error}"
            );
        }
    }

    #[test]
    fn only_a_proved_platform_daemon_may_withhold_its_descriptors_or_mappings() {
        let (_temp, tree, file) = tree_fixture();
        let hides = |executable: Option<&str>, platform: Result<bool, i32>, code: i32| {
            let mut fake = Fake::quiet();
            fake.executable = Ok(executable.map(PathBuf::from));
            fake.platform = platform;
            fake.fds = one_vnode_fd();
            fake.fd = Err(code);
            let by_fd = scan_fake(&fake, &tree);
            let mut fake = Fake::quiet();
            fake.executable = Ok(executable.map(PathBuf::from));
            fake.platform = platform;
            fake.regions = vec![Err(code)];
            (by_fd, scan_fake(&fake, &tree))
        };
        // dmd-like: EPERM, platform binary, OS-owned executable.
        let (by_fd, by_region) = hides(Some("/usr/libexec/dmd"), Ok(true), libc::EPERM);
        assert!(by_fd.expect("exempt"));
        assert!(by_region.expect("exempt"));
        // Each leg of the proof is required.
        let dmd = Some("/usr/libexec/dmd");
        let denied = [
            ("not a platform binary", hides(dmd, Ok(false), libc::EPERM)),
            (
                "signature unreadable",
                hides(dmd, Err(libc::EPERM), libc::EPERM),
            ),
            (
                "executable outside the OS roots",
                hides(Some("/Users/x/dmd"), Ok(true), libc::EPERM),
            ),
            ("executable unknown", hides(None, Ok(true), libc::EPERM)),
            ("a different errno", hides(dmd, Ok(true), libc::EIO)),
        ];
        for (why, (by_fd, by_region)) in denied {
            assert!(by_fd.is_err(), "{why}: descriptor");
            assert!(by_region.is_err(), "{why}: regions");
        }
        // A platform binary copied into the tree is its executable, not an exemption.
        let mut copied = Fake::quiet();
        copied.executable = Ok(Some(file));
        copied.platform = Ok(true);
        let error = scan_fake(&copied, &tree).expect_err("the executable is in the tree");
        assert!(error.to_string().contains("its executable"), "{error}");
    }

    /// Re-executed by the test below as an isolated child: maps the file named
    /// in the environment, closes the descriptor, reports and stays alive.

    #[test]
    fn mmap_holder_child_helper() {
        use std::io::Write;
        let Some(path) = rsi_common::identity::env_var_os("SEED_TEST_MMAP_HOLDER_FILE") else {
            return;
        };
        let file = std::fs::File::open(path).expect("open the file to map");
        // SAFETY: maps a regular file read-only and never unmaps it.
        let map = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                4096,
                libc::PROT_READ,
                libc::MAP_PRIVATE,
                std::os::unix::io::AsRawFd::as_raw_fd(&file),
                0,
            )
        };
        assert_ne!(map, libc::MAP_FAILED);
        drop(file);
        // libtest prefixes this line with "test <name> ... ".
        println!("MMAP-HELD");
        std::io::stdout().flush().unwrap();
        std::thread::sleep(Duration::from_secs(60));
    }

    #[test]
    fn macos_scan_finds_a_file_mapped_by_a_child_whose_descriptor_is_closed() {
        use std::io::{BufRead, BufReader};
        let (_temp, tree, file) = tree_fixture();
        std::fs::write(&file, vec![7u8; 4096]).unwrap();
        scan(&tree).expect("an idle tree has no holder");
        let elsewhere = tempfile::tempdir().unwrap();
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "reaper::holders_macos::tests::mmap_holder_child_helper",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("SEED_TEST_MMAP_HOLDER_FILE", &file)
            // Neither its cwd nor its executable is inside the tree.
            .current_dir(elsewhere.path())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("spawn the mapping child");
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let ready = lines.any(|line| line.is_ok_and(|line| line.contains("MMAP-HELD")));
        let verdict = scan_pids_for_test(&tree, &[child.id() as libc::pid_t]);
        child.kill().ok();
        child.wait().ok();
        assert!(ready, "the child mapped the file");
        let error = verdict.expect_err("a mapping with a closed descriptor holds the tree");
        assert!(error.to_string().contains("a memory mapping"), "{error}");
        scan(&tree).expect("the child is gone");
    }
}
