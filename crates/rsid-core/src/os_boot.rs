//! Kernel boot identity, distinct from a daemon incarnation UUID.

/// A verified Darwin boot UUID. Missing, malformed and unsupported identities
/// never establish that a previous process cohort is gone.
pub fn macos_boot_session_uuid() -> Option<uuid::Uuid> {
    #[cfg(target_os = "macos")]
    {
        let mut bytes = [0_u8; 64];
        let mut size = bytes.len();
        // SAFETY: the fixed sysctl name is NUL terminated; bytes is writable
        // for size bytes, and the null new-value pointer makes this read-only.
        let result = unsafe {
            nix::libc::sysctlbyname(
                c"kern.bootsessionuuid".as_ptr(),
                bytes.as_mut_ptr().cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if result != 0 || size == 0 || size > bytes.len() {
            return None;
        }
        return parse_boot_session_uuid(&bytes[..size]);
    }
    #[cfg(not(target_os = "macos"))]
    None
}

#[cfg(any(target_os = "macos", test))]
fn parse_boot_session_uuid(bytes: &[u8]) -> Option<uuid::Uuid> {
    let text = std::str::from_utf8(bytes).ok()?.trim_end_matches('\0');
    uuid::Uuid::parse_str(text).ok().filter(|id| !id.is_nil())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_boot_uuid_with_or_without_sysctl_terminator() {
        let expected = uuid::Uuid::from_u128(0x12345678_1234_5678_9abc_def012345678);
        for bytes in [
            b"12345678-1234-5678-9ABC-DEF012345678".as_slice(),
            b"12345678-1234-5678-9ABC-DEF012345678\0".as_slice(),
        ] {
            assert_eq!(parse_boot_session_uuid(bytes), Some(expected));
        }
    }

    #[test]
    fn missing_nil_or_malformed_boot_uuid_cannot_prove_a_boot_change() {
        for bytes in [
            b"".as_slice(),
            b"\0".as_slice(),
            b"00000000-0000-0000-0000-000000000000\0".as_slice(),
            b"not-a-uuid".as_slice(),
            b"12345678-1234-5678-9abc-def012345678 extra".as_slice(),
            b"12345678-1234-5678-9abc-def012345678\0extra".as_slice(),
            b"\xff".as_slice(),
        ] {
            assert_eq!(parse_boot_session_uuid(bytes), None, "{bytes:?}");
        }
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn unsupported_platform_leaves_boot_identity_unproven() {
        assert_eq!(macos_boot_session_uuid(), None);
    }
}
