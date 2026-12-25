use crate::paste_retention_setting::max_age_for_days;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

pub const FIELD: &str = "remote_media_retention_referenced_days";
pub const REMOTE_MEDIA_RETENTION_REFERENCED_DAYS_DEFAULT: u32 = 0;
pub const REMOTE_MEDIA_RETENTION_REFERENCED_DAYS_MIN: u32 =
    crate::paste_retention_setting::PASTE_RETENTION_REFERENCED_DAYS_MIN;
pub const REMOTE_MEDIA_RETENTION_REFERENCED_DAYS_MAX: u32 =
    crate::paste_retention_setting::PASTE_RETENTION_REFERENCED_DAYS_MAX;

static DAYS: AtomicU32 = AtomicU32::new(REMOTE_MEDIA_RETENTION_REFERENCED_DAYS_DEFAULT);

#[must_use]
pub fn current_days() -> u32 {
    DAYS.load(Ordering::Relaxed)
}

pub fn set_days(days: u32) {
    DAYS.store(days, Ordering::Relaxed);
}

#[must_use]
pub fn referenced_max_age() -> Option<Duration> {
    max_age_for_days(current_days())
}

#[must_use]
pub const fn is_valid_days(days: u64) -> bool {
    crate::paste_retention_setting::is_valid_days(days)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_media_retention_defaults_to_keep_and_shares_the_paste_range() {
        assert_eq!(REMOTE_MEDIA_RETENTION_REFERENCED_DAYS_DEFAULT, 0);
        assert_eq!(
            max_age_for_days(REMOTE_MEDIA_RETENTION_REFERENCED_DAYS_DEFAULT),
            None
        );
        assert!(is_valid_days(0));
        assert!(is_valid_days(u64::from(
            REMOTE_MEDIA_RETENTION_REFERENCED_DAYS_MIN
        )));
        assert!(is_valid_days(u64::from(
            REMOTE_MEDIA_RETENTION_REFERENCED_DAYS_MAX
        )));
        assert!(!is_valid_days(6));
        assert!(!is_valid_days(3651));
    }
}
