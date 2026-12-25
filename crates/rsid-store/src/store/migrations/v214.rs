impl Store {
    fn migrate_v214(&self, version: i32) -> Result<()> {
        if version < 214 {
            let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS consult_requests (
                   id TEXT PRIMARY KEY, caller TEXT NOT NULL, incarnation TEXT NOT NULL,
                   sponsor TEXT NOT NULL, rate_key TEXT NOT NULL, project TEXT NOT NULL, note_issue TEXT NOT NULL,
                   request_key TEXT NOT NULL, request_hash BLOB NOT NULL, context_hash BLOB NOT NULL,
                   head TEXT NOT NULL, diff_base TEXT, model TEXT NOT NULL, boot TEXT NOT NULL,
                   reserved_micro INTEGER NOT NULL CHECK(reserved_micro>0),
                   created_at TEXT NOT NULL, expires_at TEXT NOT NULL,
                   state TEXT NOT NULL CHECK(state IN ('reserved','sending','completed','failed','unknown','unspent')),
                   cost_micro INTEGER CHECK(cost_micro>=0), answer TEXT CHECK(length(CAST(answer AS BLOB))<=16384),
                   UNIQUE(caller,request_key));
                 CREATE INDEX IF NOT EXISTS consult_rate ON consult_requests(rate_key,created_at);
                 CREATE INDEX IF NOT EXISTS consult_expiry ON consult_requests(state,expires_at);
                 CREATE TABLE IF NOT EXISTS consult_tickets (
                   ticket TEXT NOT NULL, consult TEXT NOT NULL REFERENCES consult_requests(id),
                   PRIMARY KEY(ticket,consult));",
            )?;
            tx.pragma_update(None, "user_version", 214)?;
            tx.commit()?;
        }
        Ok(())
    }
}
