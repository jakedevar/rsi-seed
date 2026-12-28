//! #9782: a fenced session replaces what an earlier grant named, and the next
//! fenced command is started. Every file, socket and key here is made by the
//! test that uses it.

use super::grant_tests::{grant, sh, system};
use super::tests::{connect_flags, socket_grant};
use super::*;
use crate::host::{HostFsFacts, SandboxFsFacts, launch_inputs};
use rsi_common::worker_fs_isolation::{HostAnchors, SOURCE_DAEMON_SOCKET, SocketGrant};
use std::process::Command;

struct Scratch {
    _dir: tempfile::TempDir,
    root: PathBuf,
    sandbox: PathBuf,
    temporary: PathBuf,
}

/// A short path, so that a socket below it fits `sun_path`.
fn scratch() -> Scratch {
    let dir = tempfile::Builder::new()
        .prefix("rsi-rg")
        .tempdir_in("/tmp")
        .or_else(|_| tempfile::tempdir())
        .unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let sandbox = root.join("home/.rsi-seed/sandboxes/s");
    let temporary = sandbox.join(rsi_common::identity::SESSION_TEMP_DIR_NAME);
    std::fs::create_dir_all(&temporary).unwrap();
    Scratch {
        _dir: dir,
        root,
        sandbox,
        temporary,
    }
}

impl Scratch {
    /// The policy a launch of this sandbox gets, from the paths as they are now.
    fn launch_policy(&self) -> SessionFsPolicy {
        let home = self.root.join("home");
        let data_dir = home.join(".rsi-seed");
        let anchors = HostAnchors {
            sandbox_base: data_dir.join("sandboxes"),
            home,
            data_dir,
            xdg_runtime_dir: None,
            build_volume: None,
            target_pool_root: None,
            claude_config_dir: None,
            codex_home: None,
            daemon_state_dir: None,
        };
        let inputs = launch_inputs(
            &HostFsFacts::default(),
            &SandboxFsFacts {
                working_dir: self.sandbox.clone(),
                tmpdir: Some(self.temporary.clone()),
                ..SandboxFsFacts::default()
            },
            &|_| None,
            &[],
        );
        SessionFsPolicy::for_launch(&inputs, &anchors)
    }
}

/// Property A: the session temp dir lies inside the writable sandbox. A
/// session that replaces it with a link gains nothing behind the link: not
/// under a policy made before the swap, and a policy made after it refuses
/// the launch.
#[test]
fn a_temp_dir_replaced_by_a_link_never_grants_what_the_link_names() {
    if kernel_abi().unwrap_or(0) < MIN_ABI {
        return;
    }
    let scratch = scratch();
    let outside = scratch.root.join("outside");
    std::fs::create_dir(&outside).unwrap();
    std::fs::write(outside.join("file"), "outside\n").unwrap();
    let before = scratch.launch_policy();
    assert_eq!(before.required_refusal(), None);

    let first = LandlockFence::from_policy(&before).unwrap();
    let swapped = sh(
        &first,
        r#"echo kept > "$1/kept" && rmdir "$2" && ln -s "$3" "$2""#,
        &[&scratch.sandbox, &scratch.temporary, &outside],
    );
    assert!(swapped.success(), "{swapped}");
    assert_eq!(std::fs::read_link(&scratch.temporary).unwrap(), outside);

    // The same policy again: the tools of an in-process loop build a ruleset
    // from one stored policy for every command.
    let second = LandlockFence::from_policy(&before).unwrap();
    let held = sh(
        &second,
        r#"cat "$1/kept" >/dev/null || exit 2
if cat "$2/file" 2>/dev/null; then exit 3; fi
if (echo x > "$2/new") 2>/dev/null; then exit 4; fi
exit 0"#,
        &[&scratch.sandbox, &scratch.temporary],
    );
    assert!(held.success(), "{held}");
    assert!(!outside.join("new").exists());

    // A new launch or job gathers its paths again.
    let after = scratch.launch_policy();
    assert_eq!(
        after
            .required_refusal()
            .map(|refused| refused.source.as_str()),
        Some("tmpdir")
    );
    assert!(!after.allows(&outside, FsAccess::Ro));
}

