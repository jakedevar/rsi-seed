//! hub #5502: exactly one sccache server owns the shared agent cache directory.
//!
//! sccache's disk cache keeps a private LRU index that assumes it alone
//! maintains its directory, and a starting server deletes the temporary files of
//! pending writes. Two servers over `~/.rsi-seed/agent-sccache` therefore lose the
//! cap (writes of one never enter the other's accounting) and can unlink each
//! other's writes. A server also reads its cache size only when it starts.
//!
//! The contract, shared by the daemon and `seed-build-rustc`:
//!
//! - One fixed socket, `<cache dir>/server.sock`. The wrapper points the sccache
//!   client at it whatever socket in the cache directory a launch stamped (the
//!   #5454 cap-keyed ones included); a caller's own socket elsewhere is kept.
//! - The daemon publishes the live cap in `<slot root>/sccache-cache-size`; the
//!   wrapper gives it to the client as `SCCACHE_CACHE_SIZE`, so whichever client
//!   starts the server starts it with the current cap, even one whose session was
//!   launched under an older cap.
//! - Each wrapped sccache compile holds a shared lock on `sccache.owner` for the
//!   life of its client. A cap change takes `sccache.gate` exclusively (new
//!   compiles then bypass the cache and run rustc directly, so no build stalls),
//!   waits for `sccache.owner` exclusively (every active cached compile has
//!   ended), stops the server, waits for its process to exit, and releases both.
//!   The next cached compile starts the one new server, which trims the shared
//!   directory to the new cap when it initializes.
//!
//! The locks are `flock`s on files in the build-slot root, which every wrapped
//! compile can already write (its compiler slots live there).

use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The one cache server's socket inside the cache directory (#2745).
pub const SOCKET_NAME: &str = "server.sock";
/// The daemon-published cap (`<N>G`) inside the build-slot root.
pub const CAP_FILE: &str = "sccache-cache-size";
/// The cap the last completed transition handed the cache over to.
const APPLIED_FILE: &str = "sccache-cache-size.applied";
/// Held exclusively by a cap transition; new cached compiles bypass while held.
const GATE_FILE: &str = "sccache.gate";
/// Held shared by each active cached compile, exclusively by a transition.
const OWNER_FILE: &str = "sccache.owner";
/// How often a waiting lock is retried.
const LOCK_POLL: Duration = Duration::from_millis(25);

/// The socket of the one server that owns `cache_dir`.
#[must_use]
pub fn socket_path(cache_dir: &Path) -> PathBuf {
    cache_dir.join(SOCKET_NAME)
}

/// Publish `gib` as the cap the next server starts with. Returns whether the
/// published value changed (an absent or unreadable file counts as changed).
pub fn publish_cap(slot_root: &Path, gib: u32) -> io::Result<bool> {
    let value = format!("{gib}G");
    if published_cap(slot_root).as_deref() == Some(value.as_str()) {
        return Ok(false);
    }
    write_atomically(slot_root, CAP_FILE, &value)?;
    Ok(true)
}

fn write_atomically(slot_root: &Path, name: &str, value: &str) -> io::Result<()> {
    std::fs::create_dir_all(slot_root)?;
    let mut staged = tempfile::NamedTempFile::new_in(slot_root)?;
    io::Write::write_all(&mut staged, format!("{value}\n").as_bytes())?;
    staged
        .persist(slot_root.join(name))
        .map_err(|error| error.error)?;
    Ok(())
}

fn read_cap(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let value = text.trim();
    let digits = value.strip_suffix('G')?;
    (!digits.is_empty() && digits.len() <= 4 && digits.bytes().all(|b| b.is_ascii_digit()))
        .then(|| value.to_string())
}

/// Whether the published cap still needs a handover: no transition has
/// stopped the servers since it was published (a drain that timed out, a
/// failed stop, a daemon that exited first). The daemon retries at start.
#[must_use]
pub fn transfer_pending(slot_root: &Path, cache_dirs: &[PathBuf]) -> bool {
    published_cap(slot_root).is_some_and(|cap| {
        let applied = std::fs::read_to_string(slot_root.join(APPLIED_FILE)).unwrap_or_default();
        applied.trim_end() != applied_cap(cap, slot_root, cache_dirs)
    })
}

