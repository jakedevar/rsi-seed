use std::path::Path;

use chrono::{SecondsFormat, Utc};
use rsi_common::provider_accounts::{
    AccountState, AddProviderAccountParams, LABEL_HINT, ProviderAccount,
    UpdateProviderAccountParams, valid_label,
};
use rsi_common::provider_login::PROVIDER_LOGIN_NAMES;
use rusqlite::{Connection, OptionalExtension, Row, Transaction, TransactionBehavior, params};
use uuid::Uuid;

use super::Store;
use crate::error::{DaemonError, Result};

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Nanos, true)
}

fn decode_account(row: &Row<'_>) -> rusqlite::Result<ProviderAccount> {
    let id: String = row.get(0)?;
    let state: String = row.get(6)?;
    Ok(ProviderAccount {
        id: Uuid::parse_str(&id).map_err(|_| rusqlite::Error::InvalidQuery)?,
        provider: row.get(1)?,
        label: row.get(2)?,
        ordinal: row.get(3)?,
        enabled: row.get(4)?,
        is_default: row.get(5)?,
        state: match state.as_str() {
            "logged_in" => AccountState::LoggedIn,
            "logged_out" => AccountState::LoggedOut,
            "revoked" => AccountState::Revoked,
            "mismatch" => AccountState::Mismatch,
            "unknown" => AccountState::Unknown,
            _ => return Err(rusqlite::Error::InvalidQuery),
        },
    })
}

fn load_account(conn: &Connection, id: Uuid) -> Result<ProviderAccount> {
    Ok(conn
        .query_row(
            "SELECT id, provider, label, ordinal, enabled, is_default, state
           FROM provider_accounts WHERE id = ?1 AND tombstoned_at IS NULL",
            [id.to_string()],
            decode_account,
        )
        .optional()?
        .ok_or_else(|| DaemonError::InvalidParam("Provider account is unavailable".into()))?)
}

fn validate_label(label: &str, is_default: bool) -> Result<()> {
    if !valid_label(label) {
        return Err(DaemonError::InvalidParam(LABEL_HINT.into()));
    }
    if !is_default && label.eq_ignore_ascii_case("default") {
        return Err(DaemonError::InvalidParam(
            "The default account label is reserved".into(),
        ));
    }
    Ok(())
}

fn check_account_slot(
    conn: &Connection,
    id: Uuid,
    provider: &str,
    label: &str,
    ordinal: i32,
) -> Result<()> {
    let (label_in_use, ordinal_in_use): (bool, bool) = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM provider_accounts
                         WHERE provider = ?1 AND id <> ?2 AND tombstoned_at IS NULL AND label = ?3),
                EXISTS (SELECT 1 FROM provider_accounts
                         WHERE provider = ?1 AND id <> ?2 AND tombstoned_at IS NULL AND ordinal = ?4)",
        params![provider, id.to_string(), label, ordinal],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if label_in_use {
        return Err(DaemonError::InvalidParam(
            "Provider account label is already in use".into(),
        ));
    }
    if ordinal_in_use {
        return Err(DaemonError::InvalidParam(
            "Provider account order is already in use".into(),
        ));
    }
    Ok(())
}

