//! #9533. Git's run-command helpers, including a direct invocation of the
//! ELF loader, need another process. Refuse process creation after Landlock
//! sets NO_NEW_PRIVS and before exec. Keep pthreads (pack, grep, index).
//! This does not block in-process mappings or execve in the original
//! process. The caller must still pin git, its environment and its builtins.

use std::io;

/// Called in the child between fork and exec. No allocation or locks.
/// Unsupported syscall ABIs fail the spawn.
#[cfg(not(any(
    target_os = "macos",
    all(
        target_os = "linux",
        target_pointer_width = "64",
        target_endian = "little",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )
)))]
pub fn restrict_git_process() -> io::Result<()> {
    Err(io::Error::from_raw_os_error(nix::libc::ENOSYS))
}

// #1618: post-application check valid inside a Seatbelt child, never in pre_exec before sandbox-exec applies the profile.
#[cfg(target_os = "macos")]
pub fn restrict_git_process() -> io::Result<()> {
    if super::seatbelt_route::forks_denied() {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(nix::libc::ENOTRECOVERABLE))
    }
}

#[cfg(all(
    target_os = "linux",
    target_pointer_width = "64",
    target_endian = "little",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
pub fn restrict_git_process() -> io::Result<()> {
    use nix::libc::{self, sock_filter, sock_fprog};

    #[cfg(target_arch = "x86_64")]
    const ARCH: u32 = 0xc000_003e; // AUDIT_ARCH_X86_64
    #[cfg(target_arch = "aarch64")]
    const ARCH: u32 = 0xc000_00b7; // AUDIT_ARCH_AARCH64

    const fn op(code: u16, k: u32, jt: u8, jf: u8) -> sock_filter {
        sock_filter { code, jt, jf, k }
    }
    const fn load(offset: u32) -> sock_filter {
        op(0x20, offset, 0, 0) // BPF_LD | BPF_W | BPF_ABS
    }
    const fn skip_unless(value: u32) -> sock_filter {
        op(0x15, value, 0, 1) // BPF_JMP | BPF_JEQ | BPF_K
    }
    const fn result(value: u32) -> sock_filter {
        op(0x06, value, 0, 0) // BPF_RET | BPF_K
    }
    const DENY: sock_filter = result(libc::SECCOMP_RET_ERRNO | libc::EPERM as u32);
    const ALLOW: sock_filter = result(libc::SECCOMP_RET_ALLOW);
    let mut code = [
        load(4), // seccomp_data.arch
        op(0x15, ARCH, 1, 0),
        DENY,
        load(0),                     // seccomp_data.nr
        op(0x45, 0x4000_0000, 0, 1), // JSET __X32_SYSCALL_BIT
        DENY,
        #[cfg(target_arch = "x86_64")]
        skip_unless(libc::SYS_fork as u32),
        #[cfg(target_arch = "x86_64")]
        DENY,
        #[cfg(target_arch = "x86_64")]
        skip_unless(libc::SYS_vfork as u32),
        #[cfg(target_arch = "x86_64")]
        DENY,
        skip_unless(libc::SYS_execveat as u32),
        DENY,
        // clone3 uses an indirect argument block BPF cannot inspect. Make
        // libc fall back to clone where flags are the first argument.
        skip_unless(libc::SYS_clone3 as u32),
        result(libc::SECCOMP_RET_ERRNO | libc::ENOSYS as u32),
        op(0x15, libc::SYS_clone as u32, 1, 0),
        ALLOW,
        load(16), // low word of seccomp_data.args[0]
        op(0x45, libc::CLONE_THREAD as u32, 1, 0),
        DENY,
        ALLOW,
    ];
    let program = sock_fprog {
        len: code.len() as u16,
        filter: code.as_mut_ptr(),
    };
    // SAFETY: the kernel copies the descriptor and its initialized instruction
    // array synchronously. Both stay on this thread's stack for that call.
    if unsafe {
        libc::syscall(
            libc::SYS_seccomp,
            libc::SECCOMP_SET_MODE_FILTER,
            0,
            &program,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
