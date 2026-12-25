//! Cleanup for legacy SQLite workflow-cache rows.

use anyhow::Result;
use rusqlite::Connection;

/// Clear all cache entries.
pub fn clear_cache(conn: &Connection) -> Result<()> {
    conn.execute("DELETE FROM graph_cache", [])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
    #[test]
    fn clear_cache_removes_all_entries() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE graph_cache (key_string TEXT PRIMARY KEY);
             INSERT INTO graph_cache (key_string) VALUES ('a'), ('b');",
        )
        .unwrap();

        clear_cache(&conn).unwrap();

        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM graph_cache", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0);
    }
}