// Format: Unix path bytes, Windows UTF-16LE, UTF-8 elsewhere.
fn encode_absolute_home(path: &Path) -> Result<Vec<u8>> {
    if !path.is_absolute() {
        return Err(DaemonError::InvalidParam(
            "Provider account home requires an absolute path".into(),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Ok(path.as_os_str().as_bytes().to_vec())
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        Ok(path
            .as_os_str()
            .encode_wide()
            .flat_map(u16::to_le_bytes)
            .collect())
    }
    #[cfg(not(any(unix, windows)))]
    {
        path.to_str()
            .map(|path| path.as_bytes().to_vec())
            .ok_or_else(|| {
                DaemonError::InvalidParam(
                    "Provider account home requires a UTF-8 path on this platform".into(),
                )
            })
    }
}

fn private_account_parent(path: &Path) -> Result<()> {
    rsid_core::private_state::create_private_dir_all(path)?;
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.file_type().is_dir() {
        return Err(DaemonError::InvalidParam(
            "Provider account parent must be a directory".into(),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            return Err(DaemonError::InvalidParam(
                "Provider account parent must be private".into(),
            ));
        }
    }
    Ok(())
}

fn create_account_home(root: &Path, provider: &str, home: &Path) -> Result<()> {
    private_account_parent(root)?;
    private_account_parent(&root.join(provider))?;
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(rsid_core::private_state::PRIVATE_DIR_MODE);
    }
    builder.create(home)?;
    Ok(())
}

impl Store {
    pub fn adopt_default_provider_account(&self, provider: &str, home: &Path) -> Result<()> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let adopted: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM provider_accounts WHERE provider = ?1 AND is_default = 1)",
            [provider],
            |row| row.get(0),
        )?;
        if !adopted {
            tx.execute(
                "INSERT INTO provider_accounts
                 (id, provider, label, ordinal, home_dir, enabled, is_default, created_at, updated_at)
                 VALUES (?1, ?2, 'default', 0, ?3, 1, 1, ?4, ?4)",
                params![Uuid::new_v4().to_string(), provider, encode_absolute_home(home)?, now()],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn list_provider_accounts(&self) -> Result<Vec<ProviderAccount>> {
        let mut statement = self.conn.prepare(
            "SELECT id, provider, label, ordinal, enabled, is_default, state
               FROM provider_accounts WHERE tombstoned_at IS NULL
              ORDER BY provider, ordinal, id",
        )?;
        Ok(statement
            .query_map([], decode_account)?
            .collect::<rusqlite::Result<_>>()?)
    }

    pub fn add_provider_account(
        &self,
        request: AddProviderAccountParams,
        accounts_root: &Path,
    ) -> Result<ProviderAccount> {
        let AddProviderAccountParams { provider, label } = request;
        if !PROVIDER_LOGIN_NAMES.contains(&provider.as_str()) {
            return Err(DaemonError::InvalidParam("Unknown CLI provider".into()));
        }
        validate_label(&label, false)?;
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let ordinal: i64 = tx.query_row(
            "SELECT COALESCE(MAX(ordinal), 0) + 1 FROM provider_accounts
              WHERE provider = ?1 AND tombstoned_at IS NULL",
            [&provider],
            |row| row.get(0),
        )?;
        let ordinal = i32::try_from(ordinal)
            .map_err(|_| DaemonError::InvalidParam("Provider account order is full".into()))?;
        let id = Uuid::new_v4();
        check_account_slot(&tx, id, &provider, &label, ordinal)?;
        let home = accounts_root.join(&provider).join(id.to_string());
        tx.execute(
            "INSERT INTO provider_accounts
             (id, provider, label, ordinal, home_dir, enabled, is_default, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 1, 0, ?6, ?6)",
            params![
                id.to_string(),
                provider,
                label,
                ordinal,
                encode_absolute_home(&home)?,
                now()
            ],
        )?;
        let account = load_account(&tx, id)?;
        create_account_home(accounts_root, &provider, &home)?;
        if let Err(error) = tx.commit() {
            let _ = std::fs::remove_dir(&home);
            return Err(error.into());
        }
        Ok(account)
    }

    pub fn update_provider_account(
        &self,
        request: UpdateProviderAccountParams,
    ) -> Result<ProviderAccount> {
        let UpdateProviderAccountParams {
            account,
            label,
            ordinal,
            enabled,
        } = request;
        if label.is_none() && ordinal.is_none() && enabled.is_none() {
            return Err(DaemonError::InvalidParam(
                "Specify an account label, order or enabled state".into(),
            ));
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let old = load_account(&tx, account)?;
        let label = label.unwrap_or(old.label);
        let ordinal = ordinal.unwrap_or(old.ordinal);
        let enabled = enabled.unwrap_or(old.enabled);
        validate_label(&label, old.is_default)?;
        if ordinal < 0 {
            return Err(DaemonError::InvalidParam(
                "Provider account order must be nonnegative".into(),
            ));
        }
        if old.is_default && !enabled {
            return Err(DaemonError::InvalidParam(
                "The default CLI account must stay enabled".into(),
            ));
        }
        check_account_slot(&tx, account, &old.provider, &label, ordinal)?;
        tx.execute(
            "UPDATE provider_accounts SET label = ?2, ordinal = ?3, enabled = ?4, updated_at = ?5
              WHERE id = ?1 AND (label COLLATE BINARY <> ?2 OR ordinal <> ?3 OR enabled <> ?4)",
            params![account.to_string(), label, ordinal, enabled, now()],
        )?;
        let updated = load_account(&tx, account)?;
        tx.commit()?;
        Ok(updated)
    }

    pub fn remove_provider_account(&self, account: Uuid) -> Result<()> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let old = load_account(&tx, account)?;
        if old.is_default {
            return Err(DaemonError::InvalidParam(
                "The default CLI account cannot be removed".into(),
            ));
        }
        let account = account.to_string();
        let referenced: bool = tx.query_row(
            "SELECT EXISTS (
                SELECT 1 FROM session_account_bindings AS binding
                 WHERE binding.account_id = ?1 AND NOT EXISTS (
                    SELECT 1 FROM session_account_bindings AS newer
                     WHERE newer.session_id = binding.session_id AND newer.bound_at > binding.bound_at
                 )
             ) OR EXISTS (SELECT 1 FROM provider_account_pins WHERE account_id = ?1)",
            [&account],
            |row| row.get(0),
        )?;
        if referenced {
            return Err(DaemonError::InvalidParam(
                "Provider account has active bindings or pins".into(),
            ));
        }
        tx.execute(
            "UPDATE provider_accounts SET enabled = 0, tombstoned_at = ?2, updated_at = ?2 WHERE id = ?1",
            params![account, now()],
        )?;
        tx.commit()?;
        Ok(())
    }
}

#[cfg(all(
    test,
    any(not(feature = "test-shard-mode"), feature = "test-shard-store-01")
))]
mod tests;
