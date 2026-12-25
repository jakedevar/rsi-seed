//! The shared holder-inventory reader: one strict per-process scan that
//! every same-uid holder proof uses (#89 build-cache reclaim, #102/#3091
//! quarantine reaper, #1127). The caller supplies an [`Inventory`] (the
//! platform's reader, or a fake in tests) and a [`HolderTarget`] that answers
//! and records what each read named; this module decides, for one process,
//! whether it
//!
//! * holds the target ([`ProcessOutcome::Held`]),
//! * was read completely and holds nothing ([`ProcessOutcome::Clear`]),
//! * was never a live same-uid reader, or exited while being read
//!   ([`ProcessOutcome::Unrelated`]), or
//! * could not be read, naming the read and its `errno`
//!   ([`ProcessOutcome::Unproven`]).
//!
//! Fail closed: a read the kernel withholds (`EPERM`) is unproven. The one
//! exemption is proved, not assumed ([`trusted_platform_process`]): exactly
//! `EPERM`, a kernel-confirmed platform binary whose executable lies under an
//! OS-owned root. A memory-region walk that does not advance, or overflows,
//! cannot be trusted to end and is unproven.
//!
//! The decision logic here is portable and unit-tested on every platform
//! through a fake `Inventory` (hub #6218); the macOS-only module binds it to
//! libproc. Policy above the scan — what a held tree means, which refusals
//! aggregate, how the outcome maps to proof failures — belongs to the caller.
//! Each crate keeps its own decision mapping over [`ProcessOutcome`].

use nix::libc;
use std::path::{Path, PathBuf};

/// The process (or its descriptor) is gone: `ESRCH`.
#[must_use]
pub const fn exited(code: i32) -> bool {
    code == libc::ESRCH
}

/// The kernel reads one process is inventoried through; libproc in production,
/// a fake in tests.
pub trait Inventory {
    fn credentials(&self, pid: libc::pid_t) -> Result<Credentials, i32>;
    fn working_directory(&self, pid: libc::pid_t) -> Result<VnodeRef, i32>;
    fn executable(&self, pid: libc::pid_t) -> Result<Option<PathBuf>, i32>;
    /// `(st_dev, st_ino)` of a path, `Ok(None)` when it is gone. The default
    /// stats the file; `NotFound` is gone, any other error names its `errno`.
    fn exe_identity(&self, path: &Path) -> Result<Option<Identity>, i32> {
        match std::fs::metadata(path) {
            Ok(meta) => Ok(Some(Identity {
                dev: std::os::unix::fs::MetadataExt::dev(&meta),
                ino: std::os::unix::fs::MetadataExt::ino(&meta),
            })),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.raw_os_error().unwrap_or(libc::EIO)),
        }
    }
    fn list_fds(&self, pid: libc::pid_t) -> Result<Vec<Descriptor>, i32>;
    fn fd_vnode(&self, pid: libc::pid_t, fd: i32) -> Result<Option<VnodeRef>, i32>;
    fn region_at(&self, pid: libc::pid_t, address: u64) -> Result<Option<Region>, i32>;
    fn platform_binary(&self, pid: libc::pid_t) -> Result<bool, i32>;
    /// The raw `KERN_PROCARGS2` record, when the caller wants the process
    /// environment ([`HolderTarget::wants_environment`]).
    fn arguments(&self, pid: libc::pid_t) -> Result<Vec<u8>, i32> {
        let _ = pid;
        Err(libc::EINVAL)
    }
}

/// Device and inode of a filesystem object.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Identity {
    pub dev: u64,
    pub ino: u64,
}

/// The credentials of a process and whether it is a zombie.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Credentials {
    /// Effective uid.
    pub uid: u32,
    /// Real uid.
    pub ruid: u32,
    pub zombie: bool,
}

/// A vnode a process refers to: its resolved path and its `st_dev`/`st_ino`
/// (the encoding `std::fs::Metadata::dev`/`ino` report).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VnodeRef {
    pub path: PathBuf,
    pub device: u64,
    pub inode: u64,
}

/// One memory region of a process: its range and, when a file backs it, that
/// file's vnode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Region {
    pub address: u64,
    pub size: u64,
    pub vnode: Option<VnodeRef>,
}

/// One entry of a process's descriptor table: the descriptor number and
/// whether it names a vnode — a file, directory or device node the scan can
/// follow into the tree. A non-vnode entry (a socket, a pipe) names no tree
/// entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Descriptor {
    pub fd: i32,
    pub vnode: bool,
}