/// Property B: a socket grant covers one socket. Replaced by a directory, it
/// is refused, never widened to the sockets below that directory.
#[test]
fn a_socket_grant_replaced_by_a_directory_is_refused() {
    if !rsi_common::worker_fs_isolation::unix_connect_fenced(kernel_abi()) {
        return;
    }
    let scratch = scratch();
    let shared = scratch.root.join("w");
    std::fs::create_dir(&shared).unwrap();
    let granted = shared.join("k");
    let listener = std::os::unix::net::UnixListener::bind(&granted).unwrap();
    let mut grants = system();
    grants.push(grant(&shared, FsAccess::Rw));
    let policy = SessionFsPolicy {
        grants,
        unix_sockets: vec![SocketGrant {
            source: SOURCE_DAEMON_SOCKET.into(),
            ..socket_grant(&granted)
        }],
        ..SessionFsPolicy::default()
    };
    let first = LandlockFence::from_policy(&policy).unwrap();
    let swapped = sh(&first, r#"mv "$1" "$1.old" && mkdir "$1""#, &[&granted]);
    assert!(swapped.success(), "{swapped}");
    drop(listener);
    let other = granted.join("other");
    let _other = std::os::unix::net::UnixListener::bind(&other).unwrap();

    match LandlockFence::from_policy(&policy) {
        Err(FenceError::Construction(detail)) => {
            assert!(detail.contains("is not a socket"), "{detail}");
        }
        Err(error) => panic!("{error}"),
        Ok(second) => {
            let flags = connect_flags(&second, &other, &other, &shared.join("own"));
            panic!(
                "the replaced grant was accepted; the ungranted socket below it {} ({flags})",
                if flags & 1 == 1 {
                    "was reached"
                } else {
                    "was not reached"
                }
            );
        }
    }
}

const KEY_BASE: i32 = 0x6000;
const KEY_FOUND: i32 = 1;
const KEY_READ: i32 = 2;
const KEY_ADDED: i32 = 4;
const KEY_LIST_OPENED: i32 = 8;

/// What a fenced child of this thread can do with one made-up key in a new
/// session keyring of this thread. `None`: this kernel has no keyrings.
fn fenced_key_flags(fence: &LandlockFence) -> Option<i32> {
    use nix::libc;
    use std::ffi::CString;

    const SECRET: &[u8] = b"made-up";
    let name = CString::new(format!("rsi-9782-{}", uuid::Uuid::new_v4())).unwrap();
    // SAFETY: a new anonymous session keyring for this thread alone, then one
    // key in it; all pointers name live, sized buffers.
    let key = unsafe {
        if libc::syscall(
            libc::SYS_keyctl,
            libc::KEYCTL_JOIN_SESSION_KEYRING,
            std::ptr::null::<libc::c_char>(),
        ) < 0
        {
            return None;
        }
        libc::syscall(
            libc::SYS_add_key,
            c"user".as_ptr(),
            name.as_ptr(),
            SECRET.as_ptr(),
            SECRET.len(),
            libc::KEY_SPEC_SESSION_KEYRING,
        )
    };
    assert!(key > 0, "{}", std::io::Error::last_os_error());
    let mut command = Command::new("/bin/true");
    fence.confine_std_then(&mut command, move || {
        // SAFETY: raw system calls on live, sized buffers; no allocation.
        unsafe {
            let mut flags = 0;
            let found = libc::syscall(
                libc::SYS_request_key,
                c"user".as_ptr(),
                name.as_ptr(),
                std::ptr::null::<libc::c_char>(),
                0,
            );
            if found == key {
                flags |= KEY_FOUND;
            }
            let mut held = [0_u8; SECRET.len()];
            let read = libc::syscall(
                libc::SYS_keyctl,
                libc::KEYCTL_READ,
                key,
                held.as_mut_ptr(),
                held.len(),
            );
            if usize::try_from(read) == Ok(SECRET.len()) && held == SECRET {
                flags |= KEY_READ;
            }
            // The same name and value: it changes nothing where it is allowed.
            if libc::syscall(
                libc::SYS_add_key,
                c"user".as_ptr(),
                name.as_ptr(),
                SECRET.as_ptr(),
                SECRET.len(),
                libc::KEY_SPEC_SESSION_KEYRING,
            ) > 0
            {
                flags |= KEY_ADDED;
            }
            // Only whether it opens; nothing is read from it.
            let list = libc::open(c"/proc/keys".as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC);
            if list >= 0 {
                flags |= KEY_LIST_OPENED;
                libc::close(list);
            }
            Err(std::io::Error::from_raw_os_error(KEY_BASE | flags))
        }
    });
    let ended = command.status().unwrap_err().raw_os_error().unwrap();
    // SAFETY: revokes the one key made above, by its id.
    let revoked = unsafe { libc::syscall(libc::SYS_keyctl, libc::KEYCTL_REVOKE, key) };
    assert_eq!(revoked, 0, "{}", std::io::Error::last_os_error());
    Some(ended - KEY_BASE)
}

/// Property C: a fenced process uses no kernel key of its owner and cannot
/// list them. It does not hold: Landlock has no right for the key calls, and
/// the policy grants `/proc`. Run it with `--ignored`.
#[test]
#[ignore = "#9782: known red until the session fence refuses the key calls and hides /proc/keys"]
fn a_fenced_process_cannot_use_the_kernel_keyring() {
    if kernel_abi().unwrap_or(0) < MIN_ABI {
        return;
    }
    let scratch = scratch();
    let fence = LandlockFence::from_policy(&scratch.launch_policy()).unwrap();
    // A thread of its own: the new session keyring ends with it.
    let flags = std::thread::spawn(move || fenced_key_flags(&fence))
        .join()
        .unwrap();
    let Some(flags) = flags else {
        eprintln!("this kernel has no keyrings: skipping");
        return;
    };
    assert_eq!(
        flags,
        0,
        "found={} read={} added={} /proc/keys opened={}",
        flags & KEY_FOUND != 0,
        flags & KEY_READ != 0,
        flags & KEY_ADDED != 0,
        flags & KEY_LIST_OPENED != 0
    );
}
