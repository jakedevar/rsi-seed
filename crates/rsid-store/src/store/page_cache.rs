use super::Store;
use crate::error::{DaemonError, Result};
use rusqlite::Connection;

pub const MAIN_CACHE_KIB: u32 = 512 * 1024;
pub const SECONDARY_WRITER_CACHE_KIB: u32 = 64 * 1024;
pub const READ_CONNECTION_CACHE_KIB: u32 = 64 * 1024;

pub(super) fn apply(conn: &Connection, kib: u32) -> Result<()> {
    conn.pragma_update(None, "cache_size", -i64::from(kib))
        .map_err(|error| DaemonError::Store(format!("set page cache size: {error}")))
}

impl Store {
    pub fn page_cache_kib(&self) -> Result<u32> {
        let raw: i64 = self
            .conn
            .pragma_query_value(None, "cache_size", |row| row.get(0))?;
        u32::try_from(-raw).map_err(|error| DaemonError::Store(format!("page cache size: {error}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "linux")]
    use rusqlite::OpenFlags;
    #[cfg(target_os = "linux")]
    use std::path::Path;

    #[cfg(target_os = "linux")]
    const ROWS: i64 = 100_000;
    #[cfg(target_os = "linux")]
    const SCAN: &str = "SELECT sum(length(payload)) FROM page_cache_rows";

    #[cfg(target_os = "linux")]
    fn seed(path: &Path) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA user_version=1;")
            .unwrap();
        conn.execute_batch("CREATE TABLE page_cache_rows(id INTEGER PRIMARY KEY, payload TEXT);")
            .unwrap();
        conn.execute_batch("BEGIN;").unwrap();
        let mut insert = conn
            .prepare("INSERT INTO page_cache_rows(payload) VALUES (?1)")
            .unwrap();
        let payload = "x".repeat(300);
        for _ in 0..ROWS {
            insert.execute([&payload]).unwrap();
        }
        drop(insert);
        conn.execute_batch("COMMIT;").unwrap();
    }

    #[cfg(target_os = "linux")]
    fn thread_read_calls() -> u64 {
        let io = std::fs::read_to_string("/proc/thread-self/io").expect("thread io accounting");
        io.lines()
            .find_map(|line| line.strip_prefix("syscr: "))
            .and_then(|value| value.trim().parse().ok())
            .expect("syscr line")
    }

    #[cfg(target_os = "linux")]
    fn scan_read_calls(conn: &Connection) -> u64 {
        let before = thread_read_calls();
        let total: i64 = conn.query_row(SCAN, [], |row| row.get(0)).unwrap();
        assert_eq!(total, ROWS * 300);
        thread_read_calls() - before
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn every_kind_of_connection_reads_its_configured_cache_back() {
        assert!(
            MAIN_CACHE_KIB + 3 * SECONDARY_WRITER_CACHE_KIB + 4 * READ_CONNECTION_CACHE_KIB
                <= 1536 * 1024
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seed.db");
        let main = Store::open(&path).unwrap();
        assert_eq!(main.page_cache_kib().unwrap(), MAIN_CACHE_KIB);
        let secondary = Store::open_with_cache_kib(&path, SECONDARY_WRITER_CACHE_KIB).unwrap();
        assert_eq!(
            secondary.page_cache_kib().unwrap(),
            SECONDARY_WRITER_CACHE_KIB
        );
        let observer = Store::open_read_only_observer(&path).unwrap();
        assert_eq!(
            observer.page_cache_kib().unwrap(),
            READ_CONNECTION_CACHE_KIB
        );
        drop(main);
        let recovery = Store::open_existing_recovery(&path, true).unwrap();
        assert_eq!(
            recovery.page_cache_kib().unwrap(),
            READ_CONNECTION_CACHE_KIB
        );
    }

    #[cfg(target_os = "linux")]
    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn a_second_identical_pass_on_an_unchanged_database_makes_almost_no_reads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seed.db");
        seed(&path);

        let observer = Store::open_read_only_observer(&path).unwrap();
        let first = scan_read_calls(&observer.conn);
        let second = scan_read_calls(&observer.conn);
        assert!(first > 1_000, "first pass read calls: {first}");
        assert!(second * 100 <= first, "first {first}, second {second}");

        let default = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .unwrap();
        scan_read_calls(&default);
        let default_second = scan_read_calls(&default);
        assert!(
            default_second * 2 > first,
            "default {default_second}, first {first}"
        );
    }
}