/// The target one scan is proved against. Implementations record what each
/// read named (the reference the process holds) and answer whether the target
/// is held through it.
pub trait HolderTarget {
    /// A task begins: implementations that gather references per process
    /// (the reaper's two-phase proof) start a fresh pending set.
    fn begin_task(&self) {}
    /// A task ended; `live` is whether the process was read as a live
    /// same-uid process ([`ProcessOutcome::Clear`] or [`ProcessOutcome::Held`]).
    fn finish_task(&self, _live: bool) {}
    /// The descriptor-table stage completed (read, or skipped by the
    /// platform-binary exemption). A caller that commits what it saw per
    /// process learns the process was read at least this far even when a
    /// later read fails or the process exits mid-walk.
    fn descriptor_table_read(&self) {}
    /// The process's executable names this path: record the reference and
    /// answer whether the path alone is inside the target. The executable's
    /// identity is never matched against the target here; a caller that wants
    /// it recorded opts in with [`HolderTarget::wants_executable_identity`].
    fn names_executable(&self, _path: &Path) -> bool {
        false
    }
    /// Whether the executable's identity is read and recorded.
    fn wants_executable_identity(&self) -> bool {
        false
    }
    /// A read named this path with this identity (when known): record the
    /// reference and answer whether the path or the identity is inside the
    /// target.
    fn observes(&self, _path: &Path, _identity: Option<Identity>) -> bool {
        false
    }
    /// An identity with no path (an executable whose name is gone): record it.
    fn observes_identity(&self, _identity: Identity) {}
    /// Whether the raw process arguments are read for an environment value.
    fn wants_environment(&self) -> bool {
        false
    }
    /// A `CARGO_TARGET_DIR`-style value from the process environment,
    /// resolved against its cwd: whether it names a directory in the target.
    fn names_environment_directory(&self, _value: &[u8], _cwd: Option<&Path>) -> bool {
        false
    }
}

/// Where Apple's platform binaries live: the signed system volume and the
/// `/usr`, `/bin` and `/sbin` trees SIP protects. A user cannot add a file
/// here, so a platform binary running from one is the OS's own daemon.
pub const PLATFORM_EXECUTABLE_ROOTS: [&str; 5] =
    ["/System/", "/usr/", "/bin/", "/sbin/", "/Library/Apple/"];

/// The one exemption from an unreadable inventory: the OS's own daemons that
/// run as this user and withhold their descriptors and mappings (`EPERM`).
/// It is proved, not assumed: the errno is exactly `EPERM`, the kernel marks
/// the process a platform binary (`csops`), and its executable lies under an
/// OS-owned root. Any other failure, a failed signature read or an unknown
/// executable keeps the target. A caller with a candidate tree adds the
/// "outside the target" leg itself (a platform binary copied into the tree is
/// its executable, not an exemption).
pub fn trusted_platform_process(
    inventory: &impl Inventory,
    pid: libc::pid_t,
    executable: Option<&Path>,
    code: i32,
) -> bool {
    code == libc::EPERM
        && executable.is_some_and(|exe| {
            PLATFORM_EXECUTABLE_ROOTS
                .iter()
                .any(|root| exe.starts_with(root))
        })
        && inventory.platform_binary(pid) == Ok(true)
}

/// Which read could not be taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Read {
    Credentials,
    WorkingDirectory,
    Executable,
    ExecutableIdentity,
    DescriptorTable,
    Descriptor,
    MemoryRegions,
    Arguments,
}

impl Read {
    /// The name the incomplete-inventory diagnostics print.
    pub fn as_str(self) -> &'static str {
        match self {
            Read::Credentials => "credentials",
            Read::WorkingDirectory => "working directory",
            Read::Executable => "executable",
            Read::ExecutableIdentity => "executable identity",
            Read::DescriptorTable => "descriptor table",
            Read::Descriptor => "descriptor",
            Read::MemoryRegions => "memory regions",
            Read::Arguments => "arguments",
        }
    }
}

/// How a live same-uid process holds the target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Through {
    /// Its executable lies inside the target.
    Executable,
    /// Its working directory lies inside the target.
    WorkingDirectory,
    /// One open descriptor names the target.
    Descriptor(i32),
    /// A mapping (with the descriptor closed or not) names the target.
    Mapping,
    /// An environment value resolves to a directory in the target.
    EnvironmentDirectory,
}

/// One unread read: the inventory of this process cannot be proved complete.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnprovenRead {
    pub pid: libc::pid_t,
    pub read: Read,
    pub errno: i32,
}

/// The verdict for one process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessOutcome {
    /// Not a live same-uid reader of anything relevant: another owner's
    /// process, a zombie, or one that exited while being read. Whatever it
    /// held, it holds no longer.
    Unrelated,
    /// Read completely: it holds nothing of the target.
    Clear,
    /// Read completely: it holds the target through this read.
    Held(Through),
    /// The named read failed with this errno: the inventory is unproven.
    Unproven(UnprovenRead),
}

