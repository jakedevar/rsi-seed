use std::path::Path;
use std::time::Instant;

#[derive(Default)]
pub struct DaemonRecovery {
    down_since: Option<Instant>,
    supervisor_notice: Option<String>,
    busy_seconds: Option<u64>,
}

pub(crate) fn daemon_busy_message(seconds: u64) -> String {
    format!("Daemon busy (no reply in {seconds} s)")
}

#[must_use]
pub fn daemon_unreachable_line(socket: &Path) -> String {
    format!("No daemon answers at {}", socket.display())
}

impl DaemonRecovery {
    pub(crate) fn note_unreachable(&mut self, now: Instant) {
        self.down_since.get_or_insert(now);
    }

    pub(crate) fn note_supervisor_backoff(&mut self, notice: Option<String>) {
        self.supervisor_notice = notice;
    }

    pub(crate) fn note_busy(&mut self, seconds: Option<u64>) {
        self.busy_seconds = seconds;
    }

    pub(crate) fn note_connected(&mut self) {
        self.busy_seconds = None;
        self.supervisor_notice = None;
        self.down_since = None;
    }

    pub(crate) fn banner(&self, socket: &Path) -> Option<String> {
        if let Some(seconds) = self.busy_seconds {
            return Some(format!("{}; retrying", daemon_busy_message(seconds)));
        }
        self.down_since?;
        if let Some(notice) = &self.supervisor_notice {
            return Some(notice.clone());
        }
        Some(format!("{}; retrying", daemon_unreachable_line(socket)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::Duration;

    fn socket() -> PathBuf {
        PathBuf::from("/nonexistent/seed-test/daemon.sock")
    }

    #[test]
    fn nothing_is_shown_before_a_failed_connection() {
        let recovery = DaemonRecovery::default();
        assert_eq!(recovery.banner(&socket()), None);
    }

    #[test]
    fn an_unreachable_daemon_is_one_line_that_names_the_socket() {
        let mut recovery = DaemonRecovery::default();
        recovery.note_unreachable(Instant::now());
        let banner = recovery.banner(&socket()).unwrap();
        assert_eq!(
            banner,
            "No daemon answers at /nonexistent/seed-test/daemon.sock; retrying"
        );
        assert!(!banner.contains('\n'));
    }

    #[test]
    fn the_banner_never_names_a_command_to_start_a_daemon() {
        let mut recovery = DaemonRecovery::default();
        let t0 = Instant::now();
        recovery.note_unreachable(t0);
        recovery.note_unreachable(t0 + Duration::from_secs(600));
        let banner = recovery.banner(&socket()).unwrap();
        for word in ["Start it with", "systemctl", "systemd-run", "auto-start"] {
            assert!(!banner.contains(word), "{banner}");
        }
    }

    #[test]
    fn a_supervisor_alarm_replaces_the_line_and_clears_on_reconnect() {
        let mut recovery = DaemonRecovery::default();
        recovery.note_unreachable(Instant::now());
        recovery.note_supervisor_backoff(Some("restart-loop alert".into()));
        assert_eq!(
            recovery.banner(&socket()).as_deref(),
            Some("restart-loop alert")
        );
        recovery.note_connected();
        assert_eq!(recovery.banner(&socket()), None);
    }

    #[test]
    fn a_busy_daemon_is_reported_as_busy_not_as_missing() {
        let mut recovery = DaemonRecovery::default();
        recovery.note_busy(Some(10));
        recovery.note_unreachable(Instant::now());
        assert_eq!(
            recovery.banner(&socket()).as_deref(),
            Some("Daemon busy (no reply in 10 s); retrying")
        );
        recovery.note_connected();
        assert_eq!(recovery.banner(&socket()), None);
    }

    #[test]
    fn reconnecting_clears_the_outage() {
        let mut recovery = DaemonRecovery::default();
        recovery.note_unreachable(Instant::now());
        assert!(recovery.banner(&socket()).is_some());
        recovery.note_connected();
        assert_eq!(recovery.banner(&socket()), None);
    }
}