fn applied_cap(mut cap: String, slot_root: &Path, cache_dirs: &[PathBuf]) -> String {
    for dir in cache_dirs
        .iter()
        .filter(|dir| dir.parent() != slot_root.parent())
    {
        cap.push('\n');
        cap.push_str(&dir.to_string_lossy());
    }
    cap
}

/// The published cap as `SCCACHE_CACHE_SIZE` text (`<N>G`), when the file
/// holds a well-formed value.
#[must_use]
pub fn published_cap(slot_root: &Path) -> Option<String> {
    read_cap(&slot_root.join(CAP_FILE))
}

/// The variables the wrapper sets on a cached compile's sccache client: the
/// fixed socket of `sccache_dir` and the published cap. Only a socket the
/// daemon's layout stamped (one inside the cache directory, such as a #5454
/// `server-<N>g.sock`) is replaced; a caller's own socket elsewhere is its own
/// server and stays. A cap the daemon has not published leaves the stamped one.
#[must_use]
pub fn client_overrides(
    slot_root: &Path,
    sccache_dir: Option<&Path>,
    stamped_socket: Option<&Path>,
) -> Vec<(&'static str, std::ffi::OsString)> {
    let mut values = Vec::new();
    if let (Some(dir), Some(stamped)) = (sccache_dir, stamped_socket)
        && stamped.parent() == Some(dir)
    {
        values.push(("SCCACHE_SERVER_UDS", socket_path(dir).into_os_string()));
    }
    if let Some(cap) = published_cap(slot_root) {
        values.push(("SCCACHE_CACHE_SIZE", cap.into()));
    }
    values
}

fn open_lock(slot_root: &Path, name: &str) -> io::Result<File> {
    let path = slot_root.join(name);
    match File::open(&path) {
        Ok(file) => Ok(file),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            std::fs::create_dir_all(slot_root)?;
            OpenOptions::new().create(true).append(true).open(path)
        }
        Err(error) => Err(error),
    }
}

/// A cached compile's share of the cache: the server it talks to is not
/// stopped while this is held.
#[derive(Debug)]
pub struct ClientLease {
    _owner: File,
}

/// Whether one compile may use the cache now.
#[derive(Debug)]
pub enum ClientAdmission {
    /// Use sccache; hold the lease until the client process has exited.
    Cached(ClientLease),
    /// A cap transition is in progress: compile without the cache.
    Bypass,
}

/// Admit one compile without ever waiting on a transition.
pub fn admit_client(slot_root: &Path) -> io::Result<ClientAdmission> {
    let gate = open_lock(slot_root, GATE_FILE)?;
    match gate.try_lock_shared() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Ok(ClientAdmission::Bypass),
        Err(TryLockError::Error(error)) => return Err(error),
    }
    let owner = open_lock(slot_root, OWNER_FILE)?;
    match owner.try_lock_shared() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Ok(ClientAdmission::Bypass),
        Err(TryLockError::Error(error)) => return Err(error),
    }
    // The gate is only the turnstile: dropping it here lets a transition close
    // it, while this compile's owner share keeps the server alive.
    drop(gate);
    Ok(ClientAdmission::Cached(ClientLease { _owner: owner }))
}

/// Sole ownership of the cache directory during a transition. Field order is
/// drop order: the owner lock is released before the gate opens.
#[derive(Debug)]
pub struct CacheExclusiveLease {
    _owner: File,
    _gate: File,
}

fn lock_exclusive_until(file: &File, deadline: Instant) -> io::Result<bool> {
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(true),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(LOCK_POLL);
            }
            Err(TryLockError::WouldBlock) => return Ok(false),
            Err(TryLockError::Error(error)) => return Err(error),
        }
    }
}

