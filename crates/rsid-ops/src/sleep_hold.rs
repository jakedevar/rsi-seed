//! #1173 (hub #6175): hold one host idle-sleep assertion while work is pending.
//!
//! Every [`SAMPLE_INTERVAL`] the loop reads the three facts the hub invariant
//! names (running sessions, running jobs, the next enabled wake;
//! `Store::sleep_hold_inputs`), decides with the pure
//! [`rsi_common::sleep_hold::decide_sleep_hold`] and drives ONE
//! `PreventUserIdleSystemSleep` assertion (`rsid_core::sleep_assertion`,
//! macOS only; elsewhere the loop never starts). It releases the assertion
//! when nothing is pending, when the operator turns the setting off, and at
//! shutdown. A refused assertion is logged once and never blocks work: the
//! loop keeps sampling and retries on the next hold decision.
//!
//! The live state is on `GetDaemonInfo` (`hub.sleep_hold`). Late-fired wake
//! recording (scheduled versus fired time) is a separate follow-up.

use chrono::Utc;
use rsi_common::sleep_hold::{SleepHoldV1, decide_sleep_hold};
use rsid_core::sleep_assertion::{SUPPORTED, SleepAssertion};
use rsid_core::sleep_hold_controller::Controller;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

/// How often the facts are sampled (well inside the one-hour wake horizon).
pub const SAMPLE_INTERVAL: Duration = Duration::from_secs(15);

static CONTROLLER: Mutex<Controller<SleepAssertion>> =
    Mutex::new(Controller::new(SleepAssertion::new(), SUPPORTED, true));

fn controller() -> std::sync::MutexGuard<'static, Controller<SleepAssertion>> {
    CONTROLLER.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Report the persisted setting on `GetDaemonInfo` from daemon startup, on
/// every platform: `main` calls this once the settings load, before the loop
/// spawns, since the static starts at the default (#1227).
pub fn seed_enabled(settings: &rsid_store::config::RuntimeConfig) {
    controller().set_enabled(settings.sleep_hold.enabled.load(Ordering::Relaxed));
}

/// The live state for `GetDaemonInfo`.
#[must_use]
pub fn snapshot() -> SleepHoldV1 {
    controller().state().clone()
}

/// Release the assertion at daemon shutdown and keep it released.
pub fn release_for_shutdown() {
    controller().shut_down(Utc::now());
}

/// Sample the facts and hold or release, forever. Returns at once off macOS.
pub async fn run_sleep_hold_loop(
    store: Arc<rsid_core::store_lock::Mutex<rsid_store::store::Store>>,
    settings: Arc<rsid_store::config::RuntimeConfig>,
) {
    if !SUPPORTED {
        return;
    }
    let mut interval = tokio::time::interval(SAMPLE_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        interval.tick().await;
        let enabled = settings.sleep_hold.enabled.load(Ordering::Relaxed);
        let horizon = settings
            .sleep_hold
            .wake_horizon_secs
            .load(Ordering::Relaxed);
        let now = Utc::now();
        let decision = if enabled {
            let inputs = store.lock().await.sleep_hold_inputs();
            match inputs {
                Ok(inputs) => decide_sleep_hold(enabled, &inputs, now, horizon),
                Err(error) => {
                    // An unreadable sample keeps the current state: neither
                    // pins the host awake on a guess nor drops a held hold.
                    tracing::warn!(%error, "sleep-hold sample failed; keeping the current state");
                    continue;
                }
            }
        } else {
            None
        };
        controller().apply(enabled, decision, now);
    }
}

#[cfg(test)]
mod tests {
    /// One test owns the process-wide controller: seeding reports the setting
    /// at once, and shutdown leaves the assertion released.
    #[test]
    fn seed_reports_the_setting_and_shutdown_releases() {
        use super::{SUPPORTED, release_for_shutdown, seed_enabled, snapshot};
        use rsid_store::config::{Config, RuntimeConfig};
        // The persisted `false` is reported by the synchronous startup seed,
        // before any loop poll (#1227).
        let settings = RuntimeConfig::from_config(&Config::default());
        settings
            .sleep_hold
            .enabled
            .store(false, std::sync::atomic::Ordering::Relaxed);
        seed_enabled(&settings);
        assert!(!snapshot().enabled);
        seed_enabled(&RuntimeConfig::from_config(&Config::default()));
        let state = snapshot();
        assert!(state.enabled);
        assert_eq!(state.supported, SUPPORTED);
        assert!(!state.held);
        release_for_shutdown();
        let state = snapshot();
        assert!(!state.held);
        assert!(state.reason.is_none());
    }

    #[test]
    fn sample_interval_is_well_inside_the_default_horizon() {
        assert!(
            super::SAMPLE_INTERVAL.as_secs()
                < u64::from(rsi_common::sleep_hold::SLEEP_HOLD_WAKE_HORIZON_SECS_DEFAULT)
        );
    }
}
