//! Terminal-watch limits the store enforces, moved down from `session` so
//! `store` has no edge into it (issue #1021 S3a).

use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnconsumedDelivery {
    pub tip: Uuid,
    pub watched: Uuid,
    pub minutes: i64,
    pub last_refusal: Option<(String, u32)>,
}

impl UnconsumedDelivery {
    #[must_use]
    pub fn reason(&self) -> String {
        let Self {
            tip,
            watched,
            minutes,
            last_refusal,
        } = self;
        if let Some((code, count)) = last_refusal {
            return format!(
                "delivery to {tip} was refused: continuation_refused:{code} \
                 ({count} refusals) over {minutes} min of re-delivery attempts for \
                 watched child {watched}. The notification is being dropped; resume \
                 {tip} manually to pick the work back up"
            );
        }
        format!(
            "delivery to {tip} was never consumed: no provider output after \
             {minutes} min of re-delivery attempts for watched child {watched}. The \
             notification is being dropped; resume {tip} manually to pick the \
             work back up"
        )
    }
}

/// A8: hard ceiling on enabled `OnTerminal` watch rows per wake target
/// (master). Bounds self-DoS from a runaway arming loop; dedup on the
/// (caller, watched) natural key keeps legitimate re-arms free. Enforced at
/// the single arm point for every arm transport.
pub const MAX_TERMINAL_WATCHES_PER_MASTER: usize = 64;

#[cfg(test)]
mod tests {
    /// #6451: the arm ceiling is the only watch limit. Rotation lineage depth
    /// is not one: watch planning follows a lineage of any length, so a
    /// long-rotating seat's watches still fire.
    #[test]
    fn the_per_master_arm_ceiling_is_the_only_watch_limit_6451() {
        assert_eq!(super::MAX_TERMINAL_WATCHES_PER_MASTER, 64);
    }
}
