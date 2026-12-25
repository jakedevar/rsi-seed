const OPERATOR_MESSAGE_ORIGINAL_TARGET_COLUMN: &str =
    "TEXT CHECK(original_session_id IS NULL OR rsi_uuid_is_canonical(original_session_id))";

const OPERATOR_MESSAGE_HOLD_REASON_COLUMN: &str =
    "TEXT CHECK(hold_reason IS NULL OR length(hold_reason) BETWEEN 1 AND 256)";

const OPERATOR_MESSAGE_HOLD_SINCE_COLUMN: &str =
    "TEXT CHECK(hold_since IS NULL OR rsi_rfc3339_nanos_is_canonical(hold_since))";

// #9439: no foreign key to operator_messages: the V224 rebuild renames that table on a replay, which would repoint the key.
const OPERATOR_MESSAGE_REBINDS_TABLE: &str = "CREATE TABLE IF NOT EXISTS operator_message_rebinds (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    message_id TEXT NOT NULL CHECK(rsi_uuid_is_canonical(message_id)),
    from_session_id TEXT NOT NULL CHECK(rsi_uuid_is_canonical(from_session_id)),
    to_session_id TEXT NOT NULL CHECK(rsi_uuid_is_canonical(to_session_id)),
    reason TEXT NOT NULL CHECK(length(reason) BETWEEN 1 AND 256),
    at TEXT NOT NULL CHECK(rsi_rfc3339_nanos_is_canonical(at))
);
CREATE INDEX IF NOT EXISTS operator_message_rebinds_message
    ON operator_message_rebinds(message_id, id);";

impl Store {
    fn migrate_v238(&self, version: i32) -> Result<()> {
        if version < 238 {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            add_column_if_not_exists_tx(
                &tx,
                "operator_messages",
                "original_session_id",
                OPERATOR_MESSAGE_ORIGINAL_TARGET_COLUMN,
            )?;
            add_column_if_not_exists_tx(
                &tx,
                "operator_messages",
                "hold_reason",
                OPERATOR_MESSAGE_HOLD_REASON_COLUMN,
            )?;
            add_column_if_not_exists_tx(
                &tx,
                "operator_messages",
                "hold_since",
                OPERATOR_MESSAGE_HOLD_SINCE_COLUMN,
            )?;
            tx.execute_batch(OPERATOR_MESSAGE_REBINDS_TABLE)?;
            tx.pragma_update(None, "user_version", 238)?;
            tx.commit()?;
        }
        Ok(())
    }
}
