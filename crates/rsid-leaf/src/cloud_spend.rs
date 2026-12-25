//! Remote-gate spend view and caps mirror (Issue #1036).
//!
//! The caps live in daemon settings (`cloud_spend_stop_line_usd`,
//! `cloud_spend_daily_cap_usd`). This module mirrors them into
//! `<cloud dir>/spend-caps.json`, which `rsi-cloud spend` reads on
//! every remote run, and builds the read-only report behind the operator-only
//! `GetCloudSpend` RPC from the ledger `<cloud dir>/spend.md`.
//!
//! Linearization point (#4281): the exclusive lock on
//! `<cloud dir>/spend.md.lock` ([`LEDGER_LOCK_FILE_NAME`]). The host's
//! `rsi-cloud spend reserve` holds it while it reads the ledger and the caps
//! file, decides and appends its reservation; rsid holds it ([`CapsPublication`])
//! around every write of the caps file and every move of the live caps that
//! file mirrors (the settings handler, the cloud QA dispatch, the startup
//! mirror). A reservation therefore takes effect at its append, wholly before
//! a caps change (an existing reservation, counted from then on) or wholly
//! after it (judged against the changed caps). It is a file lock, so it
//! serializes the daemon's own threads as well as the host process: each
//! holder opens the lock file itself.

use rsi_common::cloud_spend::{
    CAPS_FILE_NAME, CloudSpendCaps, CloudSpendReport, LEDGER_FILE_NAME, LEDGER_LOCK_FILE_NAME,
    build_report, caps_file_json,
};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How long a caps publication waits for the ledger lock before it refuses.
/// The host holds the lock only to read, decide and append one line.
pub const CAPS_LOCK_WAIT: Duration = Duration::from_secs(10);

/// Between two attempts at the ledger lock.
const CAPS_LOCK_POLL: Duration = Duration::from_millis(10);

/// `$SEED_CLOUD_DIR`, else `~/.rsi-seed/cloud` (the directory the gate scripts use).
pub fn default_cloud_dir() -> PathBuf {
    match rsi_common::identity::env_var_os("SEED_CLOUD_DIR") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => rsi_common::identity::data_path("cloud", "cloud"),
    }
}

/// Atomically write the caps file the gate scripts read. A production writer
/// holds a [`CapsPublication`] ([`CapsPublication::write`]); this bare form
/// is for fixtures.
pub fn write_caps_file(cloud_dir: &Path, caps: &CloudSpendCaps) -> std::io::Result<()> {
    std::fs::create_dir_all(cloud_dir)?;
    let mut temporary = tempfile::NamedTempFile::new_in(cloud_dir)?;
    temporary.write_all(caps_file_json(caps).as_bytes())?;
    temporary.as_file().sync_all()?;
    temporary
        .persist(cloud_dir.join(CAPS_FILE_NAME))
        .map_err(|error| error.error)?;
    Ok(())
}

/// The ledger lock held for a caps publication (#4281): the linearization
/// point in the module docs. Released when dropped. Never wait for anything
/// else while holding it.
#[must_use = "the caps publication is serialized only while this is held"]
pub struct CapsPublication {
    cloud_dir: PathBuf,
    _lock: std::fs::File,
}

impl CapsPublication {
    /// Write the caps file under this lock (atomically: temporary file and
    /// rename).
    pub fn write(&self, caps: &CloudSpendCaps) -> std::io::Result<()> {
        write_caps_file(&self.cloud_dir, caps)
    }
}

fn open_ledger_lock(cloud_dir: &Path) -> std::io::Result<std::fs::File> {
    std::fs::create_dir_all(cloud_dir)?;
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(cloud_dir.join(LEDGER_LOCK_FILE_NAME))
}

/// One attempt on an open lock file: `Ok(false)` while another holder has it.
fn attempt(file: &std::fs::File) -> std::io::Result<bool> {
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(std::fs::TryLockError::WouldBlock) => Ok(false),
        Err(std::fs::TryLockError::Error(error)) => Err(error),
    }
}

fn held(cloud_dir: &Path, file: std::fs::File) -> CapsPublication {
    CapsPublication {
        cloud_dir: cloud_dir.to_path_buf(),
        _lock: file,
    }
}

fn lock_refusal(error: &std::io::Error) -> String {
    format!("could not lock {LEDGER_LOCK_FILE_NAME}: {error}")
}

fn lock_timeout(wait: Duration) -> String {
    format!(
        "{LEDGER_LOCK_FILE_NAME} stayed held for {}ms",
        wait.as_millis()
    )
}