/// What pacing can refuse before a read: the descriptor table or one
/// descriptor, or a region query. A region query's `index` counts the
/// entries the walk has already read; the query that finds the map's end
/// reads no entry, so a caller bounding the entry count admits it and
/// refuses from `index > bound`.
#[derive(Debug, Clone, Copy)]
pub enum Pace {
    Descriptor,
    Region { index: usize },
}

/// A verdict, or the caller's pacing refused to continue and the scan stops.
#[derive(Debug)]
pub enum ScanStop<E> {
    Outcome(ProcessOutcome),
    Fatal(E),
}

/// Walk one process's memory regions strictly: the next query must lie
/// strictly beyond `address`, or the walk cannot be trusted to end and is
/// unproven. An empty region has no extent: the walk steps one byte past it
/// (an overflow is as stuck as a backwards region).
pub fn next_region_address(address: u64, region: &Region) -> Option<u64> {
    if region.size == 0 {
        region.address.max(address).checked_add(1)
    } else {
        region.address.checked_add(region.size)
    }
    .filter(|next| *next > address)
}

/// Scan one process strictly. `pace` is consulted before every descriptor
/// read and every region query; an `Err` there stops the scan and is
/// propagated as [`ScanStop::Fatal`].
pub fn scan_process<E>(
    inventory: &impl Inventory,
    pid: libc::pid_t,
    self_uid: u32,
    target: &impl HolderTarget,
    pace: &mut impl FnMut(Pace) -> Result<(), E>,
) -> Result<ProcessOutcome, ScanStop<E>> {
    // Credentials are observed, never assumed: when libproc withholds the
    // basic record, the process table still names the owner. A process whose
    // owner cannot be read at all is unproven.
    let info = match inventory.credentials(pid) {
        Ok(info) => info,
        Err(code) if exited(code) => return Ok(ProcessOutcome::Unrelated),
        Err(code) => {
            return Ok(ProcessOutcome::Unproven(UnprovenRead {
                pid,
                read: Read::Credentials,
                errno: code,
            }));
        }
    };
    // Effective uid first (a setuid tool running as root keeps this user's
    // real uid and root's effective one, and its inventory is read), then the
    // real uid: a process running as this user by either credential is this
    // user's reader. Matching the real uid is macOS-only: the macOS scan runs
    // where setuid helpers commonly hold trees open, and libproc reports both
    // uids; the euid-only reclaim decision stands everywhere else (#1127).
    // A zombie has dropped its descriptors and its cwd: it holds nothing.
    if (info.uid != self_uid && info.ruid != self_uid) || info.zombie {
        return Ok(ProcessOutcome::Unrelated);
    }
    // The executable first: the exemption below needs to know what runs.
    let executable = match inventory.executable(pid) {
        Ok(Some(exe)) if target.names_executable(&exe) => {
            return Ok(ProcessOutcome::Held(Through::Executable));
        }
        Ok(executable) => executable,
        Err(code) => {
            return Ok(ProcessOutcome::Unproven(UnprovenRead {
                pid,
                read: Read::Executable,
                errno: code,
            }));
        }
    };
    let trusted = |code| trusted_platform_process(inventory, pid, executable.as_deref(), code);
    let cwd = match inventory.working_directory(pid) {
        Ok(cwd) => {
            if target.observes(
                &cwd.path,
                Some(Identity {
                    dev: cwd.device,
                    ino: cwd.inode,
                }),
            ) {
                return Ok(ProcessOutcome::Held(Through::WorkingDirectory));
            }
            Some(cwd.path)
        }
        Err(code) if exited(code) => return Ok(ProcessOutcome::Unrelated),
        Err(code) if trusted(code) => None,
        Err(code) => {
            return Ok(ProcessOutcome::Unproven(UnprovenRead {
                pid,
                read: Read::WorkingDirectory,
                errno: code,
            }));
        }
    };
    scan_environment_fds_and_regions(inventory, pid, &executable, cwd, target, pace)
}