fn begin_transition(slot_root: &Path, drain: Duration) -> io::Result<Option<CacheExclusiveLease>> {
    let deadline = Instant::now() + drain;
    let gate = open_lock(slot_root, GATE_FILE)?;
    if !lock_exclusive_until(&gate, deadline)? {
        return Ok(None);
    }
    let owner = open_lock(slot_root, OWNER_FILE)?;
    if !lock_exclusive_until(&owner, deadline)? {
        return Ok(None);
    }
    Ok(Some(CacheExclusiveLease {
        _owner: owner,
        _gate: gate,
    }))
}

#[cfg(target_os = "linux")]
pub fn try_reclaim_lease(
    slot_root: std::os::fd::BorrowedFd<'_>,
) -> io::Result<Option<CacheExclusiveLease>> {
    use nix::fcntl::{OFlag, openat};
    use nix::sys::stat::Mode;

    let lock_file = |name| -> io::Result<File> {
        let fd = openat(
            slot_root,
            name,
            OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK,
            Mode::empty(),
        )?;
        let file = File::from(fd);
        if !file.metadata()?.is_file() {
            return Err(io::Error::other("sccache lock is not a regular file"));
        }
        Ok(file)
    };
    let gate = lock_file(GATE_FILE)?;
    if !lock_exclusive_until(&gate, Instant::now())? {
        return Ok(None);
    }
    let owner = lock_file(OWNER_FILE)?;
    if !lock_exclusive_until(&owner, Instant::now())? {
        return Ok(None);
    }
    Ok(Some(CacheExclusiveLease {
        _owner: owner,
        _gate: gate,
    }))
}

/// How a transition stops one server. The daemon's implementation runs
/// `sccache --stop-server` and waits for the server process; tests inject one.
pub trait ServerControl {
    /// Whether a server is accepting on `socket`.
    fn listening(&mut self, socket: &Path) -> bool;
    /// Stop the server on `socket` and return once its process has exited.
    fn stop(&mut self, socket: &Path) -> io::Result<()>;
}

/// The result of one cap transition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransitionOutcome {
    /// Every server on the directory was stopped (possibly none was running).
    Stopped { servers: usize },
    /// Active cached compiles did not end within the drain window; nothing
    /// was stopped and the locks were released.
    DrainTimedOut,
}

/// The sockets of servers that may own `cache_dir`: the fixed socket and the
/// cap-keyed sockets #5454 briefly used (`server-<N>g.sock`).
fn server_sockets(cache_dir: &Path) -> Vec<PathBuf> {
    let mut sockets = vec![socket_path(cache_dir)];
    if let Ok(entries) = std::fs::read_dir(cache_dir) {
        let mut legacy: Vec<PathBuf> = entries
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                entry.file_name().to_str().is_some_and(|name| {
                    name.strip_prefix("server-")
                        .and_then(|rest| rest.strip_suffix("g.sock"))
                        .is_some_and(|digits| {
                            !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
                        })
                })
            })
            .map(|entry| entry.path())
            .collect();
        legacy.sort();
        sockets.extend(legacy);
    }
    sockets
}

/// Hand the cache directory to a server with the published cap: wait (at most
/// `drain`) until no cached compile is active, then stop every server on the
/// directory while new compiles bypass the cache. The caller publishes the cap
/// first ([`publish_cap`]).
pub fn transfer_ownership(
    slot_root: &Path,
    cache_dirs: &[PathBuf],
    drain: Duration,
    control: &mut dyn ServerControl,
) -> io::Result<TransitionOutcome> {
    let Some(_locks) = begin_transition(slot_root, drain)? else {
        return Ok(TransitionOutcome::DrainTimedOut);
    };
    // Read under the locks: a later publish starts its own transition.
    let cap = published_cap(slot_root);
    let mut servers = 0;
    for socket in cache_dirs.iter().flat_map(|dir| server_sockets(dir)) {
        if control.listening(&socket) {
            control.stop(&socket)?;
            servers += 1;
        }
    }
    if let Some(cap) = cap {
        write_atomically(
            slot_root,
            APPLIED_FILE,
            &applied_cap(cap, slot_root, cache_dirs),
        )?;
    }
    Ok(TransitionOutcome::Stopped { servers })
}

