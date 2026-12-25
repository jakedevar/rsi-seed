use std::sync::atomic::{AtomicU32, Ordering};

use rsi_common::cloud_qa_lane::NO_VERDICT_HOURS_DEFAULT;

static NO_VERDICT_HOURS: AtomicU32 = AtomicU32::new(NO_VERDICT_HOURS_DEFAULT);

#[must_use]
pub fn current_hours() -> u32 {
    NO_VERDICT_HOURS.load(Ordering::Relaxed)
}

pub fn set_hours(hours: u32) {
    NO_VERDICT_HOURS.store(hours, Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_mirror_starts_at_the_default_and_publishes_the_operator_value_7712() {
        assert_eq!(NO_VERDICT_HOURS_DEFAULT, 24);
        set_hours(48);
        assert_eq!(current_hours(), 48);
        set_hours(NO_VERDICT_HOURS_DEFAULT);
        assert_eq!(current_hours(), NO_VERDICT_HOURS_DEFAULT);
    }
}