/// One attempt at the ledger lock without waiting: `Ok(None)` while another
/// holder (the host's reservation, another daemon thread) has it.
pub fn try_lock_caps_publication(cloud_dir: &Path) -> std::io::Result<Option<CapsPublication>> {
    let file = open_ledger_lock(cloud_dir)?;
    Ok(attempt(&file)?.then(|| held(cloud_dir, file)))
}

/// Take the ledger lock, waiting at most `wait` (a blocking thread: the
/// dispatch's `spawn_blocking`, startup). A lock still held after `wait`, or a
/// lock file that cannot be opened, is `Err`: the caller refuses.
pub fn lock_caps_publication(cloud_dir: &Path, wait: Duration) -> Result<CapsPublication, String> {
    let deadline = Instant::now() + wait;
    let file = open_ledger_lock(cloud_dir).map_err(|error| lock_refusal(&error))?;
    loop {
        match attempt(&file) {
            Ok(true) => return Ok(held(cloud_dir, file)),
            Ok(false) if Instant::now() < deadline => std::thread::sleep(CAPS_LOCK_POLL),
            Ok(false) => return Err(lock_timeout(wait)),
            Err(error) => return Err(lock_refusal(&error)),
        }
    }
}

/// [`lock_caps_publication`] for an async caller (the settings handler): it
/// sleeps on the runtime between attempts instead of blocking a worker.
pub async fn lock_caps_publication_async(
    cloud_dir: &Path,
    wait: Duration,
) -> Result<CapsPublication, String> {
    let deadline = Instant::now() + wait;
    let file = open_ledger_lock(cloud_dir).map_err(|error| lock_refusal(&error))?;
    loop {
        match attempt(&file) {
            Ok(true) => return Ok(held(cloud_dir, file)),
            Ok(false) if Instant::now() < deadline => tokio::time::sleep(CAPS_LOCK_POLL).await,
            Ok(false) => return Err(lock_timeout(wait)),
            Err(error) => return Err(lock_refusal(&error)),
        }
    }
}

/// Publish the operator's live caps for a cloud dispatch (#4281): under the
/// ledger lock, read `current` (the live settings), write them to the caps
/// file atomically (temporary file and rename) and read the file back.
/// `Ok` is the caps the file now holds, exactly the live settings; a lock
/// that stays held, a failed write or a read-back that differs is `Err`, and
/// the dispatch refuses.
pub fn publish_caps(
    cloud_dir: &Path,
    current: impl FnOnce() -> CloudSpendCaps,
) -> Result<CloudSpendCaps, String> {
    publish_caps_within(cloud_dir, CAPS_LOCK_WAIT, current)
}

/// [`publish_caps`] waiting at most `wait` for the ledger lock.
pub fn publish_caps_within(
    cloud_dir: &Path,
    wait: Duration,
    current: impl FnOnce() -> CloudSpendCaps,
) -> Result<CloudSpendCaps, String> {
    let publishing = lock_caps_publication(cloud_dir, wait)?;
    let caps = current();
    publishing
        .write(&caps)
        .map_err(|error| format!("could not write {CAPS_FILE_NAME}: {error}"))?;
    let path = cloud_dir.join(CAPS_FILE_NAME);
    let text = std::fs::read_to_string(&path)
        .map_err(|error| format!("could not read back {CAPS_FILE_NAME}: {error}"))?;
    let written: CloudSpendCaps = serde_json::from_str(&text)
        .map_err(|error| format!("{CAPS_FILE_NAME} read back unreadable: {error}"))?;
    if written != caps {
        return Err(format!(
            "{CAPS_FILE_NAME} read back stop ${} day ${}, not the settings' stop ${} day ${}",
            written.stop_line_usd, written.daily_cap_usd, caps.stop_line_usd, caps.daily_cap_usd
        ));
    }
    Ok(caps)
}

