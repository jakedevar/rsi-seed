use super::*;
use std::collections::BTreeSet;

/// T8a: `event.rs` decodes no chord outside these tables.
#[test]
fn event_rs_has_no_untabled_chords() {
    let source = include_str!("../event.rs");
    let production = source
        .split("#[cfg(test)]\nmod tests {")
        .next()
        .expect("event.rs has production code");
    let offending: Vec<&str> = production
        .lines()
        .filter(|line| line.contains("KeyCode::"))
        .collect();
    assert_eq!(offending, Vec::<&str>::new());
}

/// T8b: each dispatch table's (chord, context, effect) rows equal the
/// manual's raw-key table for it.
#[test]
fn key_table_triples_match_manual() {
    let manual = crate::manual::model::build_manual();
    let rendered = manual.region_tables("raw");
    assert_eq!(
        rendered.len(),
        KEY_TABLES.len(),
        "one manual table per key table"
    );
    for (table, manual_table) in KEY_TABLES.iter().zip(rendered) {
        let expected: BTreeSet<(String, String, String)> = (table.rows)()
            .into_iter()
            .map(|row| {
                (
                    crate::manual::model::code(&row.chord),
                    row.context.to_string(),
                    row.effect.to_string(),
                )
            })
            .collect();
        let actual: BTreeSet<(String, String, String)> = manual_table
            .rows
            .iter()
            .map(|row| (row[0].clone(), row[1].clone(), row[2].clone()))
            .collect();
        assert_eq!(actual, expected, "manual rows of {}", table.id);
    }
}
