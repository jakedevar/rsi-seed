// rsi-migration: additive
// Manager succession settlement asks whether ANY operator-attested absence
// audit lists the candidate among `$.sessions` (v2 multi-session evidence
// included), which V199's v4 single-session index cannot answer. An index
// entry addresses one row, never one array element, so materialize the
// membership instead: the source view is the settlement reader's former
// json_each predicate verbatim (text members only: the reader binds a text
// session id, and SQLite never equates a text with a non-text value). One
// backfill reads existing history once; the triggers then recompute an audit's
// members inside the same statement as every insert, upsert, replace, update
// or delete, so no writer can skip them. No audit row changes. The trigger
// SELECTs are DISTINCT: an UPSERT's OR ABORT overrides their OR IGNORE (#6131).
// Replay-safe over a rewound user_version (#6132): members are kept, while the
// view and triggers are dropped and recreated so a replay installs these bodies.
impl Store {
    fn migrate_v200(&self, version: i32) -> Result<()> {
        if version < 200 {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            tx.execute_batch(
                "DROP TRIGGER IF EXISTS recovery_attestation_members_insert;
                 DROP TRIGGER IF EXISTS recovery_attestation_members_update;
                 DROP TRIGGER IF EXISTS recovery_attestation_members_delete;
                 DROP VIEW IF EXISTS recovery_attestation_session_member_source;
                 CREATE TABLE IF NOT EXISTS recovery_attestation_session_members(session_id TEXT NOT NULL, audit_key TEXT NOT NULL, PRIMARY KEY(session_id,audit_key)) WITHOUT ROWID;
                 CREATE INDEX IF NOT EXISTS recovery_attestation_session_members_audit ON recovery_attestation_session_members(audit_key);
                 CREATE VIEW recovery_attestation_session_member_source(session_id,audit_key) AS SELECT s.value, d.key FROM daemon_settings d,
                    json_each(CASE WHEN json_valid(d.value) THEN d.value ELSE '{}' END,'$.sessions') s
                    WHERE d.key GLOB 'recovery_absence_attestation:*'
                    AND json_extract(CASE WHEN json_valid(d.value) THEN d.value ELSE '{}' END,'$.settlement')='operator_attested_absence'
                    AND typeof(s.value)='text';
                 CREATE TRIGGER recovery_attestation_members_insert AFTER INSERT ON daemon_settings WHEN NEW.key GLOB 'recovery_absence_attestation:*' BEGIN
                    DELETE FROM recovery_attestation_session_members WHERE audit_key=NEW.key;
                    INSERT OR IGNORE INTO recovery_attestation_session_members SELECT DISTINCT session_id,audit_key FROM recovery_attestation_session_member_source WHERE audit_key=NEW.key; END;
                 CREATE TRIGGER recovery_attestation_members_update AFTER UPDATE ON daemon_settings WHEN OLD.key GLOB 'recovery_absence_attestation:*' OR NEW.key GLOB 'recovery_absence_attestation:*' BEGIN
                    DELETE FROM recovery_attestation_session_members WHERE audit_key IN (OLD.key,NEW.key);
                    INSERT OR IGNORE INTO recovery_attestation_session_members SELECT DISTINCT session_id,audit_key FROM recovery_attestation_session_member_source WHERE audit_key=NEW.key; END;
                 CREATE TRIGGER recovery_attestation_members_delete AFTER DELETE ON daemon_settings WHEN OLD.key GLOB 'recovery_absence_attestation:*' BEGIN
                    DELETE FROM recovery_attestation_session_members WHERE audit_key=OLD.key; END;
                 INSERT OR IGNORE INTO recovery_attestation_session_members SELECT session_id,audit_key FROM recovery_attestation_session_member_source;",
            )?;
            tx.pragma_update(None, "user_version", 200)?;
            tx.commit()?;
        }
        Ok(())
    }
}