/// The spend report for the operator's current caps and the given UTC day.
pub fn report(
    cloud_dir: &Path,
    caps: &CloudSpendCaps,
    today: chrono::NaiveDate,
) -> CloudSpendReport {
    let ledger = std::fs::read_to_string(cloud_dir.join(LEDGER_FILE_NAME)).ok();
    build_report(ledger.as_deref(), caps, today)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caps_file_mirrors_the_settings_and_report_reads_the_ledger() {
        let dir = tempfile::tempdir().unwrap();
        let caps = CloudSpendCaps {
            stop_line_usd: 120,
            daily_cap_usd: 8,
        };
        write_caps_file(dir.path(), &caps).unwrap();
        let written: CloudSpendCaps = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join(CAPS_FILE_NAME)).unwrap(),
        )
        .unwrap();
        assert_eq!(written, caps);
        std::fs::write(
            dir.path().join(LEDGER_FILE_NAME),
            "Operator grant: $100\nStop and report by $90 cumulative\n\
             Gate window i-a: stop 2026-09-29T19:23:23Z, est compute $2.00 at $1.78/h\n",
        )
        .unwrap();
        let today = chrono::NaiveDate::from_ymd_opt(2026, 9, 29).unwrap();
        let report = report(dir.path(), &written, today);
        assert!(report.ledger_found);
        assert_eq!(report.today_usd, 2.0);
        assert_eq!((report.stop_line_usd, report.daily_cap_usd), (120, 8));
    }

    /// #4281: a dispatch publishes the live caps and reads them back; a
    /// failed write refuses and leaves no caps claimed.
    #[test]
    fn publish_caps_writes_the_live_caps_and_refuses_a_failed_write_4281() {
        let dir = tempfile::tempdir().unwrap();
        write_caps_file(
            dir.path(),
            &CloudSpendCaps {
                stop_line_usd: 400,
                daily_cap_usd: 190,
            },
        )
        .unwrap();
        let live = CloudSpendCaps {
            stop_line_usd: 200,
            daily_cap_usd: 0,
        };
        assert_eq!(publish_caps(dir.path(), || live.clone()), Ok(live.clone()));
        let written: CloudSpendCaps = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join(CAPS_FILE_NAME)).unwrap(),
        )
        .unwrap();
        assert_eq!(written, live, "the stale higher file was replaced");
        // A caps path the rename cannot replace (a directory) fails the write.
        let blocked = tempfile::tempdir().unwrap();
        std::fs::create_dir(blocked.path().join(CAPS_FILE_NAME)).unwrap();
        let refused = publish_caps(blocked.path(), || live.clone()).unwrap_err();
        assert!(refused.contains("could not write"), "{refused}");
    }

    /// #4281: a publication holds `<cloud dir>/spend.md.lock`, the lock the
    /// host's reservation takes; while anyone holds it a publication waits
    /// and then refuses, writing nothing, and it publishes once it is free.
    #[test]
    fn a_publication_holds_the_ledger_lock_and_refuses_while_another_holds_it_4281() {
        let dir = tempfile::tempdir().unwrap();
        let before = CloudSpendCaps {
            stop_line_usd: 200,
            daily_cap_usd: 25,
        };
        write_caps_file(dir.path(), &before).unwrap();
        let publishing = try_lock_caps_publication(dir.path())
            .unwrap()
            .expect("the ledger lock is free");
        // The host's lock: the same file, opened on its own, as
        // `rsi-cloud spend reserve` does.
        let host = std::fs::OpenOptions::new()
            .append(true)
            .open(dir.path().join(LEDGER_LOCK_FILE_NAME))
            .expect("the publication created the ledger lock file");
        assert!(
            matches!(host.try_lock(), Err(std::fs::TryLockError::WouldBlock)),
            "a held publication excludes the host's reservation"
        );
        assert!(try_lock_caps_publication(dir.path()).unwrap().is_none());
        let lowered = CloudSpendCaps {
            stop_line_usd: 200,
            daily_cap_usd: 0,
        };
        let refused = publish_caps_within(dir.path(), Duration::ZERO, || lowered.clone())
            .expect_err("a held ledger lock refuses the publication");
        assert!(refused.contains("stayed held"), "{refused}");
        let unchanged: CloudSpendCaps = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join(CAPS_FILE_NAME)).unwrap(),
        )
        .unwrap();
        assert_eq!(unchanged, before, "a refused publication writes nothing");
        drop(publishing);
        host.try_lock()
            .expect("a dropped publication frees the lock");
        host.unlock().unwrap();
        assert_eq!(
            publish_caps_within(dir.path(), Duration::ZERO, || lowered.clone()),
            Ok(lowered)
        );
    }

    #[test]
    fn missing_ledger_reports_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let caps = CloudSpendCaps {
            stop_line_usd: 90,
            daily_cap_usd: 15,
        };
        let today = chrono::NaiveDate::from_ymd_opt(2026, 9, 29).unwrap();
        assert!(!report(dir.path(), &caps, today).ledger_found);
    }
}
