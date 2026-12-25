//! #4947: the end-to-end deadlines that `GetHealthStatus` callers give the
//! daemon, and the daemon's waits, which are derived from them here and only
//! here.
//!
//! Callers and their budgets:
//! - `rsid-health-probe` (the readiness probe of `scripts/rsid-health.sh`, run
//!   by install and start): [`READINESS_PROBE`] for connecting, the request,
//!   the reply and its identity check together. This is the shortest budget.
//! - the daemon's internal watchdog (`rsid-jobs` `watchdog`): [`WATCHDOG_PROBE`].
//! - `scripts/satellite/*.sh`: `timeout 5 seed-rpc GetHealthStatus`; the TUI's
//!   background read: 3 s for four calls; the desktop: its 20 s default.
//!
//! A full reading that is not done after [`FULL_READING_WAIT`] is answered
//! from the in-memory liveness fields with `health_degraded` set, which every
//! caller above accepts as alive. The probe reserve answers from those fields
//! at once (#4943).
use std::time::Duration;

/// The readiness probe's whole budget: the shortest any caller gives.
pub const READINESS_PROBE: Duration = Duration::from_secs(2);
/// The internal watchdog's whole `GetHealthStatus` probe.
pub const WATCHDOG_PROBE: Duration = Duration::from_secs(5);
/// How long `GetHealthStatus` waits for its full reading, counted from the
/// reading's start: half the shortest caller budget, so the other half is
/// left for connecting, admission, the transport and the caller's own checks.
pub const FULL_READING_WAIT: Duration =
    Duration::from_millis(READINESS_PROBE.as_millis() as u64 / 2);

const _: () = assert!(READINESS_PROBE.as_millis() <= WATCHDOG_PROBE.as_millis());
const _: () = assert!(2 * FULL_READING_WAIT.as_millis() <= READINESS_PROBE.as_millis());
