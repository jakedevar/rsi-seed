//! Regression for #373 and #5979: the generated `store_migrations.rs` must not
//! depend on where the checkout or the target directory sits. A target seeded
//! from another sandbox or relocated outside the checkout reuses the build
//! script's output, so any path in it would dangle.

#[allow(dead_code)]
#[path = "../migration_source.rs"]
mod migration_source;

use std::fs;
use std::path::Path;

fn seed_migrations(directory: &Path) {
    fs::create_dir_all(directory).unwrap();
    fs::write(
        directory.join("v000.rs"),
        "impl Store { fn migrate_v000(&self, _v: i32) -> Result<()> { Ok(()) } }\n",
    )
    .unwrap();
    // No trailing newline: the renderer must still start the next file on its own line.
    fs::write(
        directory.join("v001.rs"),
        "impl Store { fn migrate_v001(&self, _v: i32) -> Result<()> { Ok(()) } }",
    )
    .unwrap();
    fs::write(directory.join("support.rs"), "// not a migration\n").unwrap();
}

#[test]
fn rendered_source_embeds_every_migration_and_no_path() {
    let temp = tempfile::tempdir().unwrap();
    let directory = temp.path().join("checkout/src/store/migrations");
    seed_migrations(&directory);

    let source = migration_source::render(&directory).unwrap();

    assert!(source.contains("pub const LATEST_SCHEMA_VERSION: i32 = 1;"));
    assert!(source.contains("fn migrate_v000("));
    assert!(source.contains("fn migrate_v001("));
    assert!(!source.contains("// not a migration"));
    assert!(source.contains("    (0, Store::migrate_v000),\n    (1, Store::migrate_v001),\n"));
    assert!(!source.contains("include!"));
    assert!(!source.contains(&*directory.to_string_lossy()));
    assert!(!source.contains(".."));
}

#[test]
fn rendered_source_is_identical_across_checkout_locations() {
    let temp = tempfile::tempdir().unwrap();
    let first = temp.path().join("one/crates/rsid-store/migrations");
    let second = temp.path().join("elsewhere/deeper/still/migrations");
    seed_migrations(&first);
    seed_migrations(&second);

    assert_eq!(
        migration_source::render(&first).unwrap(),
        migration_source::render(&second).unwrap()
    );
}

#[test]
fn render_requires_a_v000_start_and_canonical_names() {
    let temp = tempfile::tempdir().unwrap();
    let missing_start = temp.path().join("missing_start");
    fs::create_dir_all(&missing_start).unwrap();
    fs::write(missing_start.join("v001.rs"), "").unwrap();
    assert!(migration_source::render(&missing_start).is_err());

    let misnamed = temp.path().join("misnamed");
    seed_migrations(&misnamed);
    fs::write(misnamed.join("v2.rs"), "").unwrap();
    assert!(migration_source::render(&misnamed).is_err());
}