/// The executable-identity read, the raw arguments and the rest of the
/// inventory: descriptors, then the mapped files.
fn scan_environment_fds_and_regions<E>(
    inventory: &impl Inventory,
    pid: libc::pid_t,
    executable: &Option<PathBuf>,
    cwd: Option<PathBuf>,
    target: &impl HolderTarget,
    pace: &mut impl FnMut(Pace) -> Result<(), E>,
) -> Result<ProcessOutcome, ScanStop<E>> {
    // The executable's path is resolved; its identity comes from the file,
    // which may have been replaced or unlinked since `exec` (the path stays a
    // reference, as a ` (deleted)` target does). An identity the kernel
    // withholds (`EPERM`) still names the path.
    if target.wants_executable_identity() {
        if let Some(path) = executable {
            match inventory.exe_identity(path) {
                Ok(identity) => {
                    if let Some(identity) = identity {
                        target.observes_identity(identity);
                        target.observes(path, Some(identity));
                    } else {
                        target.observes(path, None);
                    }
                }
                Err(code) if code == libc::EPERM => {
                    target.observes(path, None);
                }
                Err(code) => {
                    return Ok(ProcessOutcome::Unproven(UnprovenRead {
                        pid,
                        read: Read::ExecutableIdentity,
                        errno: code,
                    }));
                }
            }
        }
    }
    // The raw arguments, for an environment value the target cares about
    // (`CARGO_TARGET_DIR`): one whose pid is gone answers `ESRCH`, and a
    // process that withholds its arguments (or is exiting) answers `EINVAL`,
    // as `libproc_macos::process_arguments` documents. That refusal is not
    // treated as unproven here, so the rest of the inventory is still read;
    // whether that refusal must hold the candidate is hub review R3 (#6218),
    // checked on the Mac dry run.
    if target.wants_environment() {
        match inventory.arguments(pid) {
            Ok(record) => {
                if target.names_environment_directory(&record, cwd.as_deref()) {
                    return Ok(ProcessOutcome::Held(Through::EnvironmentDirectory));
                }
            }
            Err(code) if exited(code) => {
                return Ok(ProcessOutcome::Unrelated);
            }
            Err(code) if code == libc::EINVAL => {}
            Err(code) => {
                return Ok(ProcessOutcome::Unproven(UnprovenRead {
                    pid,
                    read: Read::Arguments,
                    errno: code,
                }));
            }
        }
    }
    let fds = match inventory.list_fds(pid) {
        Ok(fds) => fds,
        Err(code) if exited(code) => return Ok(ProcessOutcome::Unrelated),
        Err(code) if trusted_platform_process(inventory, pid, executable.as_deref(), code) => {
            Vec::new()
        }
        Err(code) => {
            return Ok(ProcessOutcome::Unproven(UnprovenRead {
                pid,
                read: Read::DescriptorTable,
                errno: code,
            }));
        }
    };
    for descriptor in fds.iter().filter(|descriptor| descriptor.vnode) {
        match pace(Pace::Descriptor) {
            Ok(()) => {}
            Err(error) => return Err(ScanStop::Fatal(error)),
        }
        match inventory.fd_vnode(pid, descriptor.fd) {
            Ok(Some(vnode)) => {
                if target.observes(
                    &vnode.path,
                    Some(Identity {
                        dev: vnode.device,
                        ino: vnode.inode,
                    }),
                ) {
                    return Ok(ProcessOutcome::Held(Through::Descriptor(descriptor.fd)));
                }
            }
            // A closed or pathless (unlinked) descriptor names no tree entry; a
            // withheld one (`EPERM`) is an unreadable inventory.
            Ok(None) => {}
            Err(code) if exited(code) => return Ok(ProcessOutcome::Unrelated),
            Err(code) if trusted_platform_process(inventory, pid, executable.as_deref(), code) => {}
            Err(code) => {
                return Ok(ProcessOutcome::Unproven(UnprovenRead {
                    pid,
                    read: Read::Descriptor,
                    errno: code,
                }));
            }
        }
    }
    // The descriptor table was read and every named descriptor was followed
    // without stopping: the table is fully walked.
    target.descriptor_table_read();
    scan_regions(inventory, pid, executable, target, pace)
}