/// Whether a server accepts on `socket` (a stale socket file does not).
/// sccache serves Unix sockets only on Unix; elsewhere there is none to find.
#[must_use]
pub fn socket_accepts(socket: &Path) -> bool {
    #[cfg(unix)]
    {
        std::os::unix::net::UnixStream::connect(socket).is_ok()
    }
    #[cfg(not(unix))]
    {
        let _ = socket;
        false
    }
}

/// The pid of the process accepting on `socket` (Linux `SO_PEERCRED`).
#[cfg(target_os = "linux")]
#[must_use]
pub fn server_pid(socket: &Path) -> Option<i32> {
    use std::os::fd::AsRawFd;
    let stream = std::os::unix::net::UnixStream::connect(socket).ok()?;
    let mut credentials = nix::libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut length = std::mem::size_of::<nix::libc::ucred>() as nix::libc::socklen_t;
    // SAFETY: `credentials` and `length` describe a valid, writable `ucred`
    // buffer for the duration of the call on a live socket descriptor.
    let result = unsafe {
        nix::libc::getsockopt(
            stream.as_raw_fd(),
            nix::libc::SOL_SOCKET,
            nix::libc::SO_PEERCRED,
            (&raw mut credentials).cast(),
            &raw mut length,
        )
    };
    (result == 0 && credentials.pid > 0).then_some(credentials.pid)
}

