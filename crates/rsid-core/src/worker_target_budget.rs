//! Live operator budget for new worker build/test jobs (#121).
//! Store publication mirrors the value here, as with the QA target cap.

use std::sync::atomic::{AtomicU32, Ordering};

/// Most scoped-test targets end below 20 GiB, but a wide one (a diff in a crate
/// most of the workspace depends on) leaves 40-90 GiB (#6217, 25 of 377 runs in
/// a week). The budget is an idle-retention cap, not a run-size cap: the next job
/// is refused until `scripts/clean-target` or the settled-job reclaim returns the
/// cache, so one target never stacks a second wide run on the first.
pub const DEFAULT_GIB: u32 = 40;
pub const MIN_GIB: u32 = 10;
pub const MAX_GIB: u32 = 500;
static MAX: AtomicU32 = AtomicU32::new(DEFAULT_GIB);

pub fn set_gib(gib: u32) {
    MAX.store(gib, Ordering::Relaxed);
}

pub fn current_bytes() -> Option<u64> {
    let gib = MAX.load(Ordering::Relaxed);
    (gib > 0).then(|| u64::from(gib) * 1_073_741_824)
}

pub const fn is_valid_gib(gib: u64) -> bool {
    gib == 0 || (gib >= MIN_GIB as u64 && gib <= MAX_GIB as u64)
}

#[cfg(test)]
mod tests {
    #[test]
    fn budget_accepts_off_and_bounds_with_normal_build_headroom() {
        use super::*;
        assert_eq!(DEFAULT_GIB, 40);
        for good in [0, 10, 40, 500] {
            assert!(is_valid_gib(good));
        }
        for bad in [1, 9, 501, u64::MAX] {
            assert!(!is_valid_gib(bad));
        }
    }
}
