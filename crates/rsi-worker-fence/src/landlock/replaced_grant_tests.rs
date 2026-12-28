//! #9782: a fenced session replaces what an earlier grant named, and the next
//! fenced command is started; and what the kernel's key calls answer in the
//! fence. Every file, socket and key here is made by the test that uses it.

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

/// Run `calls` in a fenced child between `fork` and `exec` and return the
/// errno each one ended with (0: it worked). `calls` may only make raw system
/// calls.
fn errnos_in_child<const N: usize>(
    confine: impl FnOnce(&mut Command, Box<dyn FnMut() -> std::io::Result<()> + Send + Sync>),
    calls: impl Fn() -> [i32; N] + Send + Sync + 'static,
) -> Option<[i32; N]> {
    use std::os::fd::AsRawFd;
    let (mut read, write) = std::io::pipe().unwrap();
    let mut command = Command::new("/bin/true");
    let fd = write.as_raw_fd();
    confine(
        &mut command,
        Box::new(move || {
            let ended = calls();
            // SAFETY: writes a live array to a descriptor the parent holds
            // open until the child is gone.
            let wrote = unsafe {
                nix::libc::write(fd, ended.as_ptr().cast(), std::mem::size_of_val(&ended))
            };
            if wrote < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        }),
    );
    let status = command.status().unwrap();
    drop((write, command));
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut read, &mut bytes).unwrap();
    if bytes.len() != N * 4 {
        eprintln!("the child ended {status} before it answered");
        return None;
    }
    let mut ended = [0; N];
    for (slot, bytes) in ended.iter_mut().zip(bytes.chunks_exact(4)) {
        *slot = i32::from_ne_bytes(bytes.try_into().unwrap());
    }
    Some(ended)
}

fn errno_of(result: nix::libc::c_long) -> i32 {
    if result < 0 {
        // SAFETY: reads this thread's errno.
        unsafe { *nix::libc::__errno_location() }
    } else {
        0
    }
}

/// What `request_key`, `keyctl(READ)` and `add_key` end with in a fenced
/// child, for one made-up key in a new session keyring of this thread.
/// `None`: this kernel has no keyrings.
fn fenced_key_calls(fence: &LandlockFence) -> Option<[i32; 3]> {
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
    let ended = errnos_in_child(
        |command, calls| fence.confine_std_then(command, calls),
        // SAFETY: raw system calls on live, sized buffers.
        move || unsafe {
            let mut held = [0_u8; SECRET.len()];
            [
                errno_of(libc::syscall(
                    libc::SYS_request_key,
                    c"user".as_ptr(),
                    name.as_ptr(),
                    std::ptr::null::<libc::c_char>(),
                    0,
                )),
                errno_of(libc::syscall(
                    libc::SYS_keyctl,
                    libc::KEYCTL_READ,
                    key,
                    held.as_mut_ptr(),
                    held.len(),
                )),
                // The same name and value: it changes nothing where it is allowed.
                errno_of(libc::syscall(
                    libc::SYS_add_key,
                    c"user".as_ptr(),
                    name.as_ptr(),
                    SECRET.as_ptr(),
                    SECRET.len(),
                    libc::KEY_SPEC_SESSION_KEYRING,
                )),
            ]
        },
    );
    // SAFETY: revokes the one key made above, by its id.
    let revoked = unsafe { libc::syscall(libc::SYS_keyctl, libc::KEYCTL_REVOKE, key) };
    assert_eq!(revoked, 0, "{}", std::io::Error::last_os_error());
    Some(ended.unwrap())
}

/// Property C: a fenced process uses no kernel key of its owner.
#[test]
fn a_fenced_process_cannot_use_the_kernel_keyring() {
    if kernel_abi().unwrap_or(0) < MIN_ABI {
        return;
    }
    let scratch = scratch();
    let fence = LandlockFence::from_policy(&scratch.launch_policy()).unwrap();
    // A thread of its own: the new session keyring ends with it.
    let ended = std::thread::spawn(move || fenced_key_calls(&fence))
        .join()
        .unwrap();
    let Some(ended) = ended else {
        eprintln!("this kernel has no keyrings: skipping");
        return;
    };
    assert_eq!(
        ended,
        [nix::libc::EACCES; 3],
        "request_key, keyctl(READ), add_key"
    );
}

/// The errno of `keyctl(KEYCTL_GET_KEYRING_ID, session keyring, 0)`, which
/// names no key and makes none.
pub(super) fn own_keyring_errno() -> i32 {
    // SAFETY: a call with three plain numbers.
    errno_of(unsafe {
        nix::libc::syscall(
            nix::libc::SYS_keyctl,
            nix::libc::KEYCTL_GET_KEYRING_ID,
            nix::libc::KEY_SPEC_SESSION_KEYRING,
            0,
        )
    })
}

/// The thread form and an explicit ruleset, as the daemon's git and the
/// in-process tools use them. The calling thread keeps its keys.
#[test]
fn a_confined_thread_cannot_use_the_kernel_keyring_and_its_caller_still_can() {
    if kernel_abi().unwrap_or(0) < MIN_ABI {
        return;
    }
    let before = own_keyring_errno();
    let fence = LandlockFence::from_rules(&[]).unwrap();
    assert_eq!(
        fence.run_confined(own_keyring_errno).unwrap(),
        nix::libc::EACCES
    );
    assert_eq!(own_keyring_errno(), before);
}

