use rusqlite::Connection;

fn text(conn: &Connection, sql: &str) -> Option<String> {
    conn.query_row(sql, [], |row| row.get(0)).unwrap()
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn bundled_sqlite_is_3_54_1() {
    assert_eq!(rusqlite::version(), "3.54.1");
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn real_to_text_keeps_seventeen_digits_and_shortest_round_trip() {
    let conn = Connection::open_in_memory().unwrap();
    assert_eq!(
        text(&conn, "SELECT CAST(0.1 + 0.2 AS TEXT)").as_deref(),
        Some("0.30000000000000004")
    );
    assert_eq!(
        text(&conn, "SELECT CAST(49.47 AS TEXT)").as_deref(),
        Some("49.47")
    );
    assert_eq!(text(&conn, "SELECT 1.5 || ''").as_deref(), Some("1.5"));
    assert_eq!(
        text(&conn, "SELECT json_object('usd', 0.1 + 0.2, 'rate', 0.25)").as_deref(),
        Some(r#"{"usd":0.30000000000000004,"rate":0.25}"#)
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn json_and_aggregate_results_follow_the_bundled_release_notes() {
    let conn = Connection::open_in_memory().unwrap();
    assert_eq!(
        text(&conn, "SELECT CAST('[1,2,3]' ->> -1 AS TEXT)").as_deref(),
        Some("3")
    );
    assert_eq!(
        text(&conn, "SELECT group_concat(x) FROM (SELECT '' AS x)").as_deref(),
        Some("")
    );
    assert_eq!(
        text(
            &conn,
            "SELECT json_group_object(k, v) FROM (SELECT NULL AS k, 1 AS v UNION ALL SELECT 'a', 2)"
        )
        .as_deref(),
        Some(r#"{"a":2}"#)
    );
    assert_eq!(
        text(&conn, "SELECT concat_ws(',', 'a', '', 'b')").as_deref(),
        Some("a,,b")
    );
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn single_statement_calls_refuse_extra_or_empty_sql_and_batches_accept_it() {
    let conn = Connection::open_in_memory().unwrap();
    assert!(matches!(
        conn.execute("CREATE TABLE a(x); CREATE TABLE b(x)", []),
        Err(rusqlite::Error::MultipleStatement)
    ));
    assert!(matches!(conn.prepare(""), Err(rusqlite::Error::Empty)));
    assert!(matches!(
        conn.prepare("-- only"),
        Err(rusqlite::Error::Empty)
    ));
    conn.execute("CREATE TABLE a(x); -- trailing", []).unwrap();
    conn.execute_batch("").unwrap();
    conn.execute_batch("CREATE TABLE b(x); CREATE TABLE c(x); -- done")
        .unwrap();
    let tables: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_schema WHERE type = 'table'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(tables, 3);
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-04"))]
#[test]
fn unsigned_integers_bind_and_read_fallibly_as_before() {
    let conn = Connection::open_in_memory().unwrap();
    let small: u64 = conn
        .query_row("SELECT ?1", [7_u64], |row| row.get(0))
        .unwrap();
    assert_eq!(small, 7);
    assert!(matches!(
        conn.query_row("SELECT ?1", [u64::MAX], |row| row.get::<_, i64>(0)),
        Err(rusqlite::Error::ToSqlConversionFailure(_))
    ));
    assert!(matches!(
        conn.query_row("SELECT -1", [], |row| row.get::<_, u64>(0)),
        Err(rusqlite::Error::IntegralValueOutOfRange(0, -1))
    ));
}
