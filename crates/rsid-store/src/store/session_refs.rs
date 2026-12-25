//! #8753: the sessions an id prefix or a to-do text names, and the link a to-do carries.
use rsi_common::agent_id_ref::{IdRef, classify_id_ref};
use rsi_common::operator_todos::{
    OPERATOR_TODO_SESSION_LINK_REQUIRED, OPERATOR_TODO_SESSION_PREFIX,
};
use rsi_common::session_refs::session_refs_in;
use rusqlite::params;
use uuid::Uuid;

use super::Store;
use super::harness_manager_v2::refused;
use crate::error::Result;

const NAMED_IN_REFUSAL: usize = 3;

const OPENABLE_BY_PREFIX: &str = "SELECT id FROM sessions \
     WHERE substr(replace(id, '-', ''), 1, length(?1)) = ?1 AND status != 'Deleted' \
     ORDER BY id LIMIT ?2";
const OPENABLE_BY_ID: &str = "SELECT id FROM sessions WHERE id = ?1 AND status != 'Deleted'";

impl Store {
    /// # Errors
    /// A persistence error.
    pub fn openable_session_ids_by_id_prefix(
        &self,
        hex_prefix: &str,
        limit: usize,
    ) -> Result<Vec<Uuid>> {
        let mut statement = self.conn.prepare_cached(OPENABLE_BY_PREFIX)?;
        let rows = statement
            .query_map(params![hex_prefix, limit as i64], |row| {
                row.get::<_, String>(0)
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows
            .iter()
            .filter_map(|id| Uuid::parse_str(id).ok())
            .collect())
    }

    fn openable_sessions_named(&self, named: &IdRef) -> Result<Vec<Uuid>> {
        match named {
            IdRef::Full(id) => {
                let mut statement = self.conn.prepare_cached(OPENABLE_BY_ID)?;
                let found = statement.exists([id.to_string()])?;
                Ok(found.then_some(*id).into_iter().collect())
            }
            IdRef::Prefix(hex) => self.openable_session_ids_by_id_prefix(hex, 2),
            IdRef::TooShort | IdRef::Invalid => Ok(Vec::new()),
        }
    }

    /// # Errors
    /// [`OPERATOR_TODO_SESSION_LINK_REQUIRED`] with the fix, or a persistence error.
    pub(super) fn todo_session_link(
        &self,
        title: &str,
        how: &str,
        link: Option<&str>,
        agent: bool,
    ) -> Result<Option<String>> {
        let sent = link.map(str::to_string);
        if let Some(target) = link.and_then(|l| l.trim().strip_prefix(OPERATOR_TODO_SESSION_PREFIX))
        {
            let found = match classify_id_ref(target) {
                IdRef::Full(_) => return Ok(sent),
                named => self.openable_sessions_named(&named)?,
            };
            return match found.as_slice() {
                [id] => Ok(Some(session_link(*id))),
                _ if !agent => Ok(sent),
                _ => Err(link_required(&format!(
                    "link session:{target} does not name one session; fix: set link to session:<full session id>"
                ))),
            };
        }
        let mut named = Vec::new();
        for found in session_refs_in(&format!("{title}\n{how}")) {
            for id in self.openable_sessions_named(&found)? {
                if !named.contains(&id) {
                    named.push(id);
                }
            }
        }
        match (named.as_slice(), link) {
            ([], _) => Ok(sent),
            ([id], None) => Ok(Some(session_link(*id))),
            _ if !agent => Ok(sent),
            ([id], Some(other)) => Err(link_required(&format!(
                "the text names session {id} but link is {other}; fix: set link to session:{id} (an Issue number can stay in the text)"
            ))),
            (several, _) => {
                let ids = several
                    .iter()
                    .take(NAMED_IN_REFUSAL)
                    .map(Uuid::to_string)
                    .collect::<Vec<_>>()
                    .join(", ");
                Err(link_required(&format!(
                    "the text names more than one session ({ids}); fix: set link to session:<id> of the one the operator acts on"
                )))
            }
        }
    }
}

fn session_link(id: Uuid) -> String {
    format!("{OPERATOR_TODO_SESSION_PREFIX}{id}")
}

fn link_required(why: &str) -> crate::error::DaemonError {
    refused(&format!("{OPERATOR_TODO_SESSION_LINK_REQUIRED}: {why}"))
}

#[cfg(test)]
#[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
mod tests {
    use super::*;
    use crate::test_support::test_session;
    use rsi_common::types::SessionStatus;
    use std::path::PathBuf;

    const NAMED: &str = "32acf9de-1111-4222-8333-444455556666";
    const TWIN: &str = "32acf9de-9999-4222-8333-444455556666";

    fn stored(store: &Store, id: &str, status: SessionStatus) -> Uuid {
        let id = Uuid::parse_str(id).unwrap();
        let mut row = test_session(id, PathBuf::from("/tmp/session-refs"));
        row.status = status;
        store.insert_session(&row).unwrap();
        id
    }

    #[cfg(any(not(feature = "test-shard-mode"), feature = "test-shard-store-01"))]
    #[test]
    fn a_prefix_names_every_stored_session_but_the_deleted_ones_8753() {
        let store = Store::open_in_memory().unwrap();
        let archived = stored(&store, NAMED, SessionStatus::Archived);
        stored(&store, TWIN, SessionStatus::Deleted);
        let found = |prefix: &str| store.openable_session_ids_by_id_prefix(prefix, 8).unwrap();
        assert_eq!(found("32acf9de"), vec![archived]);
        assert_eq!(found("32acf9de9999"), Vec::<Uuid>::new());
        assert_eq!(found("abababab"), Vec::<Uuid>::new());
    }
}
