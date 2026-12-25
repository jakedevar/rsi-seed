use super::*;

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
fn extra(root: &Path, store: &Store, label: &str) -> Result<ProviderAccount> {
    store.add_provider_account(
        AddProviderAccountParams {
            provider: "claude".into(),
            label: label.into(),
        },
        root,
    )
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn provider_account_migration_teardown_and_replay_preserve_predecessor_rows() {
    let directory = crate::test_support::disk_backed_tempdir("provider-account-migration");
    let path = directory.path().join("registry.db");
    let store = Store::open_test_fixture(&path).unwrap();
    store
        .set_daemon_setting("codex_billing_mode", "metered_api")
        .unwrap();
    let session = crate::test_support::test_session(Uuid::new_v4(), directory.path().to_path_buf());
    store.insert_session(&session).unwrap();
    let version = crate::store::tests::PROVIDER_ACCOUNT_MIGRATION_VERSION;
    crate::store::tests::rewind_post_v121_tail_to(&store.conn, version - 1);
    let prior_catalog = crate::store::catalog_sql_by_name(&store.conn);
    assert_eq!(
        store
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get::<_, i32>(0))
            .unwrap(),
        version - 1
    );
    assert_eq!(store.conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE tbl_name IN ('provider_accounts', 'session_account_bindings', 'provider_account_pins')",
        [],
        |row| row.get::<_, i32>(0),
    ).unwrap(), 0);
    drop(store);

    let store = Store::open(&path).unwrap();
    assert_eq!(
        store
            .conn
            .query_row("PRAGMA user_version", [], |row| row.get::<_, i32>(0))
            .unwrap(),
        crate::store::LATEST_SCHEMA_VERSION
    );
    assert_eq!(
        store
            .get_daemon_setting("codex_billing_mode")
            .unwrap()
            .as_deref(),
        Some("metered_api")
    );
    assert_eq!(
        store.get_session(session.id).unwrap().unwrap().provider,
        session.provider
    );
    assert_eq!(
        store.session_billing_mode(&session).unwrap().as_str(),
        "metered_api"
    );
    crate::store::assert_catalog_preserved_across_replay(&prior_catalog, &store.conn, version - 1);
    crate::store::tests::assert_post_v77_chain_replayed(&store.conn);
    let claude = directory.path().join("claude-existing");
    let codex = directory.path().join("codex-existing");
    std::fs::create_dir(&claude).unwrap();
    let fixture = claude.join(".credentials.json");
    std::fs::write(&fixture, "{}").unwrap();
    store
        .adopt_default_provider_account("claude", &claude)
        .unwrap();
    store
        .adopt_default_provider_account("codex", &codex)
        .unwrap();
    let mut adopted = store.list_provider_accounts().unwrap();
    assert_eq!(
        adopted
            .iter()
            .map(|account| (
                account.provider.as_str(),
                account.is_default,
                account.enabled
            ))
            .collect::<Vec<_>>(),
        [("claude", true, true), ("codex", true, true)]
    );
    let homes: Vec<Vec<u8>> = store
        .conn
        .prepare("SELECT home_dir FROM provider_accounts ORDER BY provider")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        homes,
        [
            encode_absolute_home(&claude).unwrap(),
            encode_absolute_home(&codex).unwrap()
        ]
    );
    adopted[0] = store
        .update_provider_account(UpdateProviderAccountParams {
            account: adopted[0].id,
            label: Some("primary".into()),
            ..Default::default()
        })
        .unwrap();
    let catalog = crate::store::catalog_sql_by_name(&store.conn);
    store
        .conn
        .pragma_update(None, "user_version", version - 1)
        .unwrap();
    drop(store);

    let store = Store::open(&path).unwrap();
    store
        .adopt_default_provider_account("claude", &codex)
        .unwrap();
    store
        .adopt_default_provider_account("codex", &claude)
        .unwrap();
    assert_eq!(store.list_provider_accounts().unwrap(), adopted);
    assert_eq!(crate::store::catalog_sql_by_name(&store.conn), catalog);
    assert_eq!(std::fs::read_to_string(fixture).unwrap(), "{}");
    assert!(!codex.exists());
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn registry_edits_validate_metadata_and_tombstones_keep_the_home() {
    let directory = crate::test_support::disk_backed_tempdir("provider-account-registry");
    let root = directory.path().join("accounts");
    let store = Store::open_in_memory().unwrap();
    store
        .adopt_default_provider_account("claude", &directory.path().join("claude"))
        .unwrap();
    store
        .adopt_default_provider_account("codex", &directory.path().join("codex"))
        .unwrap();
    let default = store.list_provider_accounts().unwrap().remove(0);
    assert!(extra(&root, &store, "DeFaUlT").is_err());
    assert!(extra(&root, &store, "fake@example.test").is_err());
    assert!(!root.exists());
    let account = extra(&root, &store, "work").unwrap();
    let home = root.join("claude").join(account.id.to_string());
    assert_eq!(std::fs::read_dir(&home).unwrap().count(), 0);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&home).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
    assert!(extra(&root, &store, "WORK").is_err());
    assert!(
        store
            .update_provider_account(UpdateProviderAccountParams {
                account: account.id,
                ordinal: Some(-1),
                ..Default::default()
            })
            .is_err()
    );
    assert!(
        store
            .update_provider_account(UpdateProviderAccountParams {
                account: account.id,
                ordinal: Some(default.ordinal),
                ..Default::default()
            })
            .is_err()
    );
    assert!(
        store
            .update_provider_account(UpdateProviderAccountParams {
                account: default.id,
                enabled: Some(false),
                ..Default::default()
            })
            .is_err()
    );
    assert!(store.remove_provider_account(default.id).is_err());
    let account = store
        .update_provider_account(UpdateProviderAccountParams {
            account: account.id,
            label: Some("WORK".into()),
            ordinal: Some(4),
            enabled: Some(false),
        })
        .unwrap();
    assert_eq!(
        (&*account.label, account.ordinal, account.enabled),
        ("WORK", 4, false)
    );
    let pin = Uuid::new_v4().to_string();
    store.conn.execute(
        "INSERT INTO provider_account_pins (scope_kind, scope_id, provider, account_id) VALUES ('project', ?1, 'claude', ?2)",
        params![pin, account.id.to_string()],
    ).unwrap();
    assert!(store.remove_provider_account(account.id).is_err());
    store
        .conn
        .execute(
            "DELETE FROM provider_account_pins WHERE scope_id = ?1",
            [pin],
        )
        .unwrap();
    store.remove_provider_account(account.id).unwrap();
    assert_eq!(std::fs::read_dir(home).unwrap().count(), 0);
    let tombstone: (bool, bool) = store
        .conn
        .query_row(
            "SELECT enabled, tombstoned_at IS NOT NULL FROM provider_accounts WHERE id = ?1",
            [account.id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(tombstone, (false, true));
    let replacement = extra(&root, &store, "WORK").unwrap();
    assert_ne!(replacement.id, account.id);
    assert_eq!(store.list_provider_accounts().unwrap().len(), 3);
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn failed_home_creation_leaves_the_registry_retryable() {
    let directory = crate::test_support::disk_backed_tempdir("provider-account-home");
    let root = directory.path().join("accounts");
    let store = Store::open_in_memory().unwrap();
    std::fs::write(&root, "").unwrap();
    assert!(extra(&root, &store, "work").is_err());
    assert_eq!(store.list_provider_accounts().unwrap().len(), 0);
    std::fs::remove_file(&root).unwrap();
    let account = extra(&root, &store, "work").unwrap();
    assert_eq!(store.list_provider_accounts().unwrap(), [account]);
}

#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
#[test]
fn current_session_binding_blocks_removal_until_a_newer_binding_exists() {
    let directory = crate::test_support::disk_backed_tempdir("provider-account-bound");
    let store = Store::open_in_memory().unwrap();
    store
        .adopt_default_provider_account("claude", &directory.path().join("claude"))
        .unwrap();
    let default = store.list_provider_accounts().unwrap().remove(0);
    let account = extra(&directory.path().join("accounts"), &store, "work").unwrap();
    let mut session =
        crate::test_support::test_session(Uuid::new_v4(), directory.path().to_path_buf());
    session.provider = rsi_common::types::SessionProvider::Claude;
    store.insert_session(&session).unwrap();
    for (id, when) in [
        (account.id, "2026-10-01T00:00:00.000000000Z"),
        (default.id, "2026-10-02T00:00:00.000000000Z"),
    ] {
        store.conn.execute(
            "INSERT INTO session_account_bindings (session_id, account_id, bound_at, reason) VALUES (?1, ?2, ?3, 'launch')",
            params![session.id.to_string(), id.to_string(), when],
        ).unwrap();
        if id == account.id {
            assert!(store.remove_provider_account(account.id).is_err());
        }
    }
    store.remove_provider_account(account.id).unwrap();
    assert_eq!(
        store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM session_account_bindings WHERE session_id = ?1",
                [session.id.to_string()],
                |row| row.get::<_, usize>(0),
            )
            .unwrap(),
        2
    );
}