/// Whether `pid` has exited (gone, or a zombie nobody reaped yet).
#[cfg(target_os = "linux")]
#[must_use]
pub fn process_exited(pid: i32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        // The state follows the parenthesised command name.
        Ok(stat) => stat
            .rsplit_once(')')
            .is_some_and(|(_, rest)| rest.trim_start().starts_with(['Z', 'X'])),
        Err(_) => true,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    /// A fake server per socket: `stop` drops its listener (the process exit)
    /// and records how many cached compiles were still running at that moment.
    struct FakeServers {
        listeners: Arc<Mutex<Vec<(PathBuf, UnixListener)>>>,
        stopped: Arc<Mutex<Vec<PathBuf>>>,
        active: Arc<AtomicUsize>,
        active_at_stop: Arc<Mutex<Vec<usize>>>,
    }

    impl ServerControl for FakeServers {
        fn listening(&mut self, socket: &Path) -> bool {
            socket_accepts(socket)
        }

        fn stop(&mut self, socket: &Path) -> io::Result<()> {
            self.active_at_stop
                .lock()
                .unwrap()
                .push(self.active.load(Ordering::SeqCst));
            self.listeners
                .lock()
                .unwrap()
                .retain(|(path, _)| path != socket);
            self.stopped.lock().unwrap().push(socket.to_path_buf());
            Ok(())
        }
    }

    /// One running cached compile. It is counted finished before its lease is
    /// released, so a stop that did not wait for the lease sees it running.
    struct Compile {
        _lease: ClientLease,
        active: Arc<AtomicUsize>,
    }

    impl Drop for Compile {
        fn drop(&mut self) {
            self.active.fetch_sub(1, Ordering::SeqCst);
        }
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        slot_root: PathBuf,
        cache_dir: PathBuf,
        listeners: Arc<Mutex<Vec<(PathBuf, UnixListener)>>>,
        stopped: Arc<Mutex<Vec<PathBuf>>>,
        active: Arc<AtomicUsize>,
        active_at_stop: Arc<Mutex<Vec<usize>>>,
    }

    impl Fixture {
        fn new() -> Self {
            // Short path: a Unix socket path is limited to ~100 bytes.
            let dir = tempfile::Builder::new()
                .prefix("sco")
                .tempdir_in("/tmp")
                .unwrap();
            let slot_root = dir.path().join("slots");
            let cache_dir = dir.path().join("cache");
            std::fs::create_dir_all(&slot_root).unwrap();
            std::fs::create_dir_all(&cache_dir).unwrap();
            Self {
                _dir: dir,
                slot_root,
                cache_dir,
                listeners: Arc::default(),
                stopped: Arc::default(),
                active: Arc::default(),
                active_at_stop: Arc::default(),
            }
        }

        fn start_server(&self, socket: &Path) {
            let listener = UnixListener::bind(socket).unwrap();
            self.listeners
                .lock()
                .unwrap()
                .push((socket.to_path_buf(), listener));
        }

        fn control(&self) -> FakeServers {
            FakeServers {
                listeners: Arc::clone(&self.listeners),
                stopped: Arc::clone(&self.stopped),
                active: Arc::clone(&self.active),
                active_at_stop: Arc::clone(&self.active_at_stop),
            }
        }

        /// Start one compile, which must be admitted to the cache.
        fn cached_compile(&self) -> Compile {
            match admit_client(&self.slot_root).unwrap() {
                ClientAdmission::Cached(lease) => {
                    self.active.fetch_add(1, Ordering::SeqCst);
                    Compile {
                        _lease: lease,
                        active: Arc::clone(&self.active),
                    }
                }
                ClientAdmission::Bypass => panic!("expected a cached admission"),
            }
        }
    }

    #[test]
    fn publish_cap_reports_a_change_once_and_the_wrapper_reads_it() {
        let fixture = Fixture::new();
        assert!(publish_cap(&fixture.slot_root, 50).unwrap());
        assert!(!publish_cap(&fixture.slot_root, 50).unwrap());
        assert!(publish_cap(&fixture.slot_root, 25).unwrap());
        assert_eq!(published_cap(&fixture.slot_root).as_deref(), Some("25G"));
        std::fs::write(fixture.slot_root.join(CAP_FILE), "lots\n").unwrap();
        assert_eq!(published_cap(&fixture.slot_root), None);
    }

    /// Clients launched under the old cap (stamped `50G` and the #5454
    /// cap-keyed socket) and the new one both reach the one fixed socket with
    /// the published cap, so whichever starts the server starts it right.
    #[test]
    fn old_and_new_stamped_clients_share_one_socket_and_the_published_cap() {
        let fixture = Fixture::new();
        publish_cap(&fixture.slot_root, 25).unwrap();
        let one_server = vec![
            (
                "SCCACHE_SERVER_UDS",
                fixture.cache_dir.join("server.sock").into_os_string(),
            ),
            ("SCCACHE_CACHE_SIZE", "25G".into()),
        ];
        for stamped in ["server-50g.sock", "server-25g.sock", "server.sock"] {
            let stamped = fixture.cache_dir.join(stamped);
            let overrides =
                client_overrides(&fixture.slot_root, Some(&fixture.cache_dir), Some(&stamped));
            assert_eq!(overrides, one_server, "{}", stamped.display());
        }
        // A caller's own server outside the shared directory keeps its socket
        // (its directory may not even exist under the shared one).
        let private = fixture.slot_root.join("private.sock");
        assert_eq!(
            client_overrides(&fixture.slot_root, Some(&fixture.cache_dir), Some(&private)),
            vec![("SCCACHE_CACHE_SIZE", "25G".into())]
        );
    }

    /// The overlapping-client lifecycle: two cached compiles (an old-cap and a
    /// new-cap client) are running when the cap changes. The servers are
    /// stopped only after both end; a compile that starts meanwhile bypasses
    /// the cache; after the transition a compile is cached again (it starts
    /// the one new server). The stale #5454 cap-keyed server is stopped too,
    /// and a socket file with no server behind it is left alone.
    #[test]
    fn a_cap_transition_waits_for_overlapping_clients_and_stops_every_server() {
        let fixture = Fixture::new();
        let fixed = socket_path(&fixture.cache_dir);
        let legacy = fixture.cache_dir.join("server-50g.sock");
        let stale = fixture.cache_dir.join("server-30g.sock");
        let placed_dir = fixture.cache_dir.with_file_name("volume").join("cache");
        std::fs::create_dir_all(&placed_dir).unwrap();
        let placed = socket_path(&placed_dir);
        let cache_dirs = vec![fixture.cache_dir.clone(), placed_dir];
        fixture.start_server(&fixed);
        fixture.start_server(&legacy);
        fixture.start_server(&placed);
        drop(UnixListener::bind(&stale).unwrap());

        let old_client = fixture.cached_compile();
        let new_client = fixture.cached_compile();
        publish_cap(&fixture.slot_root, 25).unwrap();
        assert!(transfer_pending(&fixture.slot_root, &cache_dirs));

        let finished = Arc::new(AtomicBool::new(false));
        let transition = {
            let slot_root = fixture.slot_root.clone();
            let cache_dirs = cache_dirs.clone();
            let mut control = fixture.control();
            let finished = Arc::clone(&finished);
            std::thread::spawn(move || {
                let outcome = transfer_ownership(
                    &slot_root,
                    &cache_dirs,
                    Duration::from_secs(30),
                    &mut control,
                )
                .unwrap();
                finished.store(true, Ordering::SeqCst);
                outcome
            })
        };

        // Once the transition holds the gate, a compile starting now bypasses.
        let deadline = Instant::now() + Duration::from_secs(10);
        while let ClientAdmission::Cached(_) = admit_client(&fixture.slot_root).unwrap() {
            assert!(Instant::now() < deadline, "the gate never closed");
            std::thread::sleep(LOCK_POLL);
        }
        drop(old_client);
        std::thread::sleep(Duration::from_millis(200));
        assert!(!finished.load(Ordering::SeqCst));
        assert_eq!(fixture.listeners.lock().unwrap().len(), 3);
        drop(new_client);

        assert_eq!(
            transition.join().unwrap(),
            TransitionOutcome::Stopped { servers: 3 }
        );
        assert!(!transfer_pending(&fixture.slot_root, &cache_dirs));
        assert!(transfer_pending(&fixture.slot_root, &cache_dirs[..1]));
        assert!(!transfer_pending(&fixture.slot_root, &cache_dirs[1..]));
        assert_eq!(
            *fixture.stopped.lock().unwrap(),
            vec![fixed, legacy, placed]
        );
        assert_eq!(*fixture.active_at_stop.lock().unwrap(), vec![0, 0, 0]);
        assert!(fixture.listeners.lock().unwrap().is_empty());
        // Ownership is free again: the next compile uses the cache.
        let _next = fixture.cached_compile();
    }

    /// A compile that never ends cannot wedge the cache: the transition gives
    /// up at its drain deadline, stops nothing and releases the locks.
    #[test]
    fn a_transition_that_cannot_drain_stops_nothing_and_releases_the_cache() {
        let fixture = Fixture::new();
        fixture.start_server(&socket_path(&fixture.cache_dir));
        publish_cap(&fixture.slot_root, 25).unwrap();
        let _stuck = fixture.cached_compile();
        let outcome = transfer_ownership(
            &fixture.slot_root,
            std::slice::from_ref(&fixture.cache_dir),
            Duration::from_millis(100),
            &mut fixture.control(),
        )
        .unwrap();
        assert_eq!(outcome, TransitionOutcome::DrainTimedOut);
        // The cap stays pending, so the next daemon start retries it.
        assert!(transfer_pending(
            &fixture.slot_root,
            std::slice::from_ref(&fixture.cache_dir)
        ));
        assert!(fixture.stopped.lock().unwrap().is_empty());
        let _next = fixture.cached_compile();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn server_pid_names_the_accepting_process() {
        let fixture = Fixture::new();
        let socket = socket_path(&fixture.cache_dir);
        fixture.start_server(&socket);
        let own = i32::try_from(std::process::id()).unwrap();
        assert_eq!(server_pid(&socket), Some(own));
        assert!(!process_exited(own));
    }
}
