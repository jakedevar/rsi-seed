//! #9782. The kernel keeps keys per user, and Landlock has no right for the
//! calls that use them, so a filter answers `EACCES` to `keyctl`, `add_key`
//! and `request_key` for a fenced process and all it starts.
//!
//! On `x86_64` a 32-bit x86 program keeps working, with its own numbers for
//! the three calls refused. The x32 numbers and every other architecture have
//! other numbers for the same calls and are refused whole.

use std::io;

#[cfg(all(
    target_pointer_width = "64",
    target_endian = "little",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod filter {
    use nix::libc::{self, sock_filter};
    use std::io;

    #[cfg(target_arch = "x86_64")]
    pub(super) const ARCH: u32 = 0xc000_003e; // AUDIT_ARCH_X86_64
    #[cfg(target_arch = "aarch64")]
    pub(super) const ARCH: u32 = 0xc000_00b7; // AUDIT_ARCH_AARCH64
    #[cfg(target_arch = "x86_64")]
    pub(super) const ARCH_I386: u32 = 0x4000_0003; // AUDIT_ARCH_I386
    /// `add_key`, `request_key` and `keyctl` of `asm/unistd_32.h`.
    #[cfg(target_arch = "x86_64")]
    pub(super) const I386_CALLS: [u32; 3] = [286, 287, 288];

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
    const DENY: sock_filter = result(libc::SECCOMP_RET_ERRNO | libc::EACCES as u32);
    const ALLOW: sock_filter = result(libc::SECCOMP_RET_ALLOW);

    pub(super) const PROGRAM: &[sock_filter] = &[
        load(4), // seccomp_data.arch
        #[cfg(target_arch = "x86_64")]
        op(0x15, ARCH_I386, 0, 8), // not 32-bit x86: over the next eight
        #[cfg(target_arch = "x86_64")]
        load(0), // seccomp_data.nr
        #[cfg(target_arch = "x86_64")]
        skip_unless(I386_CALLS[0]),
        #[cfg(target_arch = "x86_64")]
        DENY,
        #[cfg(target_arch = "x86_64")]
        skip_unless(I386_CALLS[1]),
        #[cfg(target_arch = "x86_64")]
        DENY,
        #[cfg(target_arch = "x86_64")]
        skip_unless(I386_CALLS[2]),
        #[cfg(target_arch = "x86_64")]
        DENY,
        #[cfg(target_arch = "x86_64")]
        ALLOW,
        op(0x15, ARCH, 1, 0),
        DENY,
        load(0),
        op(0x35, 0x4000_0000, 0, 1), // BPF_JGE: from __X32_SYSCALL_BIT
        DENY,
        skip_unless(libc::SYS_keyctl as u32),
        DENY,
        skip_unless(libc::SYS_add_key as u32),
        DENY,
        skip_unless(libc::SYS_request_key as u32),
        DENY,
        ALLOW,
    ];

    fn seccomp(operation: libc::c_uint, argument: *const libc::c_void) -> io::Result<()> {
        // SAFETY: both callers pass a live argument of the operation's type;
        // the kernel reads it during the call only.
        if unsafe { libc::syscall(libc::SYS_seccomp, operation, 0_u32, argument) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub(super) fn available() -> io::Result<()> {
        let action: u32 = libc::SECCOMP_RET_ERRNO;
        seccomp(
            libc::SECCOMP_GET_ACTION_AVAIL,
            std::ptr::from_ref(&action).cast(),
        )
    }

    pub(super) fn install() -> io::Result<()> {
        let program = libc::sock_fprog {
            len: PROGRAM.len() as u16,
            filter: PROGRAM.as_ptr().cast_mut(), // the kernel only reads it
        };
        seccomp(
            libc::SECCOMP_SET_MODE_FILTER,
            std::ptr::from_ref(&program).cast(),
        )
    }
}

#[cfg(not(all(
    target_pointer_width = "64",
    target_endian = "little",
    any(target_arch = "x86_64", target_arch = "aarch64")
)))]
mod filter {
    use std::io;

    pub(super) fn available() -> io::Result<()> {
        Err(io::Error::from_raw_os_error(nix::libc::ENOSYS))
    }
    pub(super) use available as install;
}

/// Whether this kernel can install the filter; asked before a fence is built,
/// where a refusal can still say why.
pub(super) fn can_refuse() -> io::Result<()> {
    filter::available()
}

/// Refuse the key calls to the calling thread and all it starts, for good.
/// The thread must have `PR_SET_NO_NEW_PRIVS`. Called between fork and exec:
/// one system call on constant data, no allocation and no lock.
pub(super) fn refuse() -> io::Result<()> {
    filter::install()
}

#[cfg(all(test, target_arch = "x86_64"))]
mod tests {
    use super::filter::{ARCH, ARCH_I386, I386_CALLS, PROGRAM};
    use nix::libc;

    /// The filter's answer to a made-up call.
    fn answer(arch: u32, number: u32) -> u32 {
        let (mut at, mut held) = (0, 0);
        loop {
            let step = PROGRAM[at];
            at += 1;
            let jump = |taken| usize::from(if taken { step.jt } else { step.jf });
            match (step.code, step.k) {
                (0x20, 0) => held = number,
                (0x20, 4) => held = arch,
                (0x15, value) => at += jump(held == value),
                (0x35, value) => at += jump(held >= value),
                (0x06, value) => return value,
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn the_filter_refuses_the_key_calls_under_every_number() {
        let refused = libc::SECCOMP_RET_ERRNO | libc::EACCES as u32;
        let keys = [libc::SYS_add_key, libc::SYS_request_key, libc::SYS_keyctl].map(|n| n as u32);
        for number in 0..1024 {
            let expected = |calls: &[u32]| {
                if calls.contains(&number) {
                    refused
                } else {
                    libc::SECCOMP_RET_ALLOW
                }
            };
            assert_eq!(answer(ARCH, number), expected(&keys), "{number}");
            assert_eq!(answer(ARCH_I386, number), expected(&I386_CALLS), "{number}");
            assert_eq!(answer(ARCH, 0x4000_0000 | number), refused, "x32 {number}");
            // AUDIT_ARCH_ARM and AUDIT_ARCH_AARCH64.
            assert_eq!(answer(0x4000_0028, number), refused, "arm {number}");
            assert_eq!(answer(0xc000_00b7, number), refused, "aarch64 {number}");
        }
    }
}
