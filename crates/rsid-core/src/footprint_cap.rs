//! Operator setting `rsi_footprint_cap_gib` (#6388): the allocated bytes RSI's
//! build and work storage may hold before the scratch reclaim stops waiting out
//! its three-day idle rule.
//!
//! The footprint is the build volume (or the data directory's build targets and
//! target pool when no volume is configured) plus `queue`, `sandboxes` and
//! `staging` under the data directory, measured in allocated bytes: a dedicated
//! build volume counts its filesystem's used figure, never `du`'s sum, which
//! counts each reflinked or compressed extent in full. When the measured
//! footprint is over this cap, the hourly scratch pass reclaims idle targets of
//! finished jobs and sessions oldest first. Every holder, mount, Git and
//! manifest proof still applies. The store mirrors the live setting here so the
//! reclaim pass reads it without the runtime config.

use std::sync::atomic::{AtomicU32, Ordering};

/// Default cap in GiB: the G3 guardrail figure (directive 9d6eca23).
pub const DEFAULT_GIB: u32 = 260;
/// Smallest accepted non-zero value.
pub const MIN_GIB: u32 = 20;
/// Largest accepted value.
pub const MAX_GIB: u32 = 8192;

static CAP_GIB: AtomicU32 = AtomicU32::new(DEFAULT_GIB);

/// The live cap in GiB; 0 means the footprint never shortens the idle rule.
#[must_use]
pub fn current_gib() -> u32 {
    CAP_GIB.load(Ordering::Relaxed)
}

/// Publish the operator's value (the store calls this on every accepted write).
pub fn set_gib(gib: u32) {
    CAP_GIB.store(gib, Ordering::Relaxed);
}

/// The live cap in bytes, `None` when the cap is off.
#[must_use]
pub fn current_bytes() -> Option<u64> {
    let gib = current_gib();
    (gib > 0).then(|| u64::from(gib) * 1024 * 1024 * 1024)
}

/// Whether `gib` is an accepted setting: 0 (off) or inside the hard range.
#[must_use]
pub const fn is_valid_gib(gib: u64) -> bool {
    gib == 0 || (gib >= MIN_GIB as u64 && gib <= MAX_GIB as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_is_off_the_range_is_checked_and_the_default_is_g3() {
        assert!(is_valid_gib(0));
        assert!(is_valid_gib(u64::from(MIN_GIB)));
        assert!(is_valid_gib(u64::from(MAX_GIB)));
        assert!(!is_valid_gib(u64::from(MIN_GIB) - 1));
        assert!(!is_valid_gib(u64::from(MAX_GIB) + 1));
        assert_eq!(DEFAULT_GIB, 260);
        assert!(is_valid_gib(u64::from(DEFAULT_GIB)));
    }
}
