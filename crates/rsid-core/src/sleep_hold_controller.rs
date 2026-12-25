//! #1173: the sleep-hold controller, the pure side of `rsid::sleep_hold`.
//! It applies each hold decision to one host assertion (the `Holder`) and
//! keeps the live state for `GetDaemonInfo`.

use crate::sleep_assertion::{SleepAssertion, SleepAssertionError};
use chrono::{DateTime, SecondsFormat, Utc};
use rsi_common::sleep_hold::{SleepHoldReason, SleepHoldV1};

/// The name `pmset -g assertions` shows.
pub const ASSERTION_NAME: &str = "rsid: sessions, jobs or wakes pending";

/// The OS side of the hold, so the controller is testable without IOKit.
pub trait Holder {
    fn acquire(&mut self, name: &str) -> Result<(), SleepAssertionError>;
    fn release(&mut self);
}

impl Holder for SleepAssertion {
    fn acquire(&mut self, name: &str) -> Result<(), SleepAssertionError> {
        SleepAssertion::acquire(self, name)
    }
    fn release(&mut self) {
        SleepAssertion::release(self);
    }
}

/// Applies each decision to the holder and keeps the live state.
pub struct Controller<H: Holder> {
    holder: H,
    state: SleepHoldV1,
    failure_logged: bool,
    shut_down: bool,
}

impl<H: Holder> Controller<H> {
    pub const fn new(holder: H, supported: bool, enabled: bool) -> Self {
        Self {
            holder,
            state: SleepHoldV1 {
                supported,
                enabled,
                held: false,
                reason: None,
                held_since: None,
                assertion_failed: false,
            },
            failure_logged: false,
            shut_down: false,
        }
    }

    /// Move to `decision` (`None` releases). One assertion however many
    /// consecutive samples hold; a refusal is logged once.
    pub fn apply(&mut self, enabled: bool, decision: Option<SleepHoldReason>, now: DateTime<Utc>) {
        self.state.enabled = enabled;
        let decision = if self.shut_down { None } else { decision };
        match decision {
            Some(reason) => {
                if !self.state.held {
                    match self.holder.acquire(ASSERTION_NAME) {
                        Ok(()) => {
                            self.state.held = true;
                            self.state.held_since =
                                Some(now.to_rfc3339_opts(SecondsFormat::Nanos, true));
                            self.state.assertion_failed = false;
                            self.failure_logged = false;
                            tracing::info!(reason = reason.as_str(), "sleep assertion held");
                        }
                        Err(error) => {
                            self.state.assertion_failed = true;
                            if !self.failure_logged {
                                self.failure_logged = true;
                                tracing::warn!(
                                    %error,
                                    "sleep assertion unavailable; work continues without it"
                                );
                            }
                        }
                    }
                }
                self.state.reason = self.state.held.then(|| reason.as_str().to_owned());
            }
            None => {
                if self.state.held {
                    self.holder.release();
                    tracing::info!("sleep assertion released");
                }
                self.state.held = false;
                self.state.reason = None;
                self.state.held_since = None;
            }
        }
    }

    /// Report the operator setting before the first sample.
    pub fn set_enabled(&mut self, enabled: bool) {
        self.state.enabled = enabled;
    }

    /// Release for good: later decisions cannot take it again.
    pub fn shut_down(&mut self, now: DateTime<Utc>) {
        self.shut_down = true;
        let enabled = self.state.enabled;
        self.apply(enabled, None, now);
    }

    #[must_use]
    pub fn state(&self) -> &SleepHoldV1 {
        &self.state
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Fake {
        acquires: u32,
        releases: u32,
        refuse: bool,
    }

    impl Holder for Fake {
        fn acquire(&mut self, _name: &str) -> Result<(), SleepAssertionError> {
            if self.refuse {
                return Err(SleepAssertionError::Refused(-1));
            }
            self.acquires += 1;
            Ok(())
        }
        fn release(&mut self) {
            self.releases += 1;
        }
    }

    #[test]
    fn one_assertion_while_pending_released_when_idle() {
        let now = Utc::now();
        let mut c = Controller::new(Fake::default(), true, true);
        c.apply(true, Some(SleepHoldReason::RunningSession), now);
        c.apply(true, Some(SleepHoldReason::RunningJob), now);
        c.apply(true, Some(SleepHoldReason::WakeDue), now);
        assert_eq!(c.holder.acquires, 1);
        assert!(c.state().held);
        assert_eq!(c.state().reason.as_deref(), Some("wake_due"));
        c.apply(true, None, now);
        assert_eq!(c.holder.releases, 1);
        assert!(!c.state().held);
        assert_eq!(c.state().reason, None);
        c.apply(true, None, now);
        assert_eq!(c.holder.releases, 1, "idle again releases nothing");
        c.apply(true, Some(SleepHoldReason::RunningJob), now);
        assert_eq!(c.holder.acquires, 2);
    }

    #[test]
    fn a_refused_assertion_is_flagged_never_held_and_retried() {
        let now = Utc::now();
        let mut c = Controller::new(
            Fake {
                refuse: true,
                ..Fake::default()
            },
            true,
            true,
        );
        c.apply(true, Some(SleepHoldReason::RunningSession), now);
        c.apply(true, Some(SleepHoldReason::RunningSession), now);
        assert!(c.state().assertion_failed);
        assert!(!c.state().held);
        assert_eq!(c.state().reason, None);
        assert!(c.failure_logged);
        c.holder.refuse = false;
        c.apply(true, Some(SleepHoldReason::RunningSession), now);
        assert!(c.state().held);
        assert!(!c.state().assertion_failed);
    }

    #[test]
    fn shutdown_releases_and_cannot_be_reacquired() {
        let now = Utc::now();
        let mut c = Controller::new(Fake::default(), true, true);
        c.apply(true, Some(SleepHoldReason::RunningSession), now);
        c.shut_down(now);
        assert_eq!(c.holder.releases, 1);
        c.apply(true, Some(SleepHoldReason::RunningSession), now);
        assert_eq!(c.holder.acquires, 1);
        assert!(!c.state().held);
    }

    #[test]
    fn disabling_the_setting_releases_a_held_assertion() {
        let now = Utc::now();
        let mut c = Controller::new(Fake::default(), true, true);
        c.apply(true, Some(SleepHoldReason::RunningSession), now);
        c.apply(false, None, now);
        assert_eq!(c.holder.releases, 1);
        assert!(!c.state().enabled);
        assert!(!c.state().held);
    }

    #[test]
    fn a_controller_reports_the_seeded_setting_before_any_sample() {
        let off = Controller::new(Fake::default(), true, false);
        assert!(!off.state().enabled);
        assert!(!off.state().held);
        let on = Controller::new(Fake::default(), true, true);
        assert!(on.state().enabled);
    }
}