/// One system call through the 32-bit entry of an `x86_64` kernel. Returns
/// what the kernel returns: a negative errno for a failure.
///
/// # Safety
/// As the call itself; this kernel must have the 32-bit entry.
#[cfg(target_arch = "x86_64")]
unsafe fn call_i386(number: u32, arguments: [u32; 3]) -> i32 {
    let mut result = number;
    // SAFETY: LLVM keeps rbx, so it is saved around the call.
    unsafe {
        std::arch::asm!(
            "push rbx",
            "mov ebx, {first:e}",
            "int 0x80",
            "pop rbx",
            first = in(reg) arguments[0],
            inlateout("eax") result,
            in("ecx") arguments[1],
            in("edx") arguments[2],
            lateout("r8") _,
            lateout("r9") _,
            lateout("r10") _,
            lateout("r11") _,
        );
    }
    result.cast_signed()
}

/// A 32-bit program works in the fence, and its key calls are refused; the
/// x32 numbers are refused whole. Numbers of `asm/unistd_32.h`.
#[cfg(target_arch = "x86_64")]
#[test]
fn a_fenced_32_bit_call_works_unless_it_is_a_key_call() {
    use std::os::unix::process::CommandExt;
    const GETPID: u32 = 20;
    const KEY_CALLS: [u32; 3] = [286, 287, 288];
    if kernel_abi().unwrap_or(0) < MIN_ABI {
        return;
    }
    // SAFETY: getpid, then key calls with null pointers: nothing is made.
    let calls = || unsafe {
        let pid = call_i386(GETPID, [0; 3]);
        [
            i32::from(pid == nix::libc::getpid()),
            call_i386(KEY_CALLS[0], [0; 3]),
            call_i386(KEY_CALLS[1], [0; 3]),
            call_i386(KEY_CALLS[2], [0; 3]),
            errno_of(nix::libc::syscall(0x4000_0000 | nix::libc::SYS_getpid)),
        ]
    };
    // SAFETY: `calls` makes raw system calls only.
    let open = errnos_in_child(
        |command, calls| unsafe {
            command.pre_exec(calls);
        },
        calls,
    );
    let Some(open) = open else {
        eprintln!("this kernel runs no 32-bit call: skipping");
        return;
    };
    assert_eq!(open[0], 1);
    assert!(!open[1..4].contains(&-nix::libc::EACCES), "{open:?}");

    let fence = LandlockFence::from_rules(&[PathRule {
        path: "/".into(),
        read: true,
        execute: true,
        write: WriteRights::None,
        system: true,
    }])
    .unwrap();
    let fenced = errnos_in_child(
        |command, calls| fence.confine_std_then(command, calls),
        calls,
    );
    let refused = -nix::libc::EACCES;
    assert_eq!(
        fenced,
        Some([1, refused, refused, refused, nix::libc::EACCES])
    );
}

/// What a session does all day still works under the filter.
#[test]
fn ordinary_commands_work_in_the_fence() {
    if kernel_abi().unwrap_or(0) < MIN_ABI {
        return;
    }
    let scratch = scratch();
    let mut policy = scratch.launch_policy();
    // The toolchain's own cargo, not the rustup proxy.
    let cargo = PathBuf::from(env!("CARGO"));
    policy.grants.push(grant(
        cargo.parent().unwrap().parent().unwrap(),
        FsAccess::Ro,
    ));
    let fence = LandlockFence::from_policy(&policy).unwrap();
    let mut command = Command::new("/bin/sh");
    command
        .args([
            "-c",
            r#"set -e
test "$(printf 'b\na\n' | sort | head -n 1)" = a
git init -q .
echo text > file
git add file
git -c user.name=t -c user.email=t@example.invalid commit -q --no-gpg-sign -m first
test "$(git log --format=%s | cat)" = first
"$1" --version | grep -q '^cargo '"#,
            "probe",
        ])
        .arg(&cargo)
        .current_dir(&scratch.sandbox)
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &scratch.sandbox)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null");
    fence.confine_std(&mut command);
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Where the filter cannot be installed no fence is built, for a named
/// reason, and a fence built earlier starts nothing.
#[test]
fn without_the_key_filter_nothing_starts() {
    if kernel_abi().unwrap_or(0) < MIN_ABI {
        return;
    }
    let scratch = scratch();
    let policy = scratch.launch_policy();
    let fence = LandlockFence::from_policy(&policy).unwrap();
    // The filter binds this one thread and its children.
    std::thread::spawn(move || {
        use nix::libc;
        let op = |code, jt, jf, k| libc::sock_filter { code, jt, jf, k };
        let program = [
            op(0x20, 0, 0, 0),
            op(0x15, 0, 1, libc::SYS_seccomp as u32),
            op(0x06, 0, 0, libc::SECCOMP_RET_ERRNO | libc::EPERM as u32),
            op(0x06, 0, 0, libc::SECCOMP_RET_ALLOW),
        ];
        let program = libc::sock_fprog {
            len: program.len() as u16,
            filter: program.as_ptr().cast_mut(),
        };
        // SAFETY: the kernel reads the live program during the call.
        unsafe {
            assert_eq!(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0), 0);
            assert_eq!(
                libc::prctl(
                    libc::PR_SET_SECCOMP,
                    libc::SECCOMP_MODE_FILTER,
                    std::ptr::from_ref(&program)
                ),
                0
            );
        }
        for refused in [
            LandlockFence::from_policy(&policy),
            LandlockFence::from_rules(&[]),
        ] {
            match refused {
                Err(FenceError::Unsupported(why)) => {
                    assert!(why.contains("refuses its key calls"), "{why}");
                }
                other => panic!("{:?}", other.err()),
            }
        }
        let mut command = Command::new("/bin/true");
        fence.confine_std(&mut command);
        let error = command.status().unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EPERM));
    })
    .join()
    .unwrap();
}
