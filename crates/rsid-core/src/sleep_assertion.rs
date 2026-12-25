//! #1173 (hub #6175): the host idle-sleep assertion.
//!
//! macOS holds one `PreventUserIdleSystemSleep` IOKit power assertion
//! (`IOPMAssertionCreateWithName`) while the daemon has pending work; it shows
//! in `pmset -g assertions` under the name given to [`SleepAssertion::acquire`].
//! Every other platform compiles a no-op whose `acquire` reports
//! [`SleepAssertionError::Unsupported`]. The assertion is released by
//! [`SleepAssertion::release`] and on drop; the OS also drops it if the process
//! dies, so a crash never leaves the host pinned awake.

/// Why an assertion could not be taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SleepAssertionError {
    /// This platform has no sleep assertion.
    Unsupported,
    /// The OS refused (`IOReturn` code, or `0` when the name could not be built).
    Refused(i32),
}

impl std::fmt::Display for SleepAssertionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported => f.write_str("sleep assertions are unsupported on this platform"),
            Self::Refused(code) => write!(f, "IOPMAssertionCreateWithName refused ({code:#x})"),
        }
    }
}

impl std::error::Error for SleepAssertionError {}

#[cfg(target_os = "macos")]
mod imp {
    use super::SleepAssertionError;
    use std::ffi::{CString, c_char, c_void};

    type CfStringRef = *const c_void;
    /// `kCFStringEncodingUTF8`.
    const CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
    /// `kIOPMAssertionLevelOn`.
    const ASSERTION_LEVEL_ON: u32 = 255;
    const ASSERTION_TYPE: &str = "PreventUserIdleSystemSleep";

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFStringCreateWithCString(
            alloc: *const c_void,
            cstr: *const c_char,
            encoding: u32,
        ) -> CfStringRef;
        fn CFRelease(cf: *const c_void);
    }

    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOPMAssertionCreateWithName(
            assertion_type: CfStringRef,
            level: u32,
            name: CfStringRef,
            assertion_id: *mut u32,
        ) -> i32;
        fn IOPMAssertionRelease(assertion_id: u32) -> i32;
    }

    /// An owned CFString, released on drop.
    struct CfString(CfStringRef);

    impl CfString {
        fn new(text: &str) -> Option<Self> {
            let c = CString::new(text).ok()?;
            // SAFETY: `c` is a valid NUL-terminated UTF-8 string for the call;
            // the null allocator selects the default one.
            let raw = unsafe {
                CFStringCreateWithCString(std::ptr::null(), c.as_ptr(), CF_STRING_ENCODING_UTF8)
            };
            (!raw.is_null()).then_some(Self(raw))
        }
    }

    impl Drop for CfString {
        fn drop(&mut self) {
            // SAFETY: `self.0` is a +1 reference this wrapper owns.
            unsafe { CFRelease(self.0) };
        }
    }

    pub(super) fn create(name: &str) -> Result<u32, SleepAssertionError> {
        let kind = CfString::new(ASSERTION_TYPE).ok_or(SleepAssertionError::Refused(0))?;
        let label = CfString::new(name).ok_or(SleepAssertionError::Refused(0))?;
        let mut id = 0_u32;
        // SAFETY: both strings are live CFStrings and `id` is a valid out slot.
        let status =
            unsafe { IOPMAssertionCreateWithName(kind.0, ASSERTION_LEVEL_ON, label.0, &mut id) };
        if status == 0 {
            Ok(id)
        } else {
            Err(SleepAssertionError::Refused(status))
        }
    }

    pub(super) fn release(id: u32) {
        // SAFETY: `id` came from a successful `IOPMAssertionCreateWithName`
        // and is released exactly once by the owning holder.
        let _ = unsafe { IOPMAssertionRelease(id) };
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    use super::SleepAssertionError;

    pub(super) fn create(_name: &str) -> Result<u32, SleepAssertionError> {
        Err(SleepAssertionError::Unsupported)
    }

    pub(super) fn release(_id: u32) {}
}

/// Whether this build can take a sleep assertion.
pub const SUPPORTED: bool = cfg!(target_os = "macos");

/// At most one live assertion; releases it on drop.
#[derive(Debug, Default)]
pub struct SleepAssertion {
    id: Option<u32>,
}

impl SleepAssertion {
    #[must_use]
    pub const fn new() -> Self {
        Self { id: None }
    }

    /// Whether the assertion is held.
    #[must_use]
    pub const fn is_held(&self) -> bool {
        self.id.is_some()
    }

    /// Take the assertion named `name` (a no-op when already held).
    pub fn acquire(&mut self, name: &str) -> Result<(), SleepAssertionError> {
        if self.id.is_none() {
            self.id = Some(imp::create(name)?);
        }
        Ok(())
    }

    /// Release the assertion (a no-op when not held).
    pub fn release(&mut self) {
        if let Some(id) = self.id.take() {
            imp::release(id);
        }
    }
}

impl Drop for SleepAssertion {
    fn drop(&mut self) {
        self.release();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn unsupported_platform_never_holds() {
        let mut assertion = SleepAssertion::new();
        assert_eq!(
            assertion.acquire("rsid test"),
            Err(SleepAssertionError::Unsupported)
        );
        assert!(!assertion.is_held());
        assertion.release();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_acquires_is_idempotent_and_releases() {
        let mut assertion = SleepAssertion::new();
        assertion.acquire("rsid unit test").expect("acquire");
        assert!(assertion.is_held());
        assertion
            .acquire("rsid unit test")
            .expect("second acquire is a no-op");
        assertion.release();
        assert!(!assertion.is_held());
        assertion.release();
    }
}