/// Files mapped into `pid` through any mapping, including one whose
/// descriptor is closed (an `mmap` outlives its fd). The walk is paced; a
/// region that cannot be read, a walk that does not advance, or one the
/// pacing refuses, stops the scan closed.
fn scan_regions<E>(
    inventory: &impl Inventory,
    pid: libc::pid_t,
    executable: &Option<PathBuf>,
    target: &impl HolderTarget,
    pace: &mut impl FnMut(Pace) -> Result<(), E>,
) -> Result<ProcessOutcome, ScanStop<E>> {
    let mut address = 0_u64;
    let mut records = 0_usize;
    loop {
        match pace(Pace::Region { index: records }) {
            Ok(()) => {}
            Err(error) => return Err(ScanStop::Fatal(error)),
        }
        let region = match inventory.region_at(pid, address) {
            Ok(Some(region)) => region,
            Ok(None) => return Ok(ProcessOutcome::Clear),
            // Exited during the walk: it holds nothing now.
            Err(code) if exited(code) => return Ok(ProcessOutcome::Unrelated),
            // The OS's own daemons withhold their mappings like their
            // descriptors.
            Err(code) if trusted_platform_process(inventory, pid, executable.as_deref(), code) => {
                return Ok(ProcessOutcome::Clear);
            }
            Err(code) => {
                return Ok(ProcessOutcome::Unproven(UnprovenRead {
                    pid,
                    read: Read::MemoryRegions,
                    errno: code,
                }));
            }
        };
        if let Some(vnode) = &region.vnode {
            if target.observes(
                &vnode.path,
                Some(Identity {
                    dev: vnode.device,
                    ino: vnode.inode,
                }),
            ) {
                return Ok(ProcessOutcome::Held(Through::Mapping));
            }
        }
        // The next query must lie beyond this one, or the walk is not
        // advancing and cannot be trusted to end.
        match next_region_address(address, &region) {
            Some(next) => address = next,
            None => {
                return Ok(ProcessOutcome::Unproven(UnprovenRead {
                    pid,
                    read: Read::MemoryRegions,
                    errno: libc::EIO,
                }));
            }
        }
        records += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nix::libc;
    use std::cell::{Cell, RefCell};

    const UID: u32 = 501;
    const PID: libc::pid_t = 4242;

    /// A scripted process inventory driving every failure path of
    /// `scan_process`: the fake the three crates' proofs share through this
    /// module's tests.
    struct Fake {
        credentials: Result<Credentials, i32>,
        cwd: Result<VnodeRef, i32>,
        executable: Result<Option<PathBuf>, i32>,
        exe_identity: Result<Option<Identity>, i32>,
        fds: Result<Vec<Descriptor>, i32>,
        fd: Result<Option<VnodeRef>, i32>,
        regions: Vec<Result<Option<Region>, i32>>,
        platform: Result<bool, i32>,
        next_region: Cell<usize>,
    }

    impl Fake {
        /// A quiet same-uid process holding nothing: one vnode descriptor and
        /// no mappings outside its cwd and executable.
        fn quiet() -> Self {
            Self {
                credentials: Ok(Credentials {
                    uid: UID,
                    ruid: UID,
                    zombie: false,
                }),
                cwd: Ok(vnode("/nowhere/cwd", 1, 1)),
                executable: Ok(Some(PathBuf::from("/usr/bin/true"))),
                exe_identity: Ok(Some(Identity { dev: 1, ino: 9 })),
                fds: Ok(one_vnode_fd()),
                fd: Ok(Some(vnode("/nowhere/fd", 1, 2))),
                regions: vec![Ok(None)],
                platform: Ok(false),
                next_region: Cell::new(0),
            }
        }
    }

    impl Inventory for Fake {
        fn credentials(&self, _: libc::pid_t) -> Result<Credentials, i32> {
            self.credentials
        }
        fn working_directory(&self, _: libc::pid_t) -> Result<VnodeRef, i32> {
            self.cwd.clone()
        }
        fn executable(&self, _: libc::pid_t) -> Result<Option<PathBuf>, i32> {
            self.executable.clone()
        }
        fn exe_identity(&self, _: &Path) -> Result<Option<Identity>, i32> {
            self.exe_identity
        }
        fn list_fds(&self, _: libc::pid_t) -> Result<Vec<Descriptor>, i32> {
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

    /// A target rooted at one path, matching paths under it and any of a set
    /// of identities, recording every reference a read named.
    struct Tree {
        root: PathBuf,
        idents: Vec<Identity>,
        wants_exe_identity: bool,
        observed: RefCell<Vec<String>>,
    }

    impl Tree {
        fn at(root: &str) -> Self {
            Self {
                root: PathBuf::from(root),
                idents: Vec::new(),
                wants_exe_identity: false,
                observed: RefCell::new(Vec::new()),
            }
        }
        fn with_identity(mut self, dev: u64, ino: u64) -> Self {
            self.idents.push(Identity { dev, ino });
            self
        }
        fn with_exe_identity(mut self) -> Self {
            self.wants_exe_identity = true;
            self
        }
        fn record(&self, what: String) {
            self.observed.borrow_mut().push(what);
        }
    }

    impl HolderTarget for Tree {
        fn names_executable(&self, path: &Path) -> bool {
            self.record(format!("executable {}", path.display()));
            path.starts_with(&self.root)
        }
        fn wants_executable_identity(&self) -> bool {
            self.wants_exe_identity
        }
        fn observes(&self, path: &Path, identity: Option<Identity>) -> bool {
            self.record(match identity {
                Some(identity) => format!(
                    "reference {} [{}:{}]",
                    path.display(),
                    identity.dev,
                    identity.ino
                ),
                None => format!("reference {}", path.display()),
            });
            path.starts_with(&self.root)
                || identity.is_some_and(|identity| self.idents.contains(&identity))
        }
        fn observes_identity(&self, identity: Identity) {
            self.record(format!("identity {}:{}", identity.dev, identity.ino));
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

    fn one_vnode_fd() -> Vec<Descriptor> {
        vec![Descriptor { fd: 3, vnode: true }]
    }

    fn pace_ok() -> impl FnMut(Pace) -> Result<(), std::convert::Infallible> {
        |_| Ok(())
    }

    fn scan(fake: &Fake, tree: &Tree) -> ProcessOutcome {
        let mut pace = pace_ok();
        match scan_process(fake, PID, UID, tree, &mut pace) {
            Ok(outcome) => outcome,
            Err(stop) => match stop {
                ScanStop::Fatal(never) => match never {},
                ScanStop::Outcome(_) => unreachable!("Infallible pace"),
            },
        }
    }

    fn unproven(outcome: ProcessOutcome, read: Read, errno: i32) {
        assert_eq!(
            outcome,
            ProcessOutcome::Unproven(UnprovenRead {
                pid: PID,
                read,
                errno
            }),
            "{outcome:?}"
        );
    }

    /// Every read of a same-uid process failing for an unexplained reason
    /// (`EPERM` withheld, `EIO` failed, `ENOMEM` refused) keeps the target:
    /// an unread inventory proves nothing, on any platform.
    #[test]
    fn every_unexplained_read_failure_of_a_same_uid_process_keeps_the_target() {
        type Break = fn(&mut Fake, i32);
        let breaks: [(&str, Read, Break); 6] = [
            ("credentials", Read::Credentials, |f, e| {
                f.credentials = Err(e)
            }),
            ("cwd", Read::WorkingDirectory, |f, e| f.cwd = Err(e)),
            ("exe", Read::Executable, |f, e| f.executable = Err(e)),
            ("fd list", Read::DescriptorTable, |f, e| f.fds = Err(e)),
            ("fd", Read::Descriptor, |f, e| f.fd = Err(e)),
            ("maps", Read::MemoryRegions, |f, e| f.regions = vec![Err(e)]),
        ];
        for (what, read, break_it) in breaks {
            for errno in [libc::EPERM, libc::EIO, libc::ENOMEM] {
                let mut fake = Fake::quiet();
                break_it(&mut fake, errno);
                unproven(scan(&fake, &Tree::at("/tmp/tree")), read, errno);
                assert_eq!(
                    fake.next_region.get(),
                    usize::from(read == Read::MemoryRegions),
                    "{what} at errno {errno} ran the wrong reads"
                );
            }
        }
    }

    /// A confirmed exit, a foreign owner or a zombie holds nothing now,
    /// wherever the read fails; neither does a closed or unlinked descriptor,
    /// which names no tree entry.
    #[test]
    fn a_confirmed_exit_a_foreign_owner_or_a_zombie_holds_nothing() {
        let mut exited = Fake::quiet();
        exited.credentials = Err(libc::ESRCH);
        assert_eq!(
            scan(&exited, &Tree::at("/tmp/tree")),
            ProcessOutcome::Unrelated
        );
        let mut exited_mid_read = Fake::quiet();
        exited_mid_read.cwd = Err(libc::ESRCH);
        assert_eq!(
            scan(&exited_mid_read, &Tree::at("/tmp/tree")),
            ProcessOutcome::Unrelated
        );
        let mut foreign = Fake::quiet();
        foreign.credentials = Ok(Credentials {
            uid: UID + 1,
            ruid: UID + 1,
            zombie: false,
        });
        assert_eq!(
            scan(&foreign, &Tree::at("/tmp/tree")),
            ProcessOutcome::Unrelated
        );
        let mut zombie = Fake::quiet();
        zombie.credentials = Ok(Credentials {
            uid: UID,
            ruid: UID,
            zombie: true,
        });
        assert_eq!(
            scan(&zombie, &Tree::at("/tmp/tree")),
            ProcessOutcome::Unrelated
        );
        let mut closed = Fake::quiet();
        closed.fd = Ok(None);
        assert_eq!(scan(&closed, &Tree::at("/tmp/tree")), ProcessOutcome::Clear);
    }

    /// A same-uid process holds the target by either credential: effective
    /// uid (a setuid tool keeps this user's real uid) or real uid.
    #[test]
    fn a_process_holding_by_either_credential_is_this_users_reader() {
        let mut setuid = Fake::quiet();
        setuid.credentials = Ok(Credentials {
            uid: 0,
            ruid: UID,
            zombie: false,
        });
        assert_eq!(
            scan(&setuid, &Tree::at("/tmp/tree")),
            ProcessOutcome::Clear,
            "root-effective with this real uid is still read"
        );
        let mut setuid_foreign = Fake::quiet();
        setuid_foreign.credentials = Ok(Credentials {
            uid: 0,
            ruid: UID + 1,
            zombie: false,
        });
        assert_eq!(
            scan(&setuid_foreign, &Tree::at("/tmp/tree")),
            ProcessOutcome::Unrelated
        );
    }

    /// A mapped region of a tree file holds the target by path or by
    /// identity, including after the descriptor that opened it is closed.
    #[test]
    fn a_mapped_region_of_a_tree_file_holds_it_by_path_or_identity() {
        let mut by_path = Fake::quiet();
        by_path.regions = vec![Ok(Some(region(
            0x1000,
            0x1000,
            Some(vnode("/tmp/tree/artifact", 2, 7)),
        )))];
        assert_eq!(
            scan(&by_path, &Tree::at("/tmp/tree")),
            ProcessOutcome::Held(Through::Mapping)
        );
        let mut by_identity = Fake::quiet();
        by_identity.regions = vec![Ok(Some(region(
            0x1000,
            0x1000,
            Some(vnode("/private/tmp/tree/artifact", 2, 7)),
        )))];
        assert_eq!(
            scan(&by_identity, &Tree::at("/tmp/tree").with_identity(2, 7)),
            ProcessOutcome::Held(Through::Mapping)
        );
    }

    /// The walk steps past an empty region, must advance beyond every region
    /// it reads, and is unproven when it would overflow: it cannot be trusted
    /// to end otherwise.
    #[test]
    fn the_region_walk_is_bounded_and_must_advance() {
        assert_eq!(
            next_region_address(0x1000, &region(0x1000, 0x1000, None)),
            Some(0x2000)
        );
        // An empty region has no extent: the walk steps one byte past it.
        assert_eq!(
            next_region_address(0x1000, &region(0x1000, 0, None)),
            Some(0x1001)
        );
        assert_eq!(
            next_region_address(0x1000, &region(0x1800, 0, None)),
            Some(0x1801)
        );
        // A region that does not advance past the query, or overflows it,
        // ends the walk: it cannot be trusted to terminate.
        assert_eq!(
            next_region_address(0x2000, &region(0x1000, 0x1000, None)),
            None
        );
        assert_eq!(
            next_region_address(0x2000, &region(0x2000, 0, None)),
            Some(0x2001)
        );
        assert_eq!(
            next_region_address(u64::MAX, &region(u64::MAX, 1, None)),
            None
        );
        // A repeating region is a stuck walk, refused rather than trusted.
        let mut stuck = Fake::quiet();
        stuck.regions = vec![
            Ok(Some(region(0x1000, 0x1000, None))),
            Ok(Some(region(0x1000, 0x1000, None))),
        ];
        unproven(
            scan(&stuck, &Tree::at("/tmp/tree")),
            Read::MemoryRegions,
            libc::EIO,
        );
    }

    /// A caller bounding the region entries admits exactly its bound: a
    /// process with exactly `bound` regions is read to the end, the entry
    /// past the bound is refused, and the query that finds the map's end
    /// reads no entry. Every call builds its own fake: the fake's region
    /// cursor is consumed by a scan.
    #[test]
    fn the_region_bound_admits_exactly_its_entries_and_the_maps_end() {
        let regions = |count: usize| {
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
        let bound = 3_usize;
        let mut pace = move |pace: Pace| match pace {
            Pace::Region { index } if index > bound => Err("region bound"),
            _ => Ok(()),
        };
        let exactly = regions(bound);
        match scan_process(&exactly, PID, UID, &Tree::at("/tmp/tree"), &mut pace) {
            Ok(outcome) => assert_eq!(outcome, ProcessOutcome::Clear),
            Err(stop) => panic!("an exactly-bound walk is complete: {stop:?}"),
        }
        assert_eq!(
            exactly.next_region.get(),
            bound + 1,
            "the bound's entries and the map's end were read"
        );
        match scan_process(
            &regions(bound + 1),
            PID,
            UID,
            &Tree::at("/tmp/tree"),
            &mut pace,
        ) {
            Err(ScanStop::Fatal(error)) => assert_eq!(error, "region bound"),
            other => panic!("the entry past the bound is refused: {other:?}"),
        }
    }

    /// Pacing refuses to continue before any read: the scan stops and the
    /// refusal propagates, never as a verdict.
    #[test]
    fn pacing_refuses_before_any_read_stops_the_scan() {
        let fake = Fake::quiet();
        let mut pace = |pace: Pace| match pace {
            Pace::Region { index: 0 } => Ok(()),
            _ => Err("out of budget"),
        };
        match scan_process(&fake, PID, UID, &Tree::at("/tmp/tree"), &mut pace) {
            Err(ScanStop::Fatal(error)) => assert_eq!(error, "out of budget"),
            Err(ScanStop::Outcome(outcome)) => panic!("verdict {outcome:?}"),
            Ok(outcome) => panic!("verdict {outcome:?}"),
        }
    }

    /// The one exemption: a confirmed platform binary running from an
    /// OS-owned root that withholds a read with exactly `EPERM` is the OS's
    /// own daemon, and the scan proceeds. Each condition missing fails closed.
    #[test]
    fn only_a_proved_platform_daemon_may_withhold_its_descriptors_or_mappings() {
        let trusted = |fake: &Fake| {
            let mut platform = Fake::quiet();
            platform.credentials = fake.credentials.clone();
            platform.cwd = fake.cwd.clone();
            platform.fds = fake.fds.clone();
            platform.fd = fake.fd.clone();
            platform.regions = fake.regions.clone();
            platform.platform = Ok(true);
            scan(&platform, &Tree::at("/tmp/tree"))
        };
        let mut cwd = Fake::quiet();
        cwd.cwd = Err(libc::EPERM);
        assert_eq!(trusted(&cwd), ProcessOutcome::Clear);
        let mut fds = Fake::quiet();
        fds.fds = Err(libc::EPERM);
        assert_eq!(trusted(&fds), ProcessOutcome::Clear);
        let mut fd = Fake::quiet();
        fd.fd = Err(libc::EPERM);
        assert_eq!(trusted(&fd), ProcessOutcome::Clear);
        let mut maps = Fake::quiet();
        maps.regions = vec![Err(libc::EPERM)];
        assert_eq!(trusted(&maps), ProcessOutcome::Clear);

        // Each condition missing keeps the target: not `EPERM`, no OS-owned
        // executable, or the kernel does not confirm a platform binary.
        let kept = |fake: &Fake, read: Read, errno: i32| {
            unproven(scan(fake, &Tree::at("/tmp/tree")), read, errno)
        };
        let mut wrong_errno = Fake::quiet();
        wrong_errno.platform = Ok(true);
        wrong_errno.cwd = Err(libc::EIO);
        kept(&wrong_errno, Read::WorkingDirectory, libc::EIO);
        let mut user_exe = Fake::quiet();
        user_exe.platform = Ok(true);
        user_exe.executable = Ok(Some(PathBuf::from("/Users/dev/sandbox/app")));
        user_exe.cwd = Err(libc::EPERM);
        kept(&user_exe, Read::WorkingDirectory, libc::EPERM);
        let mut no_signature = Fake::quiet();
        no_signature.platform = Err(libc::ESRCH);
        no_signature.cwd = Err(libc::EPERM);
        kept(&no_signature, Read::WorkingDirectory, libc::EPERM);
        let mut not_platform = Fake::quiet();
        not_platform.cwd = Err(libc::EPERM);
        kept(&not_platform, Read::WorkingDirectory, libc::EPERM);
    }

    /// A withheld executable identity still names the path as a reference,
    /// and the scan keeps reading that process's descriptors and mappings:
    /// the path found the file even if the identity is unknown.
    #[test]
    fn a_withheld_executable_identity_still_names_the_path_and_keeps_reading() {
        let mut withheld = Fake::quiet();
        withheld.exe_identity = Err(libc::EPERM);
        withheld.executable = Ok(Some(PathBuf::from("/tmp/tree/app")));
        let tree = Tree::at("/tmp/tree").with_exe_identity();
        // The path alone is inside the target: the executable holds it, and
        // no identity was needed to prove it.
        assert_eq!(
            scan(&withheld, &tree),
            ProcessOutcome::Held(Through::Executable)
        );
        let mut outside = Fake::quiet();
        outside.exe_identity = Err(libc::EPERM);
        outside.executable = Ok(Some(PathBuf::from("/Users/dev/sandbox/app")));
        let tree = Tree::at("/tmp/tree").with_exe_identity();
        assert_eq!(scan(&outside, &tree), ProcessOutcome::Clear);
        assert!(
            tree.observed
                .borrow()
                .iter()
                .any(|observed| observed.contains("/Users/dev/sandbox/app")),
            "the withheld identity still named the path: {:?}",
            tree.observed
        );
    }
}
